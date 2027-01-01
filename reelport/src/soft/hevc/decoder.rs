//! From NAL units to decoded pictures in output order: parameter sets (crate::hevc), the slice segments of each
//! picture with their reference picture lists (8.3.4), the CTUs of each segment (in parallel where wavefronts or tiles
//! allow, else parsed on one thread and reconstructed on another), concealment of what a damaged picture lacks, the
//! in-loop filters, the motion later pictures read, picture hash checks and the decoded picture buffer
//! (crate::hevc::Dpb: picture order count, reference marking, output order).

use super::bits::unescape;
use super::cabac::Contexts;
use super::ctu::{run_deferred, CtuDecoder, Deferred, PicCtx, ScalingFactors, Seq, Work};
use super::filter;
use super::picture::{ColMv, Frame, Geometry, PicBuffers, RefPic, Shared, SliceRefs, F_INTER};
use super::sei::{self, Hash};
use super::slice::{self, SliceHeader, SLICE_B};
use super::tables::Scans;
use super::{bad, check_pps, check_sps, Result};
use crate::hevc::{self, Current, Done, Dpb, NalHeader, Params, Pps, Scaling, Sps};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Debug)]
pub struct Options {
    pub threads: usize,
    /// Check each picture against the stream's picture hash SEI (when it has one).
    pub check_hash: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { threads: 1, check_hash: false }
    }
}

/// What the decoder has done so far.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub decoded: u64,
    /// Pictures that broke off (or slice segments that could not be read), their missing part concealed.
    pub damaged: u64,
    /// Pictures checked against a picture hash SEI, and how many of them differed.
    pub hashed: u64,
    pub hash_mismatch: u64,
    /// Pictures not decoded: RASL pictures of a CRA that starts decoding, pictures before the first IRAP.
    pub skipped: u64,
}

struct Segment {
    hdr: SliceHeader,
    rbsp: Vec<u8>,
    /// where emulation prevention bytes were taken out of the NAL unit's payload
    removed: Vec<usize>,
}

/// The picture whose slice segments are being collected.
struct Pending {
    sps: Sps,
    pps: Pps,
    /// None: the picture is not decoded (skipped)
    cur: Option<Current>,
    tag: i64,
    segs: Vec<Segment>,
    refs: Vec<SliceRefs>,
    hash: Option<Hash>,
    damaged: bool,
}

pub struct Decoder {
    opts: Options,
    params: Params,
    /// Every PPS NAL unit as it came (by id): read again when an SPS comes, since a PPS may come before its SPS and is
    /// read with the SPS in force when its picture starts.
    raw_pps: Vec<Option<Vec<u8>>>,
    dpb: Dpb,
    store: Vec<Option<Arc<Frame>>>,
    pool: Vec<[Vec<u16>; 3]>,
    bufs: PicBuffers,
    sao_src: [Vec<u16>; 3],
    scans: Scans,
    scaling: Option<(Scaling, ScalingFactors)>,
    cur: Option<Pending>,
    after_eos: bool,
    out: VecDeque<Arc<Frame>>,
    pub stats: Stats,
    pub last_error: Option<String>,
    /// Seconds a frame (0: the tags are the pictures' own times). Else the tags are decoding times (AVI, an MPEG
    /// access unit without a time) and each picture's time is derived from its picture order count, from the last
    /// IRAP picture's (or the last sample with an exact time).
    pub frame: f64,
    /// The sample being fed has its picture's own time (with `frame`).
    pub exact: bool,
    /// No picture of the sample (`decode_sample`) has begun.
    unbegun: bool,
    anchor: Option<(i64, i32)>,
    /// On the way to a seek's target: sub-layer non-reference pictures of single-layer streams are not decoded.
    pub hurry: bool,
    /// The mutation loop's control: a panic once two pictures are decoded (tests only).
    #[cfg(test)]
    pub(crate) plant_panic: bool,
}

impl Decoder {
    /// A decoder that starts with these parameter sets (a sample entry's).
    pub fn with_params(opts: Options, params: Params) -> Decoder {
        let mut d = Decoder::new(opts);
        d.params = params;
        d
    }

    pub fn new(opts: Options) -> Decoder {
        Decoder {
            opts,
            params: Params::default(),
            raw_pps: vec![None; 64],
            dpb: Dpb::new(),
            store: Vec::new(),
            pool: Vec::new(),
            bufs: PicBuffers::default(),
            sao_src: Default::default(),
            scans: Scans::new(),
            scaling: None,
            cur: None,
            after_eos: true,
            out: VecDeque::new(),
            stats: Stats::default(),
            last_error: None,
            frame: 0.0,
            exact: true,
            unbegun: false,
            anchor: None,
            hurry: false,
            #[cfg(test)]
            plant_panic: false,
        }
    }

