//! DVB subtitles (ETSI EN 300 743): display sets of segments (display definition, page composition, region
//! composition, CLUT definition, object data, end of display set) decoded into timed bitmaps. Regions are pixel
//! buffers of CLUT indices that objects are drawn into; a page shows a list of regions at their places.

use super::picture::{Bitmap, Shown};
use std::collections::HashMap;

/// One CLUT family: the 4-, 16- and 256-entry CLUTs as straight RGBA.
#[derive(Clone)]
struct Clut {
    c2: [[u8; 4]; 4],
    c4: [[u8; 4]; 16],
    c8: [[u8; 4]; 256],
}

/// A colour given in percent of full intensity, with T percent transparency.
fn pct(r: f64, g: f64, b: f64, t: f64) -> [u8; 4] {
    let q = |v: f64| (v * 255.0 / 100.0).round().clamp(0.0, 255.0) as u8;
    [q(r), q(g), q(b), ((100.0 - t) * 255.0 / 100.0).round() as u8]
}

impl Default for Clut {
    /// The default CLUTs (EN 300 743 section 10).
    fn default() -> Clut {
        let c2 = [pct(0.0, 0.0, 0.0, 100.0), pct(100.0, 100.0, 100.0, 0.0), pct(0.0, 0.0, 0.0, 0.0), pct(50.0, 50.0, 50.0, 0.0)];
        let c4 = std::array::from_fn(|i| {
            let b = |k: u32| ((i >> (4 - k)) & 1) as f64; // b1 is the most significant bit
            if b(1) == 0.0 {
                if i == 0 { pct(0.0, 0.0, 0.0, 100.0) } else { pct(100.0 * b(4), 100.0 * b(3), 100.0 * b(2), 0.0) }
            } else {
                pct(50.0 * b(4), 50.0 * b(3), 50.0 * b(2), 0.0)
            }
        });
        let c8 = std::array::from_fn(|i| {
            let b = |k: u32| ((i >> (8 - k)) & 1) as f64;
            let mix = |lo: f64, hi: f64, base: f64, l: u32, h: u32| lo * b(l) + hi * b(h) + base;
            let (r, g, bl) = ((8, 4), (7, 3), (6, 2));
            match (b(1) == 1.0, b(5) == 1.0) {
                (false, false) if b(2) + b(3) + b(4) == 0.0 => {
                    if b(6) + b(7) + b(8) == 0.0 { pct(0.0, 0.0, 0.0, 100.0) } else { pct(100.0 * b(8), 100.0 * b(7), 100.0 * b(6), 75.0) }
                }
                (false, false) => pct(mix(33.3, 66.7, 0.0, r.0, r.1), mix(33.3, 66.7, 0.0, g.0, g.1), mix(33.3, 66.7, 0.0, bl.0, bl.1), 0.0),
                (false, true) => pct(mix(33.3, 66.7, 0.0, r.0, r.1), mix(33.3, 66.7, 0.0, g.0, g.1), mix(33.3, 66.7, 0.0, bl.0, bl.1), 50.0),
                (true, false) => pct(mix(16.7, 33.3, 50.0, r.0, r.1), mix(16.7, 33.3, 50.0, g.0, g.1), mix(16.7, 33.3, 50.0, bl.0, bl.1), 0.0),
                (true, true) => pct(mix(16.7, 33.3, 0.0, r.0, r.1), mix(16.7, 33.3, 0.0, g.0, g.1), mix(16.7, 33.3, 0.0, bl.0, bl.1), 0.0),
            }
        });
        Clut { c2, c4, c8 }
    }
}

/// A CLUT entry (Y, Cr, Cb, T) as straight RGBA: Y = 0 is fully clear; the colours are BT.601 as the standard says.
fn entry(y: u8, cr: u8, cb: u8, t: u8) -> [u8; 4] {
    if y == 0 {
        return [0, 0, 0, 0];
    }
    let y = (y.max(16) as f64 - 16.0) * 255.0 / 219.0;
    let cb = (cb as f64 - 128.0) * 255.0 / 224.0;
    let cr = (cr as f64 - 128.0) * 255.0 / 224.0;
    let r = y + 1.402 * cr;
    let b = y + 1.772 * cb;
    let g = (y - 0.299 * r - 0.114 * b) / 0.587;
    let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [q(r), q(g), q(b), 255 - t]
}

struct Region {
    w: usize,
    h: usize,
    /// Bits per pixel: 2, 4 or 8.
    depth: u8,
    clut: u8,
    px: Vec<u8>,
    /// The objects drawn in it: (object id, x, y).
    objects: Vec<(u16, usize, usize)>,
}

