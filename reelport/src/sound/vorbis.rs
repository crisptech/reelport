//! Vorbis I (the Xiph.Org Vorbis I specification): the three headers, codebooks (Huffman trees from codeword
//! lengths, lookup types 1 and 2), floor 1, residues 0, 1 and 2, mappings with square polar coupling, modes,
//! the inverse MDCT (through an N/4-point complex FFT), windowing and overlap-add. Floor 0 is refused (no
//! encoder has written it since 2000; it could not be tested). Samples come out as 32-bit floats, interleaved,
//! channels in WAVE order. Portable.

use super::bits::{ilog, Lsb};

pub type Result<T> = std::result::Result<T, String>;

fn bad<T>(s: &str) -> Result<T> {
    Err(format!("damaged Vorbis stream: {s}"))
}

// ---- codebooks -------------------------------------------------------------------------------------------------
const FAST: u32 = 10;

#[derive(Clone, Debug, Default)]
struct Codebook {
    dims: usize,
    entries: usize,
    /// Indexed by the next FAST bits: (entry, length); length 0 = a longer codeword (search `long`).
    fast: Vec<(u32, u8)>,
    /// Codewords longer than FAST: (bit-reversed codeword, length, entry), shortest first.
    long: Vec<(u32, u8, u32)>,
    /// A single used entry (zero-bit codeword read as one bit).
    single: Option<u32>,
    /// The unpacked VQ vectors (entries * dims), empty for lookup type 0.
    vq: Vec<f32>,
}

fn reverse(v: u32, len: u32) -> u32 {
    if len == 0 {
        0
    } else {
        v.reverse_bits() >> (32 - len)
    }
}

/// Codewords for the lengths (0 = unused), assigned in entry order as the lowest free codeword of each
/// length (3.2.1). Over-specified trees are refused; under-specified ones are allowed.
fn assign_codewords(lengths: &[u8]) -> Result<Vec<u32>> {
    // a binary tree of the codewords given so far; each node knows the shallowest depth at which its subtree
    // still has room (a missing child), so the walk takes the leftmost branch that can hold the new length
    const NONE: u32 = u32::MAX;
    #[derive(Clone, Copy)]
    struct Node {
        kids: [u32; 2],
        depth: u32,
        room: u32,
    }
    let mut nodes = vec![Node { kids: [0; 2], depth: 0, room: 1 }];
    let mut words = vec![0u32; lengths.len()];
    for (e, &len) in lengths.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let len = len as u32;
        if nodes[0].room > len {
            return bad("an over-specified Huffman tree");
        }
        let mut path = Vec::with_capacity(len as usize + 1);
        let mut at = 0usize;
        let mut code = 0u32;
        while nodes[at].depth < len {
            path.push(at);
            let depth = nodes[at].depth;
            let mut next = None;
            for b in 0..2 {
                let k = nodes[at].kids[b] as usize;
                if k == 0 {
                    let leaf = depth + 1 == len;
                    nodes.push(Node { kids: [0; 2], depth: depth + 1, room: if leaf { NONE } else { depth + 2 } });
                    let id = nodes.len() - 1;
                    nodes[at].kids[b] = id as u32;
                    next = Some((id, b));
                    break;
                }
                if nodes[k].room <= len {
                    next = Some((k, b));
                    break;
                }
            }
            let Some((id, b)) = next else { return bad("an over-specified Huffman tree") };
            code = (code << 1) | b as u32;
            at = id;
        }
        words[e] = code;
        // update the room of the nodes walked through, deepest first
        for &p in path.iter().rev() {
            let n = nodes[p];
            nodes[p].room = n.kids.iter().map(|&k| if k == 0 { n.depth + 1 } else { nodes[k as usize].room }).min().unwrap_or(NONE);
        }
    }
    Ok(words)
}

fn float32_unpack(x: u32) -> f64 {
    let mantissa = (x & 0x1F_FFFF) as f64;
    let exponent = ((x & 0x7FE0_0000) >> 21) as i32;
    let m = if x & 0x8000_0000 != 0 { -mantissa } else { mantissa };
    m * 2f64.powi(exponent - 788)
}

/// lookup1_values (9.2.3): the greatest r with r^dims <= entries.
fn lookup1_values(entries: usize, dims: usize) -> usize {
    if dims == 0 {
        return 0;
    }
    let mut r = (entries as f64).powf(1.0 / dims as f64).floor() as usize;
    let pow = |r: usize| (0..dims).try_fold(1usize, |a, _| a.checked_mul(r));
    while r > 0 && pow(r).is_none_or(|p| p > entries) {
        r -= 1;
    }
    while pow(r + 1).is_some_and(|p| p <= entries) {
        r += 1;
    }
    r
}