    pub fn set_threads(&mut self, threads: usize) {
        self.opts.threads = threads.max(1);
    }

    pub fn threads(&self) -> usize {
        self.opts.threads
    }

    /// The next picture in output order, if one is ready.
    pub fn take(&mut self) -> Option<Arc<Frame>> {
        self.out.pop_front()
    }

    /// Pictures ready for output.
    pub fn ready(&self) -> usize {
        self.out.len()
    }

    /// Forgets every picture (a seek): decoding starts again at the next IRAP picture, as after an end of sequence.
    pub fn reset(&mut self) {
        self.cur = None;
        for id in self.dpb.clear() {
            self.release_id(id);
        }
        self.store.clear();
        self.out.clear();
        self.after_eos = true;
        self.anchor = None;
    }

    /// Decodes the NAL units of one access unit (a sample), `tag` going with its picture.
    pub fn decode_sample(&mut self, nals: &[&[u8]], tag: i64) -> Result<()> {
        self.unbegun = true;
        for n in nals {
            self.nal(n, tag)?;
        }
        self.finish()
    }

    /// The end of the stream: the last picture is decoded and every picture still waiting is output.
    pub fn flush(&mut self) -> Result<()> {
        let r = self.finish();
        let done = self.dpb.flush();
        self.release(done);
        r
    }

    /// Feeds one NAL unit (header included, start code or length taken off); `tag` goes with the picture it starts.
    pub fn nal(&mut self, nal: &[u8], tag: i64) -> Result<()> {
        if nal.len() < 2 {
            return Ok(());
        }
        let h = hevc::nal_header(nal)?;
        if h.layer != 0 {
            if h.is_slice() || h.kind == hevc::SPS_NUT || h.kind == hevc::PPS_NUT {
                return Err("HEVC with more than one layer is not decoded by reelport (FFmpeg plays it)".into());
            }
            return Ok(());
        }
        match h.kind {
            hevc::SPS_NUT => {
                self.finish()?;
                self.params.add(nal)?;
                // the PPSs that came before it (or name it) are read again with it
                for k in 0..self.raw_pps.len() {
                    if let Some(raw) = self.raw_pps[k].clone() {
                        if self.params.add(&raw).is_err() {
                            self.params.pps[k] = None;
                        }
                    }
                }
            }
            hevc::PPS_NUT => {
                self.finish()?;
                let (rbsp, _) = unescape(&nal[2..]);
                let id = crate::h264::Bits::new(&rbsp).ue_max(63, "pps_pic_parameter_set_id")? as usize;
                self.raw_pps[id] = Some(nal.to_vec());
                if let Err(e) = self.params.add(nal) {
                    // without its SPS (yet): kept, and read when the SPS comes
                    self.params.pps[id] = None;
                    if !e.contains("missing SPS") {
                        return Err(e);
                    }
                }
            }
            hevc::EOS_NUT | 37 => {
                self.finish()?;
                self.after_eos = true;
            }
            32 | 35 | 39 | 41..=44 | 48..=55 => self.finish()?,
            40 => {
                if self.opts.check_hash {
                    if let Some(cur) = self.cur.as_mut() {
                        let comps = if cur.sps.chroma_format_idc == 0 { 1 } else { 3 };
                        let (rbsp, _) = unescape(&nal[2..]);
                        if let Some(hash) = sei::picture_hash(&rbsp, comps) {
                            cur.hash = Some(hash);
                        }
                    }
                }
            }
            _ if h.is_slice() => self.slice(h, nal, tag)?,
            _ => {}
        }
        Ok(())
    }