/// Reads bits MSB first.
struct Bits<'a> {
    d: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn get(&mut self, n: usize) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            let b = self.d.get(self.at / 8).map_or(0, |b| (b >> (7 - self.at % 8)) & 1);
            v = v << 1 | b as u32;
            self.at += 1;
        }
        v
    }

    fn align(&mut self) {
        self.at = self.at.div_ceil(8) * 8;
    }
}

/// The DVB decoder's state across display sets.
#[derive(Default)]
pub struct Decoder {
    display: Option<(u32, u32)>,
    window: (i32, i32),
    regions: HashMap<u8, Region>,
    cluts: HashMap<u8, Clut>,
    /// The page's regions shown (region id, x, y) and its time-out in seconds.
    page: Vec<(u8, i32, i32)>,
    timeout: f64,
}

impl Decoder {
    /// The size the pictures are placed in: the display definition's, else 720 x 576.
    pub fn size(&self) -> (u32, u32) {
        self.display.unwrap_or((720, 576))
    }

    /// Reads one packet's segments (a display set, or part of one) at `ms`; at its end the pictures shown from
    /// then on are given (None: the packet changed nothing shown).
    pub fn packet(&mut self, ms: f64, data: &[u8]) -> Option<Shown> {
        // a PES data field starts with data_identifier 0x20 and subtitle_stream_id 0x00
        let d = if data.len() >= 2 && data[0] == 0x20 && data[1] == 0x00 { &data[2..] } else { data };
        let mut i = 0;
        let mut composed = false;
        while i + 6 <= d.len() && d[i] == 0x0F {
            let kind = d[i + 1];
            let len = u16::from_be_bytes([d[i + 4], d[i + 5]]) as usize;
            let end = (i + 6 + len).min(d.len());
            let s = &d[i + 6..end];
            match kind {
                0x14 => self.display_definition(s),
                0x10 => {
                    self.page_composition(s);
                    composed = true;
                }
                0x11 => self.region_composition(s),
                0x12 => self.clut_definition(s),
                0x13 => self.object_data(s),
                _ => {}
            }
            i = end;
        }
        if !composed {
            return None;
        }
        let mut bitmaps = Vec::new();
        for &(id, x, y) in &self.page {
            let Some(r) = self.regions.get(&id) else { continue };
            let clut = self.cluts.get(&r.clut).cloned().unwrap_or_default();
            let rgba: Vec<u8> = r.px.iter().flat_map(|&c| match r.depth {
                2 => clut.c2[c as usize & 3],
                4 => clut.c4[c as usize & 15],
                _ => clut.c8[c as usize],
            }).collect();
            if rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
                continue;
            }
            bitmaps.push(Bitmap { x: x + self.window.0, y: y + self.window.1, w: r.w as u32, h: r.h as u32, rgba });
        }
        let end = if self.timeout > 0.0 { ms + self.timeout * 1000.0 } else { f64::INFINITY };
        Some(Shown { start_ms: ms, end_ms: end, bitmaps })
    }

    fn display_definition(&mut self, s: &[u8]) {
        if s.len() < 5 {
            return;
        }
        let w = u16::from_be_bytes([s[1], s[2]]) as u32 + 1;
        let h = u16::from_be_bytes([s[3], s[4]]) as u32 + 1;
        self.display = Some((w, h));
        self.window = (0, 0);
        if s[0] & 0x08 != 0 && s.len() >= 13 {
            self.window = (u16::from_be_bytes([s[5], s[6]]) as i32, u16::from_be_bytes([s[9], s[10]]) as i32);
        }
    }

    fn page_composition(&mut self, s: &[u8]) {
        if s.len() < 2 {
            return;
        }
        self.timeout = s[0] as f64;
        let state = (s[1] >> 2) & 3;
        if state == 2 {
            // a mode change: a new epoch, everything before is gone
            self.regions.clear();
            self.cluts.clear();
        }
        self.page = s[2..].as_chunks::<6>().0.iter().map(|e| (e[0], u16::from_be_bytes([e[2], e[3]]) as i32, u16::from_be_bytes([e[4], e[5]]) as i32)).collect();
    }

    fn region_composition(&mut self, s: &[u8]) {
        if s.len() < 10 {
            return;
        }
        let id = s[0];
        let fill = s[1] & 0x08 != 0;
        let (w, h) = (u16::from_be_bytes([s[2], s[3]]) as usize, u16::from_be_bytes([s[4], s[5]]) as usize);
        if w == 0 || h == 0 || w * h > 1 << 24 {
            return;
        }
        let depth = match (s[6] >> 2) & 7 {
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let clut = s[7];
        let code = match depth {
            8 => s[8],
            4 => s[9] >> 4,
            _ => (s[9] >> 2) & 3,
        };
        let r = self.regions.entry(id).or_insert_with(|| Region { w, h, depth, clut, px: vec![0; w * h], objects: Vec::new() });
        if r.w != w || r.h != h {
            *r = Region { w, h, depth, clut, px: vec![0; w * h], objects: Vec::new() };
        }
        r.depth = depth;
        r.clut = clut;
        if fill {
            r.px.fill(code);
        }
        r.objects.clear();
        let mut i = 10;
        while i + 6 <= s.len() {
            let obj = u16::from_be_bytes([s[i], s[i + 1]]);
            let kind = s[i + 2] >> 6;
            let x = ((s[i + 2] as usize & 0x0F) << 8) | s[i + 3] as usize;
            let y = ((s[i + 4] as usize & 0x0F) << 8) | s[i + 5] as usize;
            r.objects.push((obj, x, y));
            i += if kind == 1 || kind == 2 { 8 } else { 6 };
        }
    }

    fn clut_definition(&mut self, s: &[u8]) {
        if s.is_empty() {
            return;
        }
        let c = self.cluts.entry(s[0]).or_default();
        let mut i = 2;
        while i + 2 <= s.len() {
            let id = s[i] as usize;
            let flags = s[i + 1];
            let rgba = if flags & 1 != 0 {
                if i + 6 > s.len() {
                    break;
                }
                let e = entry(s[i + 2], s[i + 3], s[i + 4], s[i + 5]);
                i += 6;
                e
            } else {
                if i + 4 > s.len() {
                    break;
                }
                // reduced range: the most significant bits of each value
                let v = u16::from_be_bytes([s[i + 2], s[i + 3]]);
                let e = entry(((v >> 10) as u8) << 2, (((v >> 6) & 15) as u8) << 4, (((v >> 2) & 15) as u8) << 4, ((v & 3) as u8) << 6);
                i += 4;
                e
            };
            if flags & 0x80 != 0 && id < 4 {
                c.c2[id] = rgba;
            }
            if flags & 0x40 != 0 && id < 16 {
                c.c4[id] = rgba;
            }
            if flags & 0x20 != 0 {
                c.c8[id] = rgba;
            }
        }
    }

    fn object_data(&mut self, s: &[u8]) {
        if s.len() < 7 {
            return;
        }
        let id = u16::from_be_bytes([s[0], s[1]]);
        let method = (s[2] >> 2) & 3;
        let non_modifying = s[2] & 2 != 0;
        if method != 0 {
            return; // character strings and progressive (zlib) pixels are not decoded
        }
        let top = u16::from_be_bytes([s[3], s[4]]) as usize;
        let bottom = u16::from_be_bytes([s[5], s[6]]) as usize;
        let top_data = &s[7..(7 + top).min(s.len())];
        let bottom_data = if bottom == 0 { top_data } else { &s[(7 + top).min(s.len())..(7 + top + bottom).min(s.len())] };
        for r in self.regions.values_mut() {
            let places: Vec<(usize, usize)> = r.objects.iter().filter(|o| o.0 == id).map(|o| (o.1, o.2)).collect();
            for (x, y) in places {
                draw_field(r, top_data, x, y, non_modifying);
                draw_field(r, bottom_data, x, y + 1, non_modifying);
            }
        }
    }
}