impl Codebook {
    fn read(b: &mut Lsb) -> Result<Codebook> {
        if b.u(24) != 0x564342 {
            return bad("a codebook without its sync pattern");
        }
        let dims = b.u(16) as usize;
        let entries = b.u(24) as usize;
        // every entry costs at least one bit of the header (its length or its used flag)
        if entries == 0 || entries > b.left() {
            return bad("a codebook with no entries, or more than the setup header holds");
        }
        let mut lengths = vec![0u8; entries];
        if !b.bit() {
            let sparse = b.bit();
            for l in lengths.iter_mut() {
                if !sparse || b.bit() {
                    *l = b.u(5) as u8 + 1;
                }
            }
        } else {
            let mut cur = 0usize;
            let mut len = b.u(5) + 1;
            while cur < entries {
                let n = b.u(ilog((entries - cur) as i64)) as usize;
                if cur + n > entries || len > 32 {
                    return bad("ordered codeword lengths overrun the codebook");
                }
                lengths[cur..cur + n].fill(len as u8);
                cur += n;
                len += 1;
                if b.eop {
                    return bad("the setup header ends inside a codebook");
                }
            }
        }
        let lookup = b.u(4);
        let mut vq = Vec::new();
        if lookup == 1 || lookup == 2 {
            let min = float32_unpack(b.u(32));
            let delta = float32_unpack(b.u(32));
            let value_bits = b.u(4) + 1;
            let sequence = b.bit();
            let count = if lookup == 1 { lookup1_values(entries, dims) } else { entries.checked_mul(dims).filter(|&n| n <= 1 << 26).ok_or("damaged Vorbis stream: a codebook too large")? };
            if count as u64 * value_bits as u64 > b.left() as u64 + 32 {
                return bad("the setup header ends inside a codebook's lookup table");
            }
            let mult: Vec<u32> = (0..count).map(|_| b.u(value_bits)).collect();
            if entries.saturating_mul(dims) > 1 << 22 {
                return bad("a codebook too large (more than 4 M values)");
            }
            vq = vec![0f32; entries * dims];
            for e in 0..entries {
                let mut last = 0f64;
                let mut div = 1usize;
                for i in 0..dims {
                    let off = if lookup == 1 { (e / div) % count.max(1) } else { e * dims + i };
                    let v = mult.get(off).copied().unwrap_or(0) as f64 * delta + min + last;
                    vq[e * dims + i] = v as f32;
                    if sequence {
                        last = v;
                    }
                    if lookup == 1 {
                        div = div.saturating_mul(count.max(1));
                    }
                }
            }
        } else if lookup != 0 {
            return bad("a reserved codebook lookup type");
        }
        if b.eop {
            return bad("the setup header ends inside a codebook");
        }
        let used: Vec<usize> = (0..entries).filter(|&e| lengths[e] > 0).collect();
        let mut book = Codebook { dims, entries, fast: vec![(0, 0); 1 << FAST], long: Vec::new(), single: None, vq };
        if used.len() == 1 {
            if lengths[used[0]] != 1 {
                return bad("a single-entry codebook whose codeword length is not 1");
            }
            book.single = Some(used[0] as u32);
            return Ok(book);
        }
        let words = assign_codewords(&lengths)?;
        for &e in &used {
            let len = lengths[e] as u32;
            let rev = reverse(words[e], len);
            if len <= FAST {
                let mut fill = 0u32;
                while fill < (1 << (FAST - len)) {
                    book.fast[(rev | (fill << len)) as usize] = (e as u32, len as u8);
                    fill += 1;
                }
            } else {
                book.long.push((rev, len as u8, e as u32));
            }
        }
        book.long.sort_by_key(|l| l.1);
        Ok(book)
    }

    /// An entry number read in scalar context; None at the end of the packet or on an unassigned codeword.
    #[inline(always)]
    fn scalar(&self, b: &mut Lsb) -> Option<u32> {
        if let Some(e) = self.single {
            b.skip(1);
            return (!b.eop).then_some(e);
        }
        let v = b.look();
        let (e, len) = self.fast[(v & ((1 << FAST) - 1)) as usize];
        let (e, len) = if len > 0 {
            (e, len as u32)
        } else {
            let l = self.long.iter().find(|l| v & ((1u32 << l.1) - 1) == l.0)?;
            (l.2, l.1 as u32)
        };
        b.skip(len);
        (!b.eop).then_some(e)
    }

    #[inline(always)]
    fn vector(&self, b: &mut Lsb) -> Option<&[f32]> {
        let e = self.scalar(b)? as usize;
        self.vq.get(e * self.dims..(e + 1) * self.dims)
    }
}