    fn slice(&mut self, h: NalHeader, nal: &[u8], tag: i64) -> Result<()> {
        let (rbsp, removed) = unescape(&nal[2..]);
        let mut first = rbsp.first().is_some_and(|b| b & 0x80 != 0);
        if first {
            self.finish()?;
        } else if self.cur.is_none() && self.unbegun {
            // the sample's first segment was lost on the way: every independent one carries the picture's header, and
            // what comes before it is concealed
            first = true;
        } else {
            match &self.cur {
                None => return Ok(()), // a segment of a picture whose first segment is missing
                Some(c) if c.cur.is_none() => return Ok(()),
                _ => {}
            }
        }
        let prev = self.cur.as_ref().and_then(|c| c.segs.iter().rev().find(|s| !s.hdr.dependent).map(|s| &s.hdr));
        let parsed = slice::parse(&rbsp, h, &self.params, prev);
        let (hdr, sps, pps) = match parsed {
            Ok(v) => v,
            Err(e) => {
                // a damaged header: the segment is lost (and with a first segment, its picture)
                self.stats.damaged += 1;
                self.last_error = Some(e);
                if let Some(c) = self.cur.as_mut() {
                    c.damaged = true;
                }
                return Ok(());
            }
        };
        if first {
            self.unbegun = false;
            check_sps(&sps)?;
            check_pps(&pps)?;
            if self.hurry && h.is_slnr() && sps.max_sub_layers_minus1 == 0 {
                // nothing refers to it and it is not shown
                self.stats.skipped += 1;
                self.cur = Some(Pending { sps, pps, cur: None, tag, segs: Vec::new(), refs: Vec::new(), hash: None, damaged: false });
                return Ok(());
            }
            let pic = hevc::Picture { nal: h, header: hdr.base.clone(), sps: sps.clone(), pps: pps.clone(), slices: Vec::new(), intra: !hdr.inter(), after_eos: self.after_eos };
            let mut done = Done::default();
            let begun = self.dpb.begin(&pic, &mut done);
            self.release(done);
            let cur = match begun {
                Ok(c) => c,
                Err(e) => {
                    self.stats.damaged += 1;
                    self.last_error = Some(e);
                    None
                }
            };
            if cur.is_some() || h.is_irap() {
                self.after_eos = false;
            }
            if cur.is_none() {
                self.stats.skipped += 1;
            }
            let mut tag = tag;
            if let (Some(c), true) = (&cur, self.frame > 0.0) {
                // as the graphics card path places pictures: one picture order count a frame from the anchor
                if self.exact || h.is_irap() || self.anchor.is_none() {
                    self.anchor = Some((tag, c.poc));
                }
                let (t0, p0) = self.anchor.unwrap_or((tag, c.poc));
                tag = t0 + ((c.poc - p0) as f64 * self.frame * 1e9).round() as i64;
            }
            self.cur = Some(Pending { sps, pps, cur, tag, segs: Vec::new(), refs: Vec::new(), hash: None, damaged: false });
        }
        let Some(pend) = self.cur.as_mut() else { return Ok(()) };
        let Some(cur) = pend.cur.as_ref() else { return Ok(()) };
        if hdr.base.pps_id != pend.pps.id {
            pend.damaged = true;
            return Ok(());
        }
        let refs = match slice_refs(&self.store, cur, &hdr) {
            Ok(r) => r,
            Err(e) => {
                self.stats.damaged += 1;
                self.last_error = Some(e);
                pend.damaged = true;
                return Ok(());
            }
        };
        pend.segs.push(Segment { hdr, rbsp, removed });
        pend.refs.push(refs);
        Ok(())
    }