/// Draws one field's pixel-data sub-blocks into a region: lines from (`x`, `y`) on, every second line.
fn draw_field(r: &mut Region, d: &[u8], x0: usize, y0: usize, non_modifying: bool) {
    let mut map24: [u8; 4] = [0x0, 0x7, 0x8, 0xF];
    let mut map28: [u8; 4] = [0x00, 0x77, 0x88, 0xFF];
    let mut map48: [u8; 16] = std::array::from_fn(|i| (i as u8) << 4 | i as u8);
    let (mut x, mut y) = (x0, y0);
    let mut b = Bits { d, at: 0 };
    while b.at / 8 < d.len() {
        let kind = b.get(8);
        // put `n` pixels of code `c` (string depth `bits`) on the line, through the map for the region's depth
        let put = |r: &mut Region, x: &mut usize, n: usize, c: u8, bits: u8| {
            let v = match (bits, r.depth) {
                (2, 4) => map24[c as usize & 3],
                (2, 8) => map28[c as usize & 3],
                (4, 8) => map48[c as usize & 15],
                (8, 4) => c >> 4,
                (8, 2) | (4, 2) => (c >> (bits - 2)) & 3,
                _ => c,
            };
            if y < r.h {
                let n = n.min(r.w.saturating_sub(*x));
                if !(non_modifying && c == 1) {
                    r.px[y * r.w + *x..y * r.w + *x + n].fill(v);
                }
                *x += n;
            }
        };
        match kind {
            0x10 => {
                loop {
                    let c = b.get(2);
                    if c != 0 {
                        put(r, &mut x, 1, c as u8, 2);
                        continue;
                    }
                    if b.get(1) == 1 {
                        let n = b.get(3) as usize + 3;
                        let c = b.get(2) as u8;
                        put(r, &mut x, n, c, 2);
                        continue;
                    }
                    if b.get(1) == 1 {
                        put(r, &mut x, 1, 0, 2);
                        continue;
                    }
                    match b.get(2) {
                        0 => break,
                        1 => put(r, &mut x, 2, 0, 2),
                        2 => {
                            let n = b.get(4) as usize + 12;
                            let c = b.get(2) as u8;
                            put(r, &mut x, n, c, 2);
                        }
                        _ => {
                            let n = b.get(8) as usize + 29;
                            let c = b.get(2) as u8;
                            put(r, &mut x, n, c, 2);
                        }
                    }
                    if b.at / 8 >= d.len() {
                        break;
                    }
                }
                b.align();
            }
            0x11 => {
                loop {
                    let c = b.get(4);
                    if c != 0 {
                        put(r, &mut x, 1, c as u8, 4);
                        continue;
                    }
                    if b.get(1) == 0 {
                        let n = b.get(3) as usize;
                        if n == 0 {
                            break;
                        }
                        put(r, &mut x, n + 2, 0, 4);
                        continue;
                    }
                    if b.get(1) == 0 {
                        let n = b.get(2) as usize + 4;
                        let c = b.get(4) as u8;
                        put(r, &mut x, n, c, 4);
                        continue;
                    }
                    match b.get(2) {
                        0 => put(r, &mut x, 1, 0, 4),
                        1 => put(r, &mut x, 2, 0, 4),
                        2 => {
                            let n = b.get(4) as usize + 9;
                            let c = b.get(4) as u8;
                            put(r, &mut x, n, c, 4);
                        }
                        _ => {
                            let n = b.get(8) as usize + 25;
                            let c = b.get(4) as u8;
                            put(r, &mut x, n, c, 4);
                        }
                    }
                    if b.at / 8 >= d.len() {
                        break;
                    }
                }
                b.align();
            }
            0x12 => loop {
                let c = b.get(8);
                if c != 0 {
                    put(r, &mut x, 1, c as u8, 8);
                    continue;
                }
                let long = b.get(1) == 1;
                let n = b.get(7) as usize;
                if !long {
                    if n == 0 {
                        break;
                    }
                    put(r, &mut x, n, 0, 8);
                } else {
                    let c = b.get(8) as u8;
                    put(r, &mut x, n, c, 8);
                }
                if b.at / 8 >= d.len() {
                    break;
                }
            },
            0x20 => map24 = std::array::from_fn(|_| b.get(4) as u8),
            0x21 => map28 = std::array::from_fn(|_| b.get(8) as u8),
            0x22 => map48 = std::array::from_fn(|_| b.get(8) as u8),
            0xF0 => {
                x = x0;
                y += 2;
            }
            _ => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subs::picture::{decode, Codec, Packet, Packets};

    /// Each channel within one step: the standard gives percentages, which round either way at .5.
    fn near(got: [u8; 4], want: [u8; 4]) {
        for k in 0..4 {
            assert!((got[k] as i32 - want[k] as i32).abs() <= 1, "{got:?} is not {want:?}");
        }
    }

    #[test]
    fn the_default_two_bit_clut_is_clear_white_black_and_grey() {
        let c = Clut::default().c2;
        assert_eq!(c[0][3], 0); // 00: T = 100 %
        near(c[1], [255, 255, 255, 255]); // 01: white
        near(c[2], [0, 0, 0, 255]); // 10: black
        near(c[3], [128, 128, 128, 255]); // 11: 50 % grey
    }

    #[test]
    fn the_default_four_bit_clut_follows_its_bits() {
        let c = Clut::default().c4;
        assert_eq!(c[0][3], 0); // 0000: T = 100 %
        // b1 = 0: R = 100 % x b4, G = 100 % x b3, B = 100 % x b2
        near(c[1], [255, 0, 0, 255]);
        near(c[2], [0, 255, 0, 255]);
        near(c[4], [0, 0, 255, 255]);
        near(c[5], [255, 0, 255, 255]);
        near(c[7], [255, 255, 255, 255]);
        // b1 = 1: the same at 50 %
        near(c[8], [0, 0, 0, 255]);
        near(c[9], [128, 0, 0, 255]);
        near(c[12], [0, 0, 128, 255]);
        near(c[15], [128, 128, 128, 255]);
    }

    #[test]
    fn the_default_eight_bit_clut_follows_its_four_sections() {
        let c = Clut::default().c8;
        assert_eq!(c[0][3], 0); // 0000 0000: T = 100 %
        // 0000 0bbb: 100 % colours at 75 % transparency, opacity 25 % = 64
        near(c[1], [255, 0, 0, 64]);
        near(c[2], [0, 255, 0, 64]);
        near(c[4], [0, 0, 255, 64]);
        near(c[7], [255, 255, 255, 64]);
        // b1 = 0, b5 = 0, some of b2 to b4 set: 33,3 % x b8 + 66,7 % x b4 and so on, opaque
        near(c[16], [170, 0, 0, 255]);
        near(c[17], [255, 0, 0, 255]);
        near(c[32], [0, 170, 0, 255]);
        near(c[64], [0, 0, 170, 255]);
        // b1 = 0, b5 = 1: the same at 50 % transparency
        near(c[8], [0, 0, 0, 128]);
        near(c[9], [85, 0, 0, 128]);
        near(c[24], [170, 0, 0, 128]);
        // b1 = 1, b5 = 0: 16,7 % x b8 + 33,3 % x b4 + 50 %
        near(c[128], [128, 128, 128, 255]);
        near(c[129], [170, 128, 128, 255]);
        near(c[144], [213, 128, 128, 255]);
        // b1 = 1, b5 = 1: 16,7 % x b8 + 33,3 % x b4
        near(c[136], [0, 0, 0, 255]);
        near(c[137], [43, 0, 0, 255]);
        near(c[255], [128, 128, 128, 255]);
    }

    #[test]
    fn a_clut_entry_with_y_zero_is_fully_clear_and_other_entries_follow_bt601() {
        assert_eq!(entry(0, 128, 128, 0), [0, 0, 0, 0]);
        // even with a colour and no transparency given: Y = 0 is full transparency
        assert_eq!(entry(0, 240, 90, 0), [0, 0, 0, 0]);
        assert_eq!(entry(235, 128, 128, 0), [255, 255, 255, 255]);
        assert_eq!(entry(16, 128, 128, 0), [0, 0, 0, 255]);
        // T counts down from opaque: alpha = 255 - T
        assert_eq!(entry(235, 128, 128, 100)[3], 155);
        // Y 81, Cr 240, Cb 90 (BT.601): R = 75.68 + 1.402 x 127.5 = 254.4, B = 75.68 - 1.772 x 43.26 = -1, G = -0.5
        assert_eq!(entry(81, 240, 90, 0), [254, 0, 0, 255]);
    }

    fn seg(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0x0F, kind, 0x00, 0x01];
        v.extend_from_slice(&(body.len() as u16).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    /// A PES data field: data identifier, stream id, segments, end marker.
    fn pes(segs: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![0x20, 0x00];
        for s in segs {
            v.extend_from_slice(s);
        }
        v.push(0xFF);
        v
    }

    /// A page composition: time-out, state (0 normal, 1 acquisition point, 2 mode change), regions (id, x, y).
    fn page(timeout: u8, state: u8, regions: &[(u8, u16, u16)]) -> Vec<u8> {
        let mut b = vec![timeout, state << 2];
        for &(id, x, y) in regions {
            b.push(id);
            b.push(0);
            b.extend_from_slice(&x.to_be_bytes());
            b.extend_from_slice(&y.to_be_bytes());
        }
        seg(0x10, &b)
    }

    /// A region composition: id, fill flag, size (w, h), compatibility and depth (1 = 2 bit, 2 = 4 bit, 3 = 8 bit),
    /// CLUT id, the 8, 4 and 2 bit fill codes, and the objects (id, x, y).
    fn region(id: u8, fill: bool, (w, h): (u16, u16), depth: u8, clut: u8, codes: (u8, u8, u8), objs: &[(u16, u16, u16)]) -> Vec<u8> {
        let mut b = vec![id, if fill { 0x08 } else { 0 }];
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.push(depth << 5 | depth << 2);
        b.push(clut);
        b.push(codes.0);
        b.push(codes.1 << 4 | codes.2 << 2);
        for &(o, x, y) in objs {
            b.extend_from_slice(&o.to_be_bytes());
            b.push((x >> 8) as u8 & 0x0F);
            b.push(x as u8);
            b.push((y >> 8) as u8 & 0x0F);
            b.push(y as u8);
        }
        seg(0x11, &b)
    }

    /// An object (id 1, coded pixels, not non-modifying) from its two fields' data blocks, with the stuffing
    /// octet the standard adds when the two lengths sum to an even number.
    fn object(top: &[u8], bottom: &[u8]) -> Vec<u8> {
        let mut b = vec![0x00, 0x01, 0x00];
        b.extend_from_slice(&(top.len() as u16).to_be_bytes());
        b.extend_from_slice(&(bottom.len() as u16).to_be_bytes());
        b.extend_from_slice(top);
        b.extend_from_slice(bottom);
        if (top.len() + bottom.len()).is_multiple_of(2) {
            b.push(0x00);
        }
        seg(0x13, &b)
    }

    fn at(b: &Bitmap, x: usize, y: usize) -> [u8; 4] {
        let i = (y * b.w as usize + x) * 4;
        [b.rgba[i], b.rgba[i + 1], b.rgba[i + 2], b.rgba[i + 3]]
    }

    /// A display set: a mode-change page with a time-out of 5 s showing region 1 at (`x`, `y`), the region (8 x 4,
    /// 4 bits, filled with code 9, an object at (2, 0)), a CLUT redefining entries 1, 3 and 4, the object and end.
    ///
    /// The object's top field (lines 0 and 2), 4-bit strings:
    ///   line 0: 0001 | 0000 10 01 0011 (run 5 of colour 3) | 0000 0000 (end)        = 10 93 00
    ///   line 2: 0010 | 0000 1101 (two 0s) | 0101 | 0000 0000 (end)                   = 20 D5 00
    /// the bottom field (lines 1 and 3):
    ///   line 1: 0000 0001 (run of 3 zeros) | 0100 | 0000 0000 (end) | 0000 stuffing    = 01 40 00
    ///   line 3: 1111 | 0000 0000 (end) | 0000 stuffing                                  = F0 00
    /// each string after a data type 0x11 and followed by the end of line code 0xF0.
    fn four_bit_set(x: u16, y: u16) -> Vec<Vec<u8>> {
        let top = [0x11, 0x10, 0x93, 0x00, 0xF0, 0x11, 0x20, 0xD5, 0x00, 0xF0];
        let bottom = [0x11, 0x01, 0x40, 0x00, 0xF0, 0x11, 0xF0, 0x00, 0xF0];
        let clut = [
            0x01, 0x00, // CLUT 1
            0x01, 0x41, 81, 240, 90, 0, // entry 1, 4-bit, full range: Y 81, Cr 240, Cb 90, T 0
            0x03, 0x41, 235, 128, 128, 0, // entry 3: white
            0x04, 0x41, 16, 128, 128, 0, // entry 4: black (the default is blue)
        ];
        vec![
            page(5, 2, &[(1, x, y)]),
            region(1, true, (8, 4), 2, 1, (0, 9, 0), &[(1, 2, 0)]),
            seg(0x12, &clut),
            object(&top, &bottom),
            seg(0x80, &[]),
        ]
    }

    /// The colour each pixel code of `four_bit_set` shows: the CDS's 1, 3, 4; the defaults for the rest.
    fn four_bit_colour(code: u8) -> [u8; 4] {
        match code {
            0 => [0, 0, 0, 0],
            1 => [254, 0, 0, 255],
            2 => [0, 255, 0, 255],
            3 => [255, 255, 255, 255],
            4 => [0, 0, 0, 255],
            5 => [255, 0, 255, 255],
            9 => [128, 0, 0, 255],
            _ => [128, 128, 128, 255], // 15
        }
    }

    /// The pixel codes the set above leaves in its 8 x 4 region.
    const FOUR_BIT_CODES: [[u8; 8]; 4] = [
        [9, 9, 1, 3, 3, 3, 3, 3],
        [9, 9, 0, 0, 0, 4, 9, 9],
        [9, 9, 2, 0, 0, 5, 9, 9],
        [9, 9, 15, 9, 9, 9, 9, 9],
    ];

    #[test]
    fn a_four_bit_display_set_shows_its_region_with_the_runs_and_both_fields() {
        let mut d = Decoder::default();
        let s = d.packet(40_000.0, &pes(&four_bit_set(16, 32))).unwrap();
        assert_eq!(s.start_ms, 40_000.0);
        // page_time_out 5 s
        assert_eq!(s.end_ms, 45_000.0);
        assert_eq!(s.bitmaps.len(), 1);
        let b = &s.bitmaps[0];
        assert_eq!((b.x, b.y, b.w, b.h), (16, 32, 8, 4));
        for (y, row) in FOUR_BIT_CODES.iter().enumerate() {
            for (x, &code) in row.iter().enumerate() {
                near(at(b, x, y), four_bit_colour(code));
            }
        }
        assert_eq!(d.size(), (720, 576));
    }

    #[test]
    fn a_two_bit_string_has_every_run_form_and_a_missing_bottom_field_repeats_the_top() {
        // line: 01 | 11 | 00 1 000 10 (3 x colour 2) | 00 01 (one 0) | 00 00 00 (end) | 00 stuffing = 72 21 00
        let top = [0x10, 0x72, 0x21, 0x00, 0xF0];
        let segs = [
            page(0, 2, &[(1, 0, 0)]),
            region(1, false, (6, 2), 1, 0, (0, 0, 0), &[(1, 0, 0)]),
            object(&top, &[]),
            seg(0x80, &[]),
        ];
        let mut d = Decoder::default();
        let s = d.packet(0.0, &pes(&segs)).unwrap();
        // page_time_out 0 sets no end
        assert_eq!(s.end_ms, f64::INFINITY);
        let b = &s.bitmaps[0];
        assert_eq!((b.w, b.h), (6, 2));
        // the default 2-bit CLUT: 0 clear, 1 white, 2 black, 3 grey; line 1 is line 0 again
        let want = [[255, 255, 255, 255], [128, 128, 128, 255], [0, 0, 0, 255], [0, 0, 0, 255], [0, 0, 0, 255], [0, 0, 0, 0]];
        for y in 0..2 {
            for (x, w) in want.iter().enumerate() {
                near(at(b, x, y), *w);
            }
        }
    }

    #[test]
    fn the_long_two_bit_runs_cover_twelve_to_twenty_seven_and_twenty_nine_to_284() {
        // 00 00 10 0100 01 (16 x 1) | 00 00 11 11110000 11 (269 x 3) | 00 1 111 10 (10 x 2) | 01 | 10 | 11 | 00 01
        // | 01 | 00 00 00 (end) | 00 pad: 300 pixels
        let top = [0x10, 0x09, 0x10, 0xFC, 0x33, 0xE6, 0xC5, 0x00, 0xF0];
        let segs = [
            page(0, 2, &[(1, 0, 0)]),
            region(1, false, (300, 2), 1, 0, (0, 0, 0), &[(1, 0, 0)]),
            object(&top, &[]),
            seg(0x80, &[]),
        ];
        let mut d = Decoder::default();
        let s = d.packet(0.0, &pes(&segs)).unwrap();
        let b = &s.bitmaps[0];
        let (white, grey, black, clear) = ([255, 255, 255, 255], [128, 128, 128, 255], [0, 0, 0, 255], [0, 0, 0, 0]);
        for y in 0..2 {
            for (x, want) in [
                (0, white), (15, white), (16, grey), (284, grey), (285, black), (294, black),
                (295, white), (296, black), (297, grey), (298, clear), (299, white),
            ] {
                near(at(b, x, y), want);
            }
        }
    }

    #[test]
    fn a_two_bit_string_in_a_four_bit_region_goes_through_the_two_to_four_map_table() {
        // 01 | 10 | 11 | 00 00 00 (end) | 0000 stuffing = 6C 00, the segment's 11 octets plus a stuffing octet
        let top = [0x10, 0x6C, 0x00, 0xF0];
        let segs = [
            page(0, 2, &[(1, 0, 0)]),
            region(1, false, (3, 2), 2, 0, (0, 0, 0), &[(1, 0, 0)]),
            object(&top, &[]),
            seg(0x80, &[]),
        ];
        let mut d = Decoder::default();
        let s = d.packet(0.0, &pes(&segs)).unwrap();
        let b = &s.bitmaps[0];
        // 01 -> 0111 (white), 10 -> 1000 (50 % red is black: 1000 has no colour bits), 11 -> 1111 (grey)
        for y in 0..2 {
            near(at(b, 0, y), [255, 255, 255, 255]);
            near(at(b, 1, y), [0, 0, 0, 255]);
            near(at(b, 2, y), [128, 128, 128, 255]);
        }
    }

    #[test]
    fn a_reduced_range_clut_entry_is_four_octets_and_the_entry_after_it_still_reads() {
        let mut d = Decoder::default();
        d.clut_definition(&[
            0x05, 0x00, //
            0x01, 0x40, 0x00, 0x00, // entry 1, reduced range, Y = 0: clear
            0x02, 0x41, 235, 128, 128, 0, // entry 2, full range: white
        ]);
        let c = &d.cluts[&5];
        assert_eq!(c.c4[1], [0, 0, 0, 0]);
        assert_eq!(c.c4[2], [255, 255, 255, 255]);
        // not flagged for 2 or 8 bits: those keep their defaults
        assert_eq!(c.c2[2], Clut::default().c2[2]);
        assert_eq!(c.c8[2], Clut::default().c8[2]);
    }

    #[test]
    fn a_clut_entry_flagged_for_one_depth_changes_only_that_depth() {
        let mut d = Decoder::default();
        d.clut_definition(&[0x00, 0x00, 0x02, 0x81, 235, 128, 128, 0, 0x02, 0x21, 16, 128, 128, 0]);
        let c = &d.cluts[&0];
        // flags 0x81: the 2-bit CLUT's entry 2 is white (default black); flags 0x21: the 8-bit CLUT's entry 2 is black
        assert_eq!(c.c2[2], [255, 255, 255, 255]);
        assert_eq!(c.c4[2], Clut::default().c4[2]);
        assert_eq!(c.c8[2], [0, 0, 0, 255]);
    }

    #[test]
    fn a_display_definition_gives_the_size_and_moves_the_regions_into_its_window() {
        let dds = seg(0x14, &[0x08, 0x07, 0x7F, 0x04, 0x37, 0x00, 0x64, 0x07, 0x73, 0x00, 0x32, 0x04, 0x31]);
        let mut segs = vec![dds];
        segs.extend(four_bit_set(16, 32));
        let mut d = Decoder::default();
        let s = d.packet(0.0, &pes(&segs)).unwrap();
        // 1919 + 1 by 1079 + 1; the window starts at x 100, y 50, so the region at (16, 32) lands at (116, 82)
        assert_eq!(d.size(), (1920, 1080));
        assert_eq!((s.bitmaps[0].x, s.bitmaps[0].y), (116, 82));
    }

    #[test]
    fn a_display_definition_without_a_window_leaves_regions_where_the_page_puts_them() {
        let dds = seg(0x14, &[0x00, 0x04, 0xFF, 0x02, 0xCF]);
        let mut segs = vec![dds];
        segs.extend(four_bit_set(16, 32));
        let mut d = Decoder::default();
        let s = d.packet(0.0, &pes(&segs)).unwrap();
        assert_eq!(d.size(), (1280, 720));
        assert_eq!((s.bitmaps[0].x, s.bitmaps[0].y), (16, 32));
    }

    #[test]
    fn a_page_update_can_move_a_region_without_sending_it_again() {
        let mut d = Decoder::default();
        d.packet(1000.0, &pes(&four_bit_set(16, 32))).unwrap();
        // a normal page (state 0) naming region 1 again: the region's pixels and CLUT are kept
        let s = d.packet(2000.0, &pes(&[page(5, 0, &[(1, 40, 60)]), seg(0x80, &[])])).unwrap();
        let b = &s.bitmaps[0];
        assert_eq!((b.x, b.y, b.w, b.h), (40, 60, 8, 4));
        near(at(b, 2, 0), [254, 0, 0, 255]);
        near(at(b, 5, 2), [255, 0, 255, 255]);
    }

    #[test]
    fn a_mode_change_forgets_the_regions_of_the_epoch_before() {
        let mut d = Decoder::default();
        d.packet(1000.0, &pes(&four_bit_set(16, 32))).unwrap();
        let s = d.packet(2000.0, &pes(&[page(5, 2, &[(1, 16, 32)]), seg(0x80, &[])])).unwrap();
        assert!(s.bitmaps.is_empty());
    }

    #[test]
    fn a_packet_with_no_page_composition_changes_nothing_shown() {
        let mut d = Decoder::default();
        assert!(d.packet(0.0, &pes(&[seg(0x12, &[0x01, 0x00]), seg(0x80, &[])])).is_none());
    }

    #[test]
    fn a_later_page_with_no_regions_ends_the_picture_before_it() {
        let first = pes(&four_bit_set(16, 32));
        let empty = pes(&[page(5, 0, &[]), seg(0x80, &[])]);
        // the decoder answers an empty page with a Shown that has no pictures, starting at its time
        let mut d = Decoder::default();
        d.packet(40_000.0, &first).unwrap();
        let s = d.packet(43_000.0, &empty).unwrap();
        assert_eq!(s.start_ms, 43_000.0);
        assert!(s.bitmaps.is_empty());
        // and decoding the track cuts the first picture's time-out (45 s) short at that page
        let packets = |both: bool| {
            let mut p = vec![Packet { ms: 40_000.0, dur_ms: None, data: first.clone() }];
            if both {
                p.push(Packet { ms: 43_000.0, dur_ms: None, data: empty.clone() });
            }
            Packets { codec: Codec::Dvb, packets: p, private: Vec::new(), video_size: None }
        };
        let alone = decode(&packets(false));
        assert_eq!((alone.shown.len(), alone.shown[0].end_ms), (1, 45_000.0));
        let ended = decode(&packets(true));
        assert_eq!(ended.shown.len(), 1);
        assert_eq!((ended.shown[0].start_ms, ended.shown[0].end_ms), (40_000.0, 43_000.0));
    }
}