// ---- floors, residues, mappings, modes ---------------------------------------------------------------------------
#[derive(Clone, Debug, Default)]
struct Floor1 {
    partition_class: Vec<u8>,
    class_dims: Vec<u8>,
    class_subclasses: Vec<u8>,
    class_masterbook: Vec<u8>,
    subclass_books: Vec<[i16; 8]>,
    multiplier: u32,
    xs: Vec<u32>,
    /// xs sorted: the order of the points along x.
    sorted: Vec<usize>,
    low: Vec<usize>,
    high: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
struct Residue {
    kind: u16,
    begin: usize,
    end: usize,
    partition: usize,
    classifications: usize,
    classbook: usize,
    books: Vec<[i16; 8]>,
}

#[derive(Clone, Debug, Default)]
struct Mapping {
    coupling: Vec<(usize, usize)>,
    mux: Vec<usize>,
    submaps: Vec<(usize, usize)>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Mode {
    long: bool,
    mapping: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Ident {
    pub channels: usize,
    pub rate: u32,
    pub nominal_bitrate: i32,
    pub bs0: usize,
    pub bs1: usize,
}

pub fn parse_ident(p: &[u8]) -> Result<Ident> {
    if p.len() < 30 || p[0] != 1 || &p[1..7] != b"vorbis" {
        return bad("no identification header");
    }
    let mut b = Lsb::new(&p[7..]);
    if b.u(32) != 0 {
        return bad("a Vorbis version other than 0");
    }
    let channels = b.u(8) as usize;
    let rate = b.u(32);
    b.u(32);
    let nominal_bitrate = b.u(32) as i32;
    b.u(32);
    let (e0, e1) = (b.u(4), b.u(4));
    if !b.bit() || channels == 0 || rate == 0 || !(6..=13).contains(&e0) || !(6..=13).contains(&e1) || e0 > e1 {
        return bad("an identification header with values out of range");
    }
    Ok(Ident { channels, rate, nominal_bitrate, bs0: 1 << e0, bs1: 1 << e1 })
}

/// The decoder: setup from the three headers, then one audio packet at a time.
pub struct Decoder {
    pub ident: Ident,
    books: Vec<Codebook>,
    floors: Vec<Floor1>,
    residues: Vec<Residue>,
    mappings: Vec<Mapping>,
    modes: Vec<Mode>,
    /// Windowed right halves of the previous block, per channel, and its size (0: nothing to lap yet).
    prev: Vec<Vec<f32>>,
    prev_n: usize,
    slopes: [Vec<f32>; 2],
    imdct: [Imdct; 2],
    // scratch
    spectrum: Vec<Vec<f32>>,
    floor_y: Vec<Vec<i32>>,
    time: Vec<f32>,
    order: Vec<usize>,
}

/// Channel order of the stream (4.3.9) to WAVE order, for 1 to 8 channels.
pub(crate) fn wave_order(channels: usize) -> Vec<usize> {
    match channels {
        3 => vec![0, 2, 1],
        5 => vec![0, 2, 1, 3, 4],
        6 => vec![0, 2, 1, 5, 3, 4],
        7 => vec![0, 2, 1, 6, 5, 3, 4],
        8 => vec![0, 2, 1, 7, 5, 6, 3, 4],
        n => (0..n).collect(),
    }
}

impl Decoder {
    pub fn new(ident: &[u8], setup: &[u8]) -> Result<Decoder> {
        let id = parse_ident(ident)?;
        if setup.len() < 7 || setup[0] != 5 || &setup[1..7] != b"vorbis" {
            return bad("no setup header");
        }
        let ch = id.channels;
        let mut b = Lsb::new(&setup[7..]);
        let n_books = b.u(8) as usize + 1;
        let mut books = Vec::with_capacity(n_books);
        for _ in 0..n_books {
            books.push(Codebook::read(&mut b)?);
        }
        let times = b.u(6) + 1;
        for _ in 0..times {
            if b.u(16) != 0 {
                return bad("a time domain transform value other than 0");
            }
        }
        let mut floors = Vec::new();
        for _ in 0..b.u(6) + 1 {
            match b.u(16) {
                1 => floors.push(read_floor1(&mut b, books.len())?),
                0 => return Err("Vorbis floor type 0 is not supported (only floor 1 streams play)".into()),
                _ => return bad("a reserved floor type"),
            }
        }
        let mut residues = Vec::new();
        for _ in 0..b.u(6) + 1 {
            let kind = b.u(16) as u16;
            if kind > 2 {
                return bad("a reserved residue type");
            }
            let mut r = Residue { kind, begin: b.u(24) as usize, end: b.u(24) as usize, partition: b.u(24) as usize + 1, classifications: b.u(6) as usize + 1, classbook: b.u(8) as usize, books: Vec::new() };
            if r.classbook >= books.len() {
                return bad("a residue classbook that does not exist");
            }
            let cascade: Vec<u32> = (0..r.classifications)
                .map(|_| {
                    let low = b.u(3);
                    let high = if b.bit() { b.u(5) } else { 0 };
                    high * 8 + low
                })
                .collect();
            for c in cascade {
                let mut row = [-1i16; 8];
                for (j, slot) in row.iter_mut().enumerate() {
                    if c & (1 << j) != 0 {
                        let k = b.u(8) as usize;
                        if k >= books.len() || books[k].vq.is_empty() {
                            return bad("a residue book without a value mapping");
                        }
                        *slot = k as i16;
                    }
                }
                r.books.push(row);
            }
            let cb = &books[r.classbook];
            let words = (r.classifications as f64).powi(cb.dims as i32);
            if words > cb.entries as f64 * 1.0001 + 1e-9 && cb.dims > 0 {
                return bad("a residue classbook too small for its classifications");
            }
            residues.push(r);
        }
        let mut mappings = Vec::new();
        for _ in 0..b.u(6) + 1 {
            if b.u(16) != 0 {
                return bad("a reserved mapping type");
            }
            let submaps = if b.bit() { b.u(4) as usize + 1 } else { 1 };
            let mut m = Mapping::default();
            if b.bit() {
                let steps = b.u(8) as usize + 1;
                let w = ilog(ch as i64 - 1);
                for _ in 0..steps {
                    let (mag, ang) = (b.u(w) as usize, b.u(w) as usize);
                    if mag == ang || mag >= ch || ang >= ch {
                        return bad("a coupling step with channels out of range");
                    }
                    m.coupling.push((mag, ang));
                }
            }
            if b.u(2) != 0 {
                return bad("a mapping's reserved field is set");
            }
            m.mux = vec![0; ch];
            if submaps > 1 {
                for x in m.mux.iter_mut() {
                    *x = b.u(4) as usize;
                    if *x >= submaps {
                        return bad("a channel in a submap that does not exist");
                    }
                }
            }
            for _ in 0..submaps {
                b.u(8);
                let (f, r) = (b.u(8) as usize, b.u(8) as usize);
                if f >= floors.len() || r >= residues.len() {
                    return bad("a submap with a floor or residue that does not exist");
                }
                m.submaps.push((f, r));
            }
            mappings.push(m);
        }
        let mut modes = Vec::new();
        for _ in 0..b.u(6) + 1 {
            let long = b.bit();
            let (w, t) = (b.u(16), b.u(16));
            let mapping = b.u(8) as usize;
            if w != 0 || t != 0 || mapping >= mappings.len() {
                return bad("a mode with values out of range");
            }
            modes.push(Mode { long, mapping });
        }
        if !b.bit() || b.eop {
            return bad("the setup header's framing bit is missing");
        }
        let slope = |len: usize| (0..len).map(|i| (std::f64::consts::FRAC_PI_2 * ((i as f64 + 0.5) / len as f64 * std::f64::consts::FRAC_PI_2).sin().powi(2)).sin() as f32).collect::<Vec<f32>>();
        let slopes = [slope(id.bs0 / 2), slope(id.bs1 / 2)];
        let imdct = [Imdct::new(id.bs0), Imdct::new(id.bs1)];
        Ok(Decoder {
            prev: vec![Vec::new(); ch],
            prev_n: 0,
            slopes,
            imdct,
            spectrum: vec![Vec::new(); ch],
            floor_y: vec![Vec::new(); ch],
            time: Vec::new(),
            order: wave_order(ch),
            ident: id,
            books,
            floors,
            residues,
            mappings,
            modes,
        })
    }

    /// Forgets the previous block (after a seek): the next packet only primes the decoder.
    pub fn reset(&mut self) {
        self.prev_n = 0;
    }

    /// The number of samples per channel the packet will return (0 for the first one), without decoding it;
    /// None for a packet that is not audio.
    pub fn packet_samples(&self, p: &[u8]) -> Option<usize> {
        let mut b = Lsb::new(p);
        if b.bit() {
            return None;
        }
        let m = self.modes.get(b.u(ilog(self.modes.len() as i64 - 1)) as usize)?;
        let n = if m.long { self.ident.bs1 } else { self.ident.bs0 };
        Some(if self.prev_n == 0 { 0 } else { self.prev_n / 4 + n / 4 })
    }

    #[allow(clippy::needless_range_loop)]
    /// Decodes one audio packet and appends the finished samples (interleaved) to `out`; returns how many
    /// samples per channel it added. A packet that is not audio, or is damaged before the floors, adds none.
    pub fn decode(&mut self, p: &[u8], out: &mut Vec<f32>) -> usize {
        let ch = self.ident.channels;
        let mut b = Lsb::new(p);
        if b.bit() {
            return 0;
        }
        let mode_bits = ilog(self.modes.len() as i64 - 1);
        let Some(&mode) = self.modes.get(b.u(mode_bits) as usize) else { return 0 };
        let n = if mode.long { self.ident.bs1 } else { self.ident.bs0 };
        let (prev_flag, next_flag) = if mode.long { (b.bit(), b.bit()) } else { (false, false) };
        if b.eop {
            return 0;
        }
        let half = n / 2;
        let map = &self.mappings[mode.mapping];
        // floors (4.3.2)
        let mut used = vec![false; ch];
        for c in 0..ch {
            let (fi, _) = map.submaps[map.mux[c]];
            let y = &mut self.floor_y[c];
            used[c] = decode_floor1(&self.floors[fi], &self.books, &mut b, y);
        }
        // nonzero propagate (4.3.3)
        let mut no_residue: Vec<bool> = used.iter().map(|u| !u).collect();
        for &(m, a) in &map.coupling {
            if !no_residue[m] || !no_residue[a] {
                no_residue[m] = false;
                no_residue[a] = false;
            }
        }
        for s in self.spectrum.iter_mut() {
            s.clear();
            s.resize(half, 0.0);
        }
        // residues by submap (4.3.4)
        for (si, &(_, ri)) in map.submaps.iter().enumerate() {
            let chans: Vec<usize> = (0..ch).filter(|&c| map.mux[c] == si).collect();
            let dnd: Vec<bool> = chans.iter().map(|&c| no_residue[c]).collect();
            let mut vecs: Vec<Vec<f32>> = chans.iter().map(|&c| std::mem::take(&mut self.spectrum[c])).collect();
            decode_residue(&self.residues[ri], &self.books, &mut b, &dnd, &mut vecs, half);
            for (&c, v) in chans.iter().zip(vecs) {
                self.spectrum[c] = v;
            }
        }
        // inverse coupling (4.3.5)
        for &(m, a) in map.coupling.iter().rev() {
            let (mv, av) = two(&mut self.spectrum, m, a);
            for (mm, aa) in mv.iter_mut().zip(av.iter_mut()) {
                let (vm, va) = (*mm, *aa);
                let (nm, na) = if vm > 0.0 {
                    if va > 0.0 {
                        (vm, vm - va)
                    } else {
                        (vm + va, vm)
                    }
                } else if va > 0.0 {
                    (vm, vm + va)
                } else {
                    (vm - va, vm)
                };
                *mm = nm;
                *aa = na;
            }
        }
        // floor curve times residue (4.3.6), inverse MDCT, window, overlap-add
        let returned = if self.prev_n == 0 { 0 } else { self.prev_n / 4 + n / 4 };
        let start = out.len();
        out.resize(start + returned * ch, 0.0);
        let long = mode.long as usize;
        let bs0 = self.ident.bs0;
        for c in 0..ch {
            let spec = &mut self.spectrum[c];
            if used[c] {
                let (fi, _) = map.submaps[map.mux[c]];
                apply_floor1(&self.floors[fi], &self.floor_y[c], spec);
            } else {
                spec.iter_mut().for_each(|v| *v = 0.0);
            }
            self.time.resize(n, 0.0);
            self.imdct[long].run(spec, &mut self.time);
            // window (4.3.1)
            let t = &mut self.time;
            let (ls, le, lslope) = if mode.long && !prev_flag { (n / 4 - bs0 / 4, n / 4 + bs0 / 4, &self.slopes[0]) } else { (0, half, &self.slopes[long]) };
            let (rs, re, rslope) = if mode.long && !next_flag { (3 * n / 4 - bs0 / 4, 3 * n / 4 + bs0 / 4, &self.slopes[0]) } else { (half, n, &self.slopes[long]) };
            t[..ls].iter_mut().for_each(|v| *v = 0.0);
            for (i, v) in t[ls..le].iter_mut().enumerate() {
                *v *= lslope[i];
            }
            let rn = re - rs;
            for (i, v) in t[rs..re].iter_mut().enumerate() {
                *v *= rslope[rn - 1 - i];
            }
            t[re..].iter_mut().for_each(|v| *v = 0.0);
            // overlap: the previous block's 3/4 point meets this block's 1/4 point
            if returned > 0 {
                let pn = self.prev_n;
                let prev = &self.prev[c];
                let oc = self.order.iter().position(|&o| o == c).unwrap_or(c);
                for i in 0..returned {
                    let pi = i; // index into prev's right half (pn/2 + i in its block)
                    let ci = i as isize + (n / 4) as isize - (pn / 4) as isize;
                    let pv = if pi < pn / 2 { prev[pi] } else { 0.0 };
                    let cv = if ci >= 0 && (ci as usize) < n { t[ci as usize] } else { 0.0 };
                    out[start + i * ch + oc] = pv + cv;
                }
            }
            let keep = &mut self.prev[c];
            keep.clear();
            keep.extend_from_slice(&t[half..]);
        }
        self.prev_n = n;
        returned
    }
}

fn two<T>(v: &mut [T], a: usize, b: usize) -> (&mut T, &mut T) {
    if a < b {
        let (x, y) = v.split_at_mut(b);
        (&mut x[a], &mut y[0])
    } else {
        let (x, y) = v.split_at_mut(a);
        (&mut y[0], &mut x[b])
    }
}

fn read_floor1(b: &mut Lsb, books: usize) -> Result<Floor1> {
    let mut f = Floor1::default();
    let parts = b.u(5) as usize;
    f.partition_class = (0..parts).map(|_| b.u(4) as u8).collect();
    let max_class = f.partition_class.iter().copied().max().map_or(-1, |m| m as i32);
    for _ in 0..=max_class {
        f.class_dims.push(b.u(3) as u8 + 1);
        let sub = b.u(2) as u8;
        f.class_subclasses.push(sub);
        let master = if sub > 0 { b.u(8) as u8 } else { 0 };
        if sub > 0 && master as usize >= books {
            return bad("a floor masterbook that does not exist");
        }
        f.class_masterbook.push(master);
        let mut row = [-1i16; 8];
        for slot in row.iter_mut().take(1 << sub) {
            *slot = b.u(8) as i16 - 1;
            if *slot >= books as i16 {
                return bad("a floor subclass book that does not exist");
            }
        }
        f.subclass_books.push(row);
    }
    f.multiplier = b.u(2) + 1;
    let rangebits = b.u(4);
    f.xs = vec![0, 1 << rangebits];
    for &c in &f.partition_class {
        for _ in 0..f.class_dims[c as usize] {
            f.xs.push(b.u(rangebits));
        }
    }
    if f.xs.len() > 65 {
        return bad("a floor with more than 65 points");
    }
    let mut sorted: Vec<usize> = (0..f.xs.len()).collect();
    sorted.sort_by_key(|&i| f.xs[i]);
    if sorted.windows(2).any(|w| f.xs[w[0]] == f.xs[w[1]]) {
        return bad("a floor with two points at the same x");
    }
    f.sorted = sorted;
    for i in 0..f.xs.len() {
        let (mut lo, mut hi) = (0usize, 1usize);
        let (mut lx, mut hx) = (-1i64, i64::MAX);
        for j in 0..i {
            let x = f.xs[j] as i64;
            if x < f.xs[i] as i64 && x > lx {
                lx = x;
                lo = j;
            }
            if x > f.xs[i] as i64 && x < hx {
                hx = x;
                hi = j;
            }
        }
        f.low.push(lo);
        f.high.push(hi);
    }
    if b.eop {
        return bad("the setup header ends inside a floor");
    }
    Ok(f)
}

const RANGES: [i32; 4] = [256, 128, 86, 64];

/// Floor 1 packet decode and step 1 (7.2.3, 7.2.4): the final Y values into `y` (with the step 2 flag in bit
/// 16). False when the floor is unused (or the packet ended inside it).
fn decode_floor1(f: &Floor1, books: &[Codebook], b: &mut Lsb, y: &mut Vec<i32>) -> bool {
    if !b.bit() {
        return false;
    }
    let range = RANGES[f.multiplier as usize - 1];
    let w = ilog(range as i64 - 1);
    y.clear();
    y.push(b.u(w) as i32);
    y.push(b.u(w) as i32);
    for &class in &f.partition_class {
        let class = class as usize;
        let cdim = f.class_dims[class] as usize;
        let cbits = f.class_subclasses[class] as u32;
        let csub = (1u32 << cbits) - 1;
        let mut cval = 0u32;
        if cbits > 0 {
            match books[f.class_masterbook[class] as usize].scalar(b) {
                Some(v) => cval = v,
                None => return false,
            }
        }
        for _ in 0..cdim {
            let book = f.subclass_books[class][(cval & csub) as usize];
            cval >>= cbits;
            if book >= 0 {
                match books[book as usize].scalar(b) {
                    Some(v) => y.push(v as i32),
                    None => return false,
                }
            } else {
                y.push(0);
            }
        }
    }
    if b.eop {
        return false;
    }
    // step 1: amplitude value synthesis
    let n = f.xs.len();
    let mut fin = vec![0i32; n];
    let mut flag = vec![false; n];
    fin[0] = y[0];
    fin[1] = y[1];
    flag[0] = true;
    flag[1] = true;
    for i in 2..n {
        let (lo, hi) = (f.low[i], f.high[i]);
        let predicted = render_point(f.xs[lo] as i32, fin[lo], f.xs[hi] as i32, fin[hi], f.xs[i] as i32);
        let val = y[i];
        let highroom = range - predicted;
        let lowroom = predicted;
        let room = if highroom < lowroom { highroom * 2 } else { lowroom * 2 };
        if val != 0 {
            flag[lo] = true;
            flag[hi] = true;
            flag[i] = true;
            fin[i] = if val >= room {
                if highroom > lowroom {
                    val - lowroom + predicted
                } else {
                    predicted - val + highroom - 1
                }
            } else if val & 1 == 1 {
                predicted - (val + 1) / 2
            } else {
                predicted + val / 2
            };
        } else {
            fin[i] = predicted;
        }
    }
    y.clear();
    y.extend(fin.iter().zip(&flag).map(|(&v, &fl)| v.clamp(0, range - 1) | ((fl as i32) << 16)));
    true
}

fn render_point(x0: i32, y0: i32, x1: i32, y1: i32, x: i32) -> i32 {
    let dy = y1 - y0;
    let adx = x1 - x0;
    if adx == 0 {
        return y0;
    }
    let off = dy.abs() * (x - x0) / adx;
    if dy < 0 {
        y0 - off
    } else {
        y0 + off
    }
}

/// Step 2 (curve synthesis) and the dot product: multiplies `spec` by the floor curve.
fn apply_floor1(f: &Floor1, y: &[i32], spec: &mut [f32]) {
    let n = spec.len() as i32;
    let m = f.multiplier as i32;
    let mut lx = 0i32;
    let mut ly = (y[f.sorted[0]] & 0xFFFF) * m;
    let mut hx = 0i32;
    let mut hy = ly;
    let line = |x0: i32, y0: i32, x1: i32, y1: i32, spec: &mut [f32]| {
        let dy = y1 - y0;
        let adx = x1 - x0;
        if adx <= 0 {
            return;
        }
        let base = dy / adx;
        let sy = if dy < 0 { base - 1 } else { base + 1 };
        let ady = dy.abs() - base.abs() * adx;
        let (mut yv, mut err) = (y0, 0);
        let end = x1.min(n);
        if x0 < n {
            spec[x0 as usize] *= INVERSE_DB[yv.clamp(0, 255) as usize];
        }
        let mut x = x0 + 1;
        while x < end {
            err += ady;
            if err >= adx {
                err -= adx;
                yv += sy;
            } else {
                yv += base;
            }
            spec[x as usize] *= INVERSE_DB[yv.clamp(0, 255) as usize];
            x += 1;
        }
    };
    for &i in f.sorted.iter().skip(1) {
        if y[i] >> 16 != 0 {
            hy = (y[i] & 0xFFFF) * m;
            hx = f.xs[i] as i32;
            line(lx, ly, hx, hy, spec);
            lx = hx;
            ly = hy;
        }
    }
    if hx < n {
        line(hx, hy, n, hy, spec);
    }
}

/// Residue decode (8.6.2) for the vectors of one submap; `dnd` marks the vectors not to decode.
fn decode_residue(r: &Residue, books: &[Codebook], b: &mut Lsb, dnd: &[bool], vecs: &mut [Vec<f32>], half: usize) {
    let ch = vecs.len();
    if r.kind == 2 {
        if dnd.iter().all(|&d| d) {
            return;
        }
        let mut flat = vec![0f32; half * ch];
        residue_partitions(r, books, b, &[false], std::slice::from_mut(&mut flat), half * ch, 1);
        for (i, chunk) in flat.chunks_exact(ch).enumerate() {
            for (j, &v) in chunk.iter().enumerate() {
                vecs[j][i] = v;
            }
        }
        return;
    }
    residue_partitions(r, books, b, dnd, vecs, half, r.kind);
}

fn residue_partitions(r: &Residue, books: &[Codebook], b: &mut Lsb, dnd: &[bool], vecs: &mut [Vec<f32>], size: usize, kind: u16) {
    let begin = r.begin.min(size);
    let end = r.end.min(size);
    let n_to_read = end.saturating_sub(begin);
    if n_to_read == 0 {
        return;
    }
    let parts = n_to_read / r.partition;
    let cb = &books[r.classbook];
    let per = cb.dims.max(1);
    let ch = vecs.len();
    let mut classes = vec![0u8; ch * (parts + per)];
    for pass in 0..8 {
        let mut pc = 0;
        while pc < parts {
            if pass == 0 {
                for j in 0..ch {
                    if dnd[j] {
                        continue;
                    }
                    let Some(mut temp) = cb.scalar(b) else { return };
                    for i in (0..per).rev() {
                        classes[j * (parts + per) + i + pc] = (temp as usize % r.classifications) as u8;
                        temp /= r.classifications as u32;
                    }
                }
            }
            let mut i = 0;
            while i < per && pc < parts {
                for j in 0..ch {
                    if dnd[j] {
                        continue;
                    }
                    let class = classes[j * (parts + per) + pc] as usize;
                    let book = r.books.get(class).map_or(-1, |row| row[pass]);
                    if book >= 0 {
                        let book = &books[book as usize];
                        let off = begin + pc * r.partition;
                        let v = &mut vecs[j][off..off + r.partition];
                        let ok = if kind == 0 { partition0(book, b, v) } else { partition1(book, b, v) };
                        if !ok {
                            return;
                        }
                    }
                }
                i += 1;
                pc += 1;
            }
        }
    }
}

fn partition0(book: &Codebook, b: &mut Lsb, v: &mut [f32]) -> bool {
    let dims = book.dims;
    if dims == 0 {
        return false;
    }
    let step = v.len() / dims;
    for i in 0..step {
        let Some(e) = book.vector(b) else { return false };
        for (j, &x) in e.iter().enumerate() {
            v[i + j * step] += x;
        }
    }
    true
}

fn partition1(book: &Codebook, b: &mut Lsb, v: &mut [f32]) -> bool {
    let dims = book.dims;
    if dims == 0 {
        return false;
    }
    let mut i = 0;
    while i < v.len() {
        let Some(e) = book.vector(b) else { return false };
        for &x in e {
            if i < v.len() {
                v[i] += x;
            }
            i += 1;
        }
    }
    true
}

// ---- inverse MDCT ----------------------------------------------------------------------------------------------
/// The inverse MDCT of n/2 coefficients into n samples: y[i] = sum_k X[k] cos(2pi/n (i + 1/2 + n/4)(k + 1/2)),
/// through the DCT-IV computed with an n/4-point complex FFT.
#[derive(Clone, Debug, Default)]
struct Imdct {
    n: usize,
    pre: Vec<(f32, f32)>,
    post: Vec<(f32, f32)>,
    fft_tw: Vec<(f32, f32)>,
    rev: Vec<u32>,
    buf: Vec<(f32, f32)>,
}

impl Imdct {
    fn new(n: usize) -> Imdct {
        let m = n / 2;
        let q = n / 4;
        let pi = std::f64::consts::PI;
        let pre = (0..q).map(|j| {
            let a = -pi * j as f64 / m as f64;
            (a.cos() as f32, a.sin() as f32)
        });
        let post = (0..q).map(|p| {
            let a = -pi * (4 * p + 1) as f64 / (4 * m) as f64;
            (a.cos() as f32, a.sin() as f32)
        });
        let fft_tw = (0..q / 2).map(|k| {
            let a = -2.0 * pi * k as f64 / q as f64;
            (a.cos() as f32, a.sin() as f32)
        });
        let bits = q.trailing_zeros();
        let rev = (0..q as u32).map(|i| if bits == 0 { 0 } else { i.reverse_bits() >> (32 - bits) }).collect();
        Imdct { n, pre: pre.collect(), post: post.collect(), fft_tw: fft_tw.collect(), rev, buf: vec![(0.0, 0.0); q] }
    }

    fn run(&mut self, x: &[f32], y: &mut [f32]) {
        let (n, m, q) = (self.n, self.n / 2, self.n / 4);
        // u[j] = X[2j] + i X[m-1-2j], times e^{-i pi j / m}, in bit-reversed order
        for j in 0..q {
            let (a, b) = (x[2 * j], x[m - 1 - 2 * j]);
            let (c, s) = self.pre[j];
            self.buf[self.rev[j] as usize] = (a * c - b * s, a * s + b * c);
        }
        // radix-2 FFT, decimation in time
        let mut len = 2;
        while len <= q {
            let stride = q / len;
            for start in (0..q).step_by(len) {
                for k in 0..len / 2 {
                    let (wr, wi) = self.fft_tw[k * stride];
                    let (ar, ai) = self.buf[start + k];
                    let (br, bi) = self.buf[start + k + len / 2];
                    let (tr, ti) = (br * wr - bi * wi, br * wi + bi * wr);
                    self.buf[start + k] = (ar + tr, ai + ti);
                    self.buf[start + k + len / 2] = (ar - tr, ai - ti);
                }
            }
            len <<= 1;
        }
        // z[2p] = Re d[p], z[m-1-2p] = -Im d[p]; then y from the DCT-IV's symmetries
        let mut z = std::mem::take(&mut self.buf);
        let mut zz = vec![0f32; m];
        for p in 0..q {
            let (cr, ci) = z[p];
            let (c, s) = self.post[p];
            let (dr, di) = (cr * c - ci * s, cr * s + ci * c);
            zz[2 * p] = dr;
            zz[m - 1 - 2 * p] = -di;
        }
        for i in 0..m / 2 {
            y[i] = zz[i + m / 2];
        }
        for i in m / 2..3 * m / 2 {
            y[i] = -zz[3 * m / 2 - 1 - i];
        }
        for i in 3 * m / 2..n {
            y[i] = -zz[i - 3 * m / 2];
        }
        z.iter_mut().for_each(|v| *v = (0.0, 0.0));
        self.buf = z;
    }
}

/// floor1_inverse_dB_table (Vorbis I section 10.1).
#[allow(clippy::excessive_precision)]
pub static INVERSE_DB: [f32; 256] = [
    1.0649863e-07, 1.1341951e-07, 1.2079015e-07, 1.2863978e-07, 1.3699951e-07, 1.4590251e-07, 1.5538408e-07,
    1.6548181e-07, 1.7623575e-07, 1.8768855e-07, 1.9988561e-07, 2.1287530e-07, 2.2670913e-07, 2.4144197e-07,
    2.5713223e-07, 2.7384213e-07, 2.9163793e-07, 3.1059021e-07, 3.3077411e-07, 3.5226968e-07, 3.7516214e-07,
    3.9954229e-07, 4.2550680e-07, 4.5315863e-07, 4.8260743e-07, 5.1396998e-07, 5.4737065e-07, 5.8294187e-07,
    6.2082472e-07, 6.6116941e-07, 7.0413592e-07, 7.4989464e-07, 7.9862701e-07, 8.5052630e-07, 9.0579828e-07,
    9.6466216e-07, 1.0273513e-06, 1.0941144e-06, 1.1652161e-06, 1.2409384e-06, 1.3215816e-06, 1.4074654e-06,
    1.4989305e-06, 1.5963394e-06, 1.7000785e-06, 1.8105592e-06, 1.9282195e-06, 2.0535261e-06, 2.1869758e-06,
    2.3290978e-06, 2.4804557e-06, 2.6416497e-06, 2.8133190e-06, 2.9961443e-06, 3.1908506e-06, 3.3982101e-06,
    3.6190449e-06, 3.8542308e-06, 4.1047004e-06, 4.3714470e-06, 4.6555282e-06, 4.9580707e-06, 5.2802740e-06,
    5.6234160e-06, 5.9888572e-06, 6.3780469e-06, 6.7925283e-06, 7.2339451e-06, 7.7040476e-06, 8.2047000e-06,
    8.7378876e-06, 9.3057248e-06, 9.9104632e-06, 1.0554501e-05, 1.1240392e-05, 1.1970856e-05, 1.2748789e-05,
    1.3577278e-05, 1.4459606e-05, 1.5399272e-05, 1.6400004e-05, 1.7465768e-05, 1.8600792e-05, 1.9809576e-05,
    2.1096914e-05, 2.2467911e-05, 2.3928002e-05, 2.5482978e-05, 2.7139006e-05, 2.8902651e-05, 3.0780908e-05,
    3.2781225e-05, 3.4911534e-05, 3.7180282e-05, 3.9596466e-05, 4.2169667e-05, 4.4910090e-05, 4.7828601e-05,
    5.0936773e-05, 5.4246931e-05, 5.7772202e-05, 6.1526565e-05, 6.5524908e-05, 6.9783085e-05, 7.4317983e-05,
    7.9147585e-05, 8.4291040e-05, 8.9768747e-05, 9.5602426e-05, 0.00010181521, 0.00010843174, 0.00011547824,
    0.00012298267, 0.00013097477, 0.00013948625, 0.00014855085, 0.00015820453, 0.00016848555, 0.00017943469,
    0.00019109536, 0.00020351382, 0.00021673929, 0.00023082423, 0.00024582449, 0.00026179955, 0.00027881276,
    0.00029693158, 0.00031622787, 0.00033677814, 0.00035866388, 0.00038197188, 0.00040679456, 0.00043323036,
    0.00046138411, 0.00049136745, 0.00052329927, 0.00055730621, 0.00059352311, 0.00063209358, 0.00067317058,
    0.00071691700, 0.00076350630, 0.00081312324, 0.00086596457, 0.00092223983, 0.00098217216, 0.0010459992,
    0.0011139742, 0.0011863665, 0.0012634633, 0.0013455702, 0.0014330129, 0.0015261382, 0.0016253153,
    0.0017309374, 0.0018434235, 0.0019632195, 0.0020908006, 0.0022266726, 0.0023713743, 0.0025254795,
    0.0026895994, 0.0028643847, 0.0030505286, 0.0032487691, 0.0034598925, 0.0036847358, 0.0039241906,
    0.0041792066, 0.0044507950, 0.0047400328, 0.0050480668, 0.0053761186, 0.0057254891, 0.0060975636,
    0.0064938176, 0.0069158225, 0.0073652516, 0.0078438871, 0.0083536271, 0.0088964928, 0.009474637, 0.010090352,
    0.010746080, 0.011444421, 0.012188144, 0.012980198, 0.013823725, 0.014722068, 0.015678791, 0.016697687,
    0.017782797, 0.018938423, 0.020169149, 0.021479854, 0.022875735, 0.024362330, 0.025945531, 0.027631618,
    0.029427276, 0.031339626, 0.033376252, 0.035545228, 0.037855157, 0.040315199, 0.042935108, 0.045725273,
    0.048696758, 0.051861348, 0.055231591, 0.058820850, 0.062643361, 0.066714279, 0.071049749, 0.075666962,
    0.080584227, 0.085821044, 0.091398179, 0.097337747, 0.10366330, 0.11039993, 0.11757434, 0.12521498,
    0.13335215, 0.14201813, 0.15124727, 0.16107617, 0.17154380, 0.18269168, 0.19456402, 0.20720788, 0.22067342,
    0.23501402, 0.25028656, 0.26655159, 0.28387361, 0.30232132, 0.32196786, 0.34289114, 0.36517414, 0.38890521,
    0.41417847, 0.44109412, 0.46975890, 0.50028648, 0.53279791, 0.56742212, 0.60429640, 0.64356699, 0.68538959,
    0.72993007, 0.77736504, 0.82788260, 0.88168307, 0.9389798, 1.0
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codewords_follow_the_specification_example() {
        let w = assign_codewords(&[2, 4, 4, 4, 4, 2, 3, 3]).unwrap();
        assert_eq!(w, vec![0b00, 0b0100, 0b0101, 0b0110, 0b0111, 0b10, 0b110, 0b111]);
        assert!(assign_codewords(&[1, 1, 1]).is_err());
        // room only deeper than asked inside the left subtree: the walk must take the right one
        assert_eq!(assign_codewords(&[3, 3, 4, 2]).unwrap(), vec![0b000, 0b001, 0b0100, 0b10]);
        assert_eq!(assign_codewords(&[1, 0, 2]).unwrap(), vec![0, 0, 0b10]);
    }

    #[test]
    fn helpers_match_the_specification() {
        assert_eq!(lookup1_values(81, 4), 3);
        assert_eq!(lookup1_values(80, 4), 2);
        assert_eq!(lookup1_values(1, 2), 1);
        assert_eq!(render_point(0, 10, 10, 0, 5), 5);
        assert_eq!(render_point(0, 0, 3, 10, 1), 3);
        assert_eq!(float32_unpack(0x6060_0000 | 1), 2f64.powi(771 - 788));
        assert!(INVERSE_DB.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(INVERSE_DB[255], 1.0);
        assert_eq!(wave_order(6), vec![0, 2, 1, 5, 3, 4]);
    }

    #[test]
    fn fast_imdct_equals_the_definition() {
        for n in [64usize, 256, 2048] {
            let m = n / 2;
            let x: Vec<f32> = (0..m).map(|k| ((k * 7919 % 113) as f32 - 56.0) / 57.0).collect();
            let mut y = vec![0f32; n];
            Imdct::new(n).run(&x, &mut y);
            let mut worst = 0f64;
            for (i, &got) in y.iter().enumerate() {
                let want: f64 = (0..m).map(|k| x[k] as f64 * (2.0 * std::f64::consts::PI / n as f64 * (i as f64 + 0.5 + n as f64 / 4.0) * (k as f64 + 0.5)).cos()).sum();
                worst = worst.max((got as f64 - want).abs());
            }
            assert!(worst < 2e-3 * (m as f64).sqrt(), "n {n}: {worst}");
        }
    }
}