    /// Decodes the picture whose segments have been collected (at the start of the next picture, at a parameter set,
    /// at the end of a sample or of the stream).
    pub fn finish(&mut self) -> Result<()> {
        let Some(pend) = self.cur.take() else { return Ok(()) };
        let Some(cur) = pend.cur.as_ref() else { return Ok(()) };
        #[cfg(test)]
        if self.plant_panic && self.stats.decoded >= 2 {
            panic!("the mutation loop's control: a planted panic");
        }
        let mut damaged = pend.damaged;
        let geo = Geometry::new(&pend.sps, &pend.pps)?;
        let seq = Seq::new(&pend.sps);
        let planes = self.pool.pop().unwrap_or_default();
        geo.prepare(&mut self.bufs, planes);
        let shared = Shared::new(&mut self.bufs);
        let scaling_src = if pend.sps.scaling_list_enabled { pend.pps.scaling.as_ref().or(pend.sps.scaling.as_ref()) } else { None };
        if let Some(s) = scaling_src {
            if self.scaling.as_ref().is_none_or(|(have, _)| have != s) {
                self.scaling = Some((s.clone(), ScalingFactors::new(s)));
            }
        }
        let scaling = if scaling_src.is_some() { self.scaling.as_ref().map(|(_, f)| f) } else { None };
        let hdrs: Vec<SliceHeader> = pend.segs.iter().map(|s| s.hdr.clone()).collect();
        let threads = self.opts.threads.max(1);
        let pc = PicCtx { seq: &seq, pps: &pend.pps, geo: &geo, pic: shared, scans: &self.scans, scaling, segs: &hdrs, refs: &pend.refs, poc: cur.poc };
        if let Err(e) = decode_ctus(&pc, &pend.segs, threads) {
            damaged = true;
            self.last_error = Some(e);
        }
        if conceal(&pc, &pend.refs) {
            damaged = true;
        }
        // in-loop filters
        let ctb = geo.ctb;
        if !hdrs.is_empty() && hdrs.iter().any(|h| !h.deblocking_disabled) && !super::deblock_left_out() {
            // all vertical edges, then all horizontal ones; bands of CTB rows don't touch each other's samples within a
            // direction (8.7.2)
            in_bands(&geo, threads, &|a, b| filter::deblock(&pc, true, a * ctb, b * ctb));
            in_bands(&geo, threads, &|a, b| filter::deblock(&pc, false, a * ctb, b * ctb));
        }
        if pend.sps.sao && hdrs.iter().any(|h| h.sao_luma || h.sao_chroma) && !super::sao_left_out() {
            for c in 0..3 {
                self.sao_src[c].clear();
                self.sao_src[c].extend_from_slice(&self.bufs.planes[c]);
            }
            let sp = Planes([self.sao_src[0].as_mut_ptr(), self.sao_src[1].as_mut_ptr(), self.sao_src[2].as_mut_ptr()]);
            let dp = Planes([self.bufs.planes[0].as_mut_ptr(), self.bufs.planes[1].as_mut_ptr(), self.bufs.planes[2].as_mut_ptr()]);
            // each band reads the copy and writes only its own CTB rows
            // SAFETY: the copies have the planes' layout; bands write disjoint rows
            in_bands(&geo, threads, &|a, b| unsafe { filter::sao(&pc, sp.get().map(|q| q as *const u16), dp.get(), a, b) });
        }
        let col = collocated(&pc);
        let planes = std::mem::take(&mut self.bufs.planes);
        let mut frame = Frame {
            planes,
            stride: self.bufs.stride,
            width: geo.width,
            height: geo.height,
            chroma: geo.chroma,
            bit_depth_y: seq.bd_y,
            bit_depth_c: seq.bd_c,
            crop: pend.sps.crop,
            poc: cur.poc,
            col,
            w16: geo.width.div_ceil(16),
            tag: pend.tag,
            hash_ok: None,
            damaged,
        };
        if let Some(h) = &pend.hash {
            let comps = if frame.chroma { 3 } else { 1 };
            let mut ok = true;
            for c in 0..comps {
                let sub = if c == 0 { 1 } else { 2 };
                let deep = (if c == 0 { frame.bit_depth_y } else { frame.bit_depth_c }) > 8;
                let mine = sei::plane_hash(h, &frame.planes[c], frame.stride[c], frame.width / sub, frame.height / sub, deep);
                ok &= sei::matches(h, c, &mine);
            }
            frame.hash_ok = Some(ok);
            self.stats.hashed += 1;
            if !ok {
                self.stats.hash_mismatch += 1;
            }
        }
        self.stats.decoded += 1;
        if damaged {
            self.stats.damaged += 1;
        }
        let id = match self.store.iter().position(|s| s.is_none()) {
            Some(i) => i,
            None => {
                self.store.push(None);
                self.store.len() - 1
            }
        };
        self.store[id] = Some(Arc::new(frame));
        let done = self.dpb.finish(cur, id as u32, pend.tag);
        self.release(done);
        Ok(())
    }

    /// Outputs and releases what the decoded picture buffer says.
    fn release(&mut self, done: Done) {
        for f in &done.output {
            if let Some(Some(fr)) = self.store.get(f.id as usize) {
                self.out.push_back(fr.clone());
            }
        }
        for id in done.released {
            self.release_id(id);
        }
    }

    fn release_id(&mut self, id: u32) {
        if let Some(slot) = self.store.get_mut(id as usize) {
            if let Some(f) = slot.take() {
                if let Ok(f) = Arc::try_unwrap(f) {
                    if self.pool.len() < 4 {
                        self.pool.push(f.planes);
                    }
                }
            }
        }
    }
}

/// The reference picture lists of a slice (8.3.4) from the RPS lists of the current picture.
fn slice_refs(store: &[Option<Arc<Frame>>], cur: &Current, h: &SliceHeader) -> Result<SliceRefs> {
    let mut out = SliceRefs::default();
    if !h.inter() {
        return Ok(out);
    }
    let get = |idx: u8, lt: bool| -> Result<RefPic> {
        let f = cur.refs.get(idx as usize).ok_or_else(|| bad("a predicted picture has none of its reference pictures"))?;
        let frame = store.get(f.id as usize).cloned().flatten().ok_or_else(|| bad("a reference picture is missing"))?;
        Ok(RefPic { frame, poc: f.poc, lt, id: f.id })
    };
    let total = cur.before.len() + cur.after.len() + cur.lt_curr.len();
    if total == 0 {
        return Err(bad("a P or B slice has no reference picture"));
    }
    let lists = if h.slice_type == SLICE_B { 2 } else { 1 };
    for l in 0..lists {
        let n = h.num_ref[l];
        let want = n.max(total);
        let (first, second) = if l == 0 { (&cur.before, &cur.after) } else { (&cur.after, &cur.before) };
        let mut temp: Vec<RefPic> = Vec::with_capacity(want);
        while temp.len() < want {
            for &i in first.iter() {
                if temp.len() < want {
                    temp.push(get(i, false)?);
                }
            }
            for &i in second.iter() {
                if temp.len() < want {
                    temp.push(get(i, false)?);
                }
            }
            for &i in cur.lt_curr.iter() {
                if temp.len() < want {
                    temp.push(get(i, true)?);
                }
            }
        }
        let mut list = Vec::with_capacity(n);
        for i in 0..n {
            let k = match &h.list_entry[l] {
                Some(e) => *e.get(i).ok_or_else(|| bad("list_entry is cut short"))? as usize,
                None => i,
            };
            list.push(temp.get(k).ok_or_else(|| bad("list_entry names a picture the RPS has not"))?.clone());
        }
        out.list[l] = list;
    }
    if h.temporal_mvp {
        let l = if h.collocated_from_l0 { 0 } else { 1 };
        out.col = out.list[l].get(h.collocated_ref_idx).map(|r| r.frame.clone());
    }
    out.no_backward = out.list.iter().flatten().all(|r| r.poc <= cur.poc);
    Ok(out)
}

/// Fills the CTBs a damaged picture lacks from its first reference picture (grey without one), marked intra. True when
/// there were any.
fn conceal(p: &PicCtx, refs: &[SliceRefs]) -> bool {
    let g = p.geo;
    let src = refs.iter().flat_map(|r| r.list.iter().flatten()).next().map(|r| r.frame.clone());
    let mut any = false;
    for rs in 0..g.wctb * g.hctb {
        if p.pic.slice_of(rs) != u32::MAX {
            continue;
        }
        any = true;
        let (x0, y0) = ((rs % g.wctb) * g.ctb, (rs / g.wctb) * g.ctb);
        let comps = if g.chroma { 3 } else { 1 };
        for c in 0..comps {
            let sub = if c == 0 { 1 } else { 2 };
            let (cx, cy, n) = (x0 / sub, y0 / sub, g.ctb / sub);
            let bd = if c == 0 { p.seq.bd_y } else { p.seq.bd_c };
            for j in 0..n {
                let Some(dst) = p.pic.at(c, cx, cy + j, n) else { continue };
                // SAFETY: at() checked the row of n samples
                let row = unsafe { std::slice::from_raw_parts_mut(dst, n) };
                match &src {
                    Some(f) if f.stride[c] == p.pic.stride[c] && f.planes[c].len() >= (cy + j) * f.stride[c] + cx + n => {
                        let s = (cy + j) * f.stride[c] + cx;
                        row.copy_from_slice(&f.planes[c][s..s + n]);
                    }
                    _ => row.fill(1 << (bd - 1)),
                }
            }
        }
        p.fill4(p.pic.flags, x0, y0, g.ctb, g.ctb, 0);
    }
    any
}

/// The motion later pictures read of this one (8.5.3.2.9): per 16x16 block, its top-left 4x4 block's.
fn collocated(p: &PicCtx) -> Vec<ColMv> {
    let g = p.geo;
    let (w16, h16) = (g.width.div_ceil(16), g.height.div_ceil(16));
    let mut out = vec![ColMv::default(); w16 * h16];
    if p.refs.iter().all(|r| r.list[0].is_empty()) {
        return out; // an intra picture
    }
    for by in 0..h16 {
        for bx in 0..w16 {
            let (x, y) = (bx * 16, by * 16);
            let k = p.i4(x, y);
            if p.pic.get4(p.pic.flags, k) & F_INTER == 0 {
                continue;
            }
            let s = p.pic.slice_of(g.ctb_of(x, y));
            let Some(refs) = p.refs.get(s as usize) else { continue };
            let m = p.pic.mv_at(k);
            let c = &mut out[by * w16 + bx];
            for l in 0..2 {
                if !m.pred(l) {
                    continue;
                }
                if let Some(r) = refs.list[l].get(m.ref_idx[l] as usize) {
                    c.flags |= 1 << l;
                    if r.lt {
                        c.flags |= 4 << l;
                    }
                    c.poc[l] = r.poc;
                    c.mv[l] = m.mv[l];
                }
            }
        }
    }
    out
}

// 9.3.2.1: the contexts a substream starting at CTB `rs` begins with.
fn start_contexts(p: &PicCtx, sh: &SliceHeader, rs: usize, at_segment_start: bool, wpp: &Option<Contexts>, ds: &Option<(Contexts, i32)>) -> (Contexts, bool) {
    let g = p.geo;
    let ts = g.rs2ts[rs] as usize;
    let init = || Contexts::init(sh.qp, sh.init_type());
    let first_in_tile = ts == 0 || g.tile_id[g.ts2rs[ts - 1] as usize] != g.tile_id[rs];
    if first_in_tile {
        return (init(), true);
    }
    let x = rs % g.wctb;
    let row_start = p.pps.entropy_coding_sync && (x == 0 || g.tile_id[rs - 1] != g.tile_id[rs]);
    if row_start {
        let (x0, y0) = (x << g.log2_ctb, (rs / g.wctb) << g.log2_ctb);
        if p.avail(x0, y0, (x0 + g.ctb) as isize, y0 as isize - g.ctb as isize) {
            if let Some(c) = wpp {
                return (c.clone(), true);
            }
        }
        return (init(), true);
    }
    if at_segment_start && sh.dependent {
        if let Some((c, _)) = ds {
            return (c.clone(), false);
        }
    }
    (init(), !sh.dependent)
}

/// Decodes the CTUs of one slice segment in order (substreams one after another).
fn decode_segment(p: &PicCtx, seg: usize, data: &[u8], wpp: &mut Option<Contexts>, ds: &mut Option<(Contexts, i32)>, sink: Option<&SyncSender<Deferred>>) -> Result<()> {
    let g = p.geo;
    let sh = &p.segs[seg];
    let nctb = g.wctb * g.hctb;
    let mut ts = g.rs2ts[sh.segment_address as usize] as usize;
    let mut rs = g.ts2rs[ts] as usize;
    if p.pic.slice_of(rs) != u32::MAX {
        return Err(bad("two slice segments start at the same CTB"));
    }
    // the availability checks in start_contexts need the CTB's slice
    p.pic.set_slice_of(rs, seg as u32);
    let (ctx, fresh_qp) = start_contexts(p, sh, rs, true, wpp, ds);
    let qp = if fresh_qp { sh.qp } else { ds.as_ref().map_or(sh.qp, |d| d.1) };
    let mut dec = CtuDecoder::new(p, seg as u32, data, ctx, qp);
    if sink.is_some() {
        dec.defer = Some(Deferred::default());
    }
    loop {
        let end = dec.ctu(rs);
        if let (Some(tx), Some(d)) = (sink, dec.defer.as_mut()) {
            if tx.send(std::mem::take(d)).is_err() {
                return Err(bad("an HEVC picture's reconstruction stopped"));
            }
        }
        let end = end?;
        // 9.3.1: after the second CTB of a row of a tile, its contexts are kept for the next row
        if p.pps.entropy_coding_sync && (rs % g.wctb == 1 || (rs > 1 && g.tile_id[rs] != g.tile_id[rs - 2])) {
            *wpp = Some(dec.ctx.clone());
        }
        ts += 1;
        if end {
            if p.pps.dependent_slice_segments {
                *ds = Some((dec.ctx.clone(), dec.last_qpy));
            }
            return Ok(());
        }
        if ts >= nctb {
            return Err(bad("an HEVC slice runs past the end of its picture"));
        }
        let next = g.ts2rs[ts] as usize;
        if p.pic.slice_of(next) != u32::MAX {
            return Err(bad("an HEVC slice runs into another"));
        }
        let new_tile = p.pps.tiles && g.tile_id[next] != g.tile_id[rs];
        let new_row = p.pps.entropy_coding_sync && (next.is_multiple_of(g.wctb) || g.tile_id[next - 1] != g.tile_id[next]);
        rs = next;
        if new_tile || new_row {
            let rest = dec.end_of_subset()?;
            dec.restart(rest);
            p.pic.set_slice_of(rs, seg as u32);
            let (ctx, _) = start_contexts(p, sh, rs, false, wpp, ds);
            dec.ctx = ctx;
            dec.reset_qp();
        }
    }
}

/// Decodes every CTU of the picture: in parallel where its kind allows, else in order (with a second thread
/// reconstructing what the first has parsed).
fn decode_ctus(pc: &PicCtx, segs: &[Segment], threads: usize) -> Result<()> {
    if segs.is_empty() {
        return Ok(());
    }
    if decode_parallel(pc, segs, threads)? {
        return Ok(());
    }
    let parse = |sink: Option<&SyncSender<Deferred>>| -> Result<()> {
        let mut wpp = None;
        let mut ds = None;
        for (i, s) in segs.iter().enumerate() {
            let data = s.rbsp.get(s.hdr.data_offset..).unwrap_or(&[]);
            decode_segment(pc, i, data, &mut wpp, &mut ds, sink)?;
        }
        Ok(())
    };
    if threads < 2 {
        return parse(None);
    }
    let (tx, rx) = sync_channel::<Deferred>(256);
    let (parsed, built) = std::thread::scope(|sc| {
        let h = sc.spawn(move || -> Result<()> {
            let mut w = Work::new();
            let mut err = None;
            for d in rx {
                if err.is_none() {
                    if let Err(e) = run_deferred(pc, &d, &mut w) {
                        err = Some(e);
                    }
                }
            }
            err.map_or(Ok(()), Err)
        });
        let parsed = parse(Some(&tx));
        drop(tx);
        (parsed, h.join().unwrap_or_else(|_| Err(bad("an HEVC picture's reconstruction failed"))))
    });
    built?;
    parsed
}

/// The substreams of a slice segment (its entry points, 7.4.7.1) as byte ranges of its RBSP. Entry point offsets count
/// the NAL unit's bytes with emulation prevention bytes in them; `removed` lists where those were. None when the
/// offsets don't fit the data.
fn substreams(s: &Segment) -> Option<Vec<(usize, usize)>> {
    let removed = &s.removed;
    let mut esc = s.hdr.data_offset;
    for &r in removed {
        if r <= esc {
            esc += 1;
        } else {
            break;
        }
    }
    let mut starts = vec![s.hdr.data_offset];
    for &off in &s.hdr.entry_points {
        esc = esc.checked_add(off as usize)?;
        if removed.binary_search(&esc).is_ok() {
            return None;
        }
        let u = esc - removed.partition_point(|&r| r < esc);
        if u <= *starts.last()? || u >= s.rbsp.len() {
            return None;
        }
        starts.push(u);
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &a) in starts.iter().enumerate() {
        let b = starts.get(k + 1).copied().unwrap_or(s.rbsp.len());
        out.push((a, b));
    }
    Some(out)
}

/// Wavefront bookkeeping for the rows of one picture decoded on several threads: how many CTBs of each row are done,
/// the contexts each row leaves after its second CTB, and a stop flag.
struct Wavefront {
    done: Vec<AtomicUsize>,
    saved: Vec<Mutex<Option<Contexts>>>,
    lock: Mutex<()>,
    cv: Condvar,
    stop: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Wavefront {
    fn new(rows: usize) -> Wavefront {
        Wavefront {
            done: (0..rows).map(|_| AtomicUsize::new(0)).collect(),
            saved: (0..rows).map(|_| Mutex::new(None)).collect(),
            lock: Mutex::new(()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }

    /// Waits until `need` CTBs of `row` are done; false when decoding stopped.
    fn wait(&self, row: usize, need: usize) -> bool {
        if self.done[row].load(Ordering::Acquire) >= need {
            return true;
        }
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.done[row].load(Ordering::Acquire) < need {
            if self.stop.load(Ordering::Acquire) {
                return false;
            }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        true
    }

    fn advance(&self, row: usize, n: usize) {
        self.done[row].store(n, Ordering::Release);
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    fn fail(&self, e: String) {
        let mut slot = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(e);
        }
        drop(slot);
        self.stop.store(true, Ordering::Release);
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }
}

/// The end of a substream: the last one ends the slice segment, the others end with end_of_subset_one_bit (9.3.2.5)
/// and must not end the segment.
fn end_of_substream(dec: &mut CtuDecoder, end: bool, last: bool) -> Result<()> {
    if last {
        if !end {
            return Err(bad("an HEVC slice runs past the end of its picture"));
        }
        return Ok(());
    }
    if end {
        return Err(bad("an HEVC slice ends before its picture does"));
    }
    dec.end_of_subset().map(|_| ())
}

/// One CTB row of a single-segment wavefront picture, waiting on the row above as 9.3.1 and 6.4.1 need: its contexts
/// after its second CTB, and each CTB above and to the right decoded.
fn wpp_row(p: &PicCtx, data: &[u8], row: usize, wf: &Wavefront) -> Result<()> {
    let g = p.geo;
    let sh = &p.segs[0];
    let w = g.wctb;
    let init = || Contexts::init(sh.qp, sh.init_type());
    let ctx = if row == 0 || w == 1 {
        init()
    } else {
        if !wf.wait(row - 1, 2) {
            return Ok(());
        }
        let saved = wf.saved[row - 1].lock().unwrap_or_else(|e| e.into_inner()).clone();
        saved.unwrap_or_else(init)
    };
    let mut dec = CtuDecoder::new(p, 0, data, ctx, sh.qp);
    for x in 0..w {
        if row > 0 && !wf.wait(row - 1, (x + 2).min(w)) {
            return Ok(());
        }
        let rs = row * w + x;
        p.pic.set_slice_of(rs, 0);
        let end = dec.ctu(rs)?;
        if x == 1 {
            *wf.saved[row].lock().unwrap_or_else(|e| e.into_inner()) = Some(dec.ctx.clone());
        }
        if x + 1 == w {
            end_of_substream(&mut dec, end, row + 1 == g.hctb)?;
        } else if end {
            return Err(bad("an HEVC slice ends before its picture does"));
        }
        wf.advance(row, x + 1);
    }
    Ok(())
}

/// One tile of a single-segment picture with tiles (and no wavefronts): tiles don't depend on each other until the
/// in-loop filters.
fn tile_substream(p: &PicCtx, data: &[u8], ts0: usize, ts1: usize, last: bool) -> Result<()> {
    let g = p.geo;
    let sh = &p.segs[0];
    let mut dec = CtuDecoder::new(p, 0, data, Contexts::init(sh.qp, sh.init_type()), sh.qp);
    for ts in ts0..ts1 {
        let rs = g.ts2rs[ts] as usize;
        p.pic.set_slice_of(rs, 0);
        let end = dec.ctu(rs)?;
        if ts + 1 == ts1 {
            end_of_substream(&mut dec, end, last)?;
        } else if end {
            return Err(bad("an HEVC slice ends before its picture does"));
        }
    }
    Ok(())
}

/// Decodes a picture made of one slice segment whose substreams can go to several threads (CTB rows of a wavefront
/// picture, or tiles). False when the picture isn't of that kind (or its entry points don't fit), so the caller decodes
/// it in order instead.
fn decode_parallel(p: &PicCtx, segs: &[Segment], threads: usize) -> Result<bool> {
    let g = p.geo;
    if threads < 2 || segs.len() != 1 || segs[0].hdr.segment_address != 0 || p.pps.tiles == p.pps.entropy_coding_sync {
        return Ok(false);
    }
    let Some(ranges) = substreams(&segs[0]) else { return Ok(false) };
    let data = &segs[0].rbsp;
    if p.pps.entropy_coding_sync {
        if ranges.len() != g.hctb || g.hctb < 2 {
            return Ok(false);
        }
        let wf = Wavefront::new(g.hctb);
        let next = AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..threads.min(g.hctb) {
                sc.spawn(|| loop {
                    let row = next.fetch_add(1, Ordering::Relaxed);
                    if row >= g.hctb || wf.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let (a, b) = ranges[row];
                    if let Err(e) = wpp_row(p, &data[a..b], row, &wf) {
                        wf.fail(e);
                        break;
                    }
                });
            }
        });
        if let Some(e) = wf.error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        return Ok(true);
    }
    // tiles: their first CTBs in tile scan order
    let nctb = g.wctb * g.hctb;
    let mut firsts = vec![0usize];
    for ts in 1..nctb {
        if g.tile_id[g.ts2rs[ts] as usize] != g.tile_id[g.ts2rs[ts - 1] as usize] {
            firsts.push(ts);
        }
    }
    if ranges.len() != firsts.len() {
        return Ok(false);
    }
    firsts.push(nctb);
    let ntiles = ranges.len();
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let error: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|sc| {
        for _ in 0..threads.min(ntiles) {
            sc.spawn(|| loop {
                let t = next.fetch_add(1, Ordering::Relaxed);
                if t >= ntiles || stop.load(Ordering::Acquire) {
                    break;
                }
                let (a, b) = ranges[t];
                if let Err(e) = tile_substream(p, &data[a..b], firsts[t], firsts[t + 1], t + 1 == ntiles) {
                    let mut slot = error.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                    stop.store(true, Ordering::Release);
                    break;
                }
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    Ok(true)
}

/// Runs work(y0, y1) over bands of whole CTB rows on up to `threads` threads.
fn in_bands(g: &Geometry, threads: usize, work: &(dyn Fn(usize, usize) + Sync)) {
    let rows = g.hctb;
    let n = threads.min(rows).max(1);
    if n == 1 {
        work(0, rows);
        return;
    }
    let per = rows.div_ceil(n);
    std::thread::scope(|sc| {
        for k in 0..n {
            let (a, b) = (k * per, ((k + 1) * per).min(rows));
            if a < b {
                sc.spawn(move || work(a, b));
            }
        }
    });
}

/// Plane pointers handed to the filter threads (each writes rows no other one does).
#[derive(Clone, Copy)]
struct Planes([*mut u16; 3]);

unsafe impl Send for Planes {}
unsafe impl Sync for Planes {}

impl Planes {
    fn get(&self) -> [*mut u16; 3] {
        self.0
    }
}
