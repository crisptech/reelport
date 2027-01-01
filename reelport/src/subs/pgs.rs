//! Blu-ray PGS (Presentation Graphic Stream) decoding: display sets of segments (presentation composition,
//! window definition, palette definition, object definition, end) into timed bitmaps.

use super::picture::{Bitmap, Shown};
use std::collections::HashMap;

/// A segment of the stream and the time (ms) of the display set it belongs to.
pub struct Segment<'a> {
    pub ms: f64,
    pub kind: u8,
    pub data: &'a [u8],
}

/// The segments of a .sup file: each with its own "PG" header (magic, PTS and DTS in 90 kHz, type, length).
pub fn sup_segments(file: &[u8]) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 13 <= file.len() {
        if &file[i..i + 2] != b"PG" {
            // damaged: look for the next header
            i += 1;
            continue;
        }
        let pts = u32::from_be_bytes([file[i + 2], file[i + 3], file[i + 4], file[i + 5]]);
        let kind = file[i + 10];
        let len = u16::from_be_bytes([file[i + 11], file[i + 12]]) as usize;
        let end = (i + 13 + len).min(file.len());
        out.push(Segment { ms: pts as f64 / 90.0, kind, data: &file[i + 13..end] });
        i = end;
    }
    out
}

/// The segments in a container packet (type, 16-bit length, data; no "PG" headers), all at the packet's time.
pub fn packet_segments(ms: f64, data: &[u8]) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let kind = data[i];
        let len = u16::from_be_bytes([data[i + 1], data[i + 2]]) as usize;
        let end = (i + 3 + len).min(data.len());
        out.push(Segment { ms, kind, data: &data[i + 3..end] });
        i = end;
    }
    out
}

fn be16(d: &[u8], i: usize) -> u16 {
    d.get(i..i + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]))
}

/// A palette entry (Y, Cr, Cb, alpha) as straight RGBA: limited range, BT.709 (Blu-ray's HD colours) or BT.601
/// for SD sizes.
fn rgba(y: u8, cr: u8, cb: u8, a: u8, hd: bool) -> [u8; 4] {
    let (kr, kb) = if hd { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let y = (y as f64 - 16.0) * 255.0 / 219.0;
    let cb = (cb as f64 - 128.0) * 255.0 / 224.0;
    let cr = (cr as f64 - 128.0) * 255.0 / 224.0;
    let r = y + 2.0 * (1.0 - kr) * cr;
    let b = y + 2.0 * (1.0 - kb) * cb;
    let g = (y - kr * r - kb * b) / kg;
    let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [q(r), q(g), q(b), a]
}

/// Run-length coded indices (PGS's code) into `w` x `h` palette indices; rows short of data stay 0.
pub fn rle(data: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut put = |x: &mut usize, y: usize, n: usize, c: u8| {
        if y < h {
            let n = n.min(w.saturating_sub(*x));
            out[y * w + *x..y * w + *x + n].fill(c);
            *x += n;
        }
    };
    while i < data.len() && y < h {
        let b = data[i];
        i += 1;
        if b != 0 {
            put(&mut x, y, 1, b);
            continue;
        }
        let Some(&f) = data.get(i) else { break };
        i += 1;
        if f == 0 {
            // end of line
            x = 0;
            y += 1;
            continue;
        }
        let long = f & 0x40 != 0;
        let mut n = (f & 0x3F) as usize;
        if long {
            n = n << 8 | *data.get(i).unwrap_or(&0) as usize;
            i += 1;
        }
        let c = if f & 0x80 != 0 {
            i += 1;
            *data.get(i - 1).unwrap_or(&0)
        } else {
            0
        };
        put(&mut x, y, n, c);
    }
    out
}

#[derive(Default)]
struct Object {
    w: usize,
    h: usize,
    /// The coded data, gathered over the object's segments.
    data: Vec<u8>,
    /// The size its first segment gave for the data (with the 4 octets of width and height).
    expect: usize,
}

/// Decodes a PGS stream's segments into the pictures shown and when, and the size their places refer to.
pub fn decode(segs: &[Segment]) -> (Vec<Shown>, Option<(u32, u32)>) {
    let mut shown: Vec<Shown> = Vec::new();
    let mut size = None;
    let mut palettes: HashMap<u8, [[u8; 4]; 256]> = HashMap::new();
    let mut objects: HashMap<u16, Object> = HashMap::new();
    // the composition waiting for its display set's end: time, palette id, objects (id, x, y, crop)
    type Placed = (u16, i32, i32, Option<(usize, usize, usize, usize)>);
    let mut pcs: Option<(f64, u8, Vec<Placed>)> = None;
    for s in segs {
        let d = s.data;
        match s.kind {
            0x16 if d.len() >= 11 => {
                let (w, h) = (be16(d, 0) as u32, be16(d, 2) as u32);
                if w > 0 && h > 0 {
                    size = Some((w, h));
                }
                let state = d[7];
                if state & 0x80 != 0 {
                    // an epoch start: everything before is forgotten
                    objects.clear();
                    palettes.clear();
                }
                let n = d[10] as usize;
                let mut placed = Vec::new();
                let mut i = 11;
                for _ in 0..n {
                    if i + 8 > d.len() {
                        break;
                    }
                    let id = be16(d, i);
                    let cropped = d[i + 3] & 0x40 != 0;
                    let (x, y) = (be16(d, i + 4) as i32, be16(d, i + 6) as i32);
                    i += 8;
                    let crop = if cropped && i + 8 <= d.len() {
                        let c = (be16(d, i) as usize, be16(d, i + 2) as usize, be16(d, i + 4) as usize, be16(d, i + 6) as usize);
                        i += 8;
                        Some(c)
                    } else {
                        None
                    };
                    placed.push((id, x, y, crop));
                }
                pcs = Some((s.ms, d[9], placed));
            }
            0x14 if d.len() >= 2 => {
                let hd = size.is_none_or(|(_, h)| h > 576);
                let p = palettes.entry(d[0]).or_insert([[0; 4]; 256]);
                for e in d[2..].as_chunks::<5>().0 {
                    p[e[0] as usize] = rgba(e[1], e[2], e[3], e[4], hd);
                }
            }
            0x15 if d.len() >= 4 => {
                let id = be16(d, 0);
                let seq = d[3];
                if seq & 0x80 != 0 && d.len() >= 11 {
                    let len = (d[4] as usize) << 16 | (d[5] as usize) << 8 | d[6] as usize;
                    let o = Object { w: be16(d, 7) as usize, h: be16(d, 9) as usize, data: d[11..].to_vec(), expect: len.saturating_sub(4) };
                    objects.insert(id, o);
                } else if let Some(o) = objects.get_mut(&id) {
                    o.data.extend_from_slice(&d[4..]);
                }
            }
            0x80 => {
                let Some((ms, pal, placed)) = pcs.take() else { continue };
                // the pictures before stop here
                if let Some(last) = shown.last_mut() {
                    if last.end_ms > ms {
                        last.end_ms = ms;
                    }
                }
                let palette = palettes.get(&pal);
                let mut bitmaps = Vec::new();
                for (id, x, y, crop) in placed {
                    let (Some(o), Some(p)) = (objects.get(&id), palette) else { continue };
                    if o.w == 0 || o.h == 0 || o.w * o.h > 1 << 26 {
                        continue;
                    }
                    let _ = o.expect;
                    let idx = rle(&o.data, o.w, o.h);
                    let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, o.w, o.h));
                    let (cx, cy) = (cx.min(o.w), cy.min(o.h));
                    let (cw, ch) = (cw.min(o.w - cx), ch.min(o.h - cy));
                    let mut px = Vec::with_capacity(cw * ch * 4);
                    for r in cy..cy + ch {
                        for &c in &idx[r * o.w + cx..r * o.w + cx + cw] {
                            px.extend_from_slice(&p[c as usize]);
                        }
                    }
                    bitmaps.push(Bitmap { x, y, w: cw as u32, h: ch as u32, rgba: px });
                }
                if !bitmaps.is_empty() {
                    shown.push(Shown { start_ms: ms, end_ms: f64::INFINITY, bitmaps });
                }
            }
            _ => {}
        }
    }
    (shown, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A presentation composition segment: size, state, and objects (id, x, y, crop x, y, w, h).
    fn pcs(w: u16, h: u16, state: u8, objs: &[(u16, u16, u16, Option<[u16; 4]>)]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&[0x10, 0x00, 0x01, state, 0x00, 0x00, objs.len() as u8]);
        for &(id, x, y, crop) in objs {
            v.extend_from_slice(&id.to_be_bytes());
            v.extend_from_slice(&[0x00, if crop.is_some() { 0x40 } else { 0x00 }]);
            v.extend_from_slice(&x.to_be_bytes());
            v.extend_from_slice(&y.to_be_bytes());
            if let Some(c) = crop {
                for n in c {
                    v.extend_from_slice(&n.to_be_bytes());
                }
            }
        }
        v
    }

    /// A palette segment: entries are (id, Y, Cr, Cb, alpha).
    fn pds(id: u8, entries: &[(u8, u8, u8, u8, u8)]) -> Vec<u8> {
        let mut v = vec![id, 0x00];
        for &(i, y, cr, cb, a) in entries {
            v.extend_from_slice(&[i, y, cr, cb, a]);
        }
        v
    }

    /// An object segment holding the whole picture in one fragment.
    fn ods(id: u16, w: u16, h: u16, rle: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&id.to_be_bytes());
        v.extend_from_slice(&[0x00, 0xC0]);
        let len = rle.len() as u32 + 4;
        v.extend_from_slice(&len.to_be_bytes()[1..]);
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(rle);
        v
    }

    /// The picture used by the decode tests: 4 x 2 indices [1 1 2 2 / 0 0 2 1].
    const PICTURE: [u8; 13] = [0x00, 0x82, 0x01, 0x02, 0x02, 0x00, 0x00, 0x00, 0x02, 0x02, 0x01, 0x00, 0x00];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const CLEAR: [u8; 4] = [0, 0, 0, 0];

    /// Entry 1 is white, entry 2 is Y 81, Cr 240, Cb 90 at half opacity, entry 0 is clear.
    fn palette() -> Vec<u8> {
        pds(0, &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255), (2, 81, 240, 90, 128)])
    }

    /// One display set at `ms`: composition, palette, object, end.
    fn show_set(ms: f64, pcs: &[u8], pds: &[u8], ods: &[u8]) -> Vec<(f64, u8, Vec<u8>)> {
        vec![(ms, 0x16, pcs.to_vec()), (ms, 0x14, pds.to_vec()), (ms, 0x15, ods.to_vec()), (ms, 0x80, Vec::new())]
    }

    fn run(sets: &[(f64, u8, Vec<u8>)]) -> (Vec<Shown>, Option<(u32, u32)>) {
        let segs: Vec<Segment> = sets.iter().map(|(ms, kind, data)| Segment { ms: *ms, kind: *kind, data }).collect();
        decode(&segs)
    }

    #[test]
    fn a_pgs_line_uses_every_run_form() {
        // line 0: 5, 3 x 0 (00 03), 4 x 7 (00 84 07), 9, 10, end of line
        // line 1: 4 x 0 (00 40 04), 3 x 12 (00 C0 03 0C), 13, 14, 1 x 0 (00 01), end of line
        let data = [
            0x05, 0x00, 0x03, 0x00, 0x84, 0x07, 0x09, 0x0A, 0x00, 0x00, //
            0x00, 0x40, 0x04, 0x00, 0xC0, 0x03, 0x0C, 0x0D, 0x0E, 0x00, 0x01, 0x00, 0x00,
        ];
        let px = rle(&data, 10, 2);
        assert_eq!(&px[..10], &[5, 0, 0, 0, 7, 7, 7, 7, 9, 10]);
        assert_eq!(&px[10..], &[0, 0, 0, 0, 12, 12, 12, 13, 14, 0]);
    }

    #[test]
    fn a_pgs_run_of_fourteen_bits_uses_both_length_bytes() {
        // line 0: 300 x 11 (00 C1 2C 0B); line 1: 3, 298 x 0 (00 41 2A), 4
        let data = [0x00, 0xC1, 0x2C, 0x0B, 0x00, 0x00, 0x03, 0x00, 0x41, 0x2A, 0x04, 0x00, 0x00];
        let px = rle(&data, 300, 2);
        assert!(px[..300].iter().all(|&c| c == 11));
        assert_eq!((px[300], px[301], px[598], px[599]), (3, 0, 0, 4));
        assert!(px[301..599].iter().all(|&c| c == 0));
    }

    #[test]
    fn a_pgs_run_past_the_line_stops_at_its_end_and_a_short_line_ends_early() {
        // 15 x 3 in a 10 wide line, then 7 and an early end of line, then 4
        let data = [0x00, 0x8F, 0x03, 0x00, 0x00, 0x07, 0x00, 0x00, 0x04, 0x00, 0x00];
        let px = rle(&data, 10, 3);
        assert_eq!(&px[..10], &[3; 10]);
        assert_eq!(&px[10..20], &[7, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&px[20..], &[4, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_pgs_picture_short_of_data_stays_clear() {
        let px = rle(&[0x02, 0x02, 0x00, 0x00], 3, 3);
        assert_eq!(px, [2, 2, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn limited_range_white_and_black_in_both_matrices() {
        for hd in [false, true] {
            assert_eq!(rgba(235, 128, 128, 255, hd), WHITE);
            assert_eq!(rgba(16, 128, 128, 255, hd), [0, 0, 0, 255]);
            // Y 126 is (126 - 16) * 255 / 219 = 128.08 on every channel
            assert_eq!(rgba(126, 128, 128, 255, hd), [128, 128, 128, 255]);
        }
    }

    #[test]
    fn a_pgs_alpha_goes_through_untouched() {
        for hd in [false, true] {
            assert_eq!(rgba(235, 128, 128, 0, hd)[3], 0);
            assert_eq!(rgba(235, 128, 128, 77, hd)[3], 77);
            assert_eq!(rgba(16, 128, 128, 200, hd), [0, 0, 0, 200]);
        }
    }

    #[test]
    fn the_two_matrices_give_different_reds_from_the_same_bytes() {
        // Y 81, Cr 240, Cb 90: y = 75.68, cr = 127.5, cb = -43.26.
        // BT.601: R = y + 1.402 cr = 254.4, B = y + 1.772 cb = -1.0, G = (y - .299 R - .114 B) / .587 = -0.5
        assert_eq!(rgba(81, 240, 90, 255, false), [254, 0, 0, 255]);
        // BT.709: R = y + 1.5748 cr = 276.5 (clamps), B = y + 1.8556 cb = -4.6, G = (y - .2126 R - .0722 B) / .7152 = 24.1
        assert_eq!(rgba(81, 240, 90, 255, true), [255, 24, 0, 255]);
    }

    #[test]
    fn a_pgs_display_set_shows_a_picture_until_the_clearing_set() {
        let rle = PICTURE;
        let pcs1 = pcs(1920, 1080, 0x80, &[(1, 100, 800, None)]);
        let wds = vec![1, 0, 0, 100, 3, 32, 0, 4, 0, 2];
        let mut sets = vec![(1000.0, 0x16, pcs1.clone()), (1000.0, 0x17, wds)];
        sets.extend(show_set(1000.0, &pcs1, &palette(), &ods(1, 4, 2, &rle)).into_iter().skip(1));
        // the clearing set: a normal composition with no objects
        sets.push((3500.0, 0x16, pcs(1920, 1080, 0x00, &[])));
        sets.push((3500.0, 0x17, vec![1, 0, 0, 100, 3, 32, 0, 4, 0, 2]));
        sets.push((3500.0, 0x80, Vec::new()));
        let (shown, size) = run(&sets);
        assert_eq!(size, Some((1920, 1080)));
        assert_eq!(shown.len(), 1);
        let s = &shown[0];
        assert_eq!((s.start_ms, s.end_ms), (1000.0, 3500.0));
        assert_eq!(s.bitmaps.len(), 1);
        let b = &s.bitmaps[0];
        assert_eq!((b.x, b.y, b.w, b.h), (100, 800, 4, 2));
        // 1080 high is BT.709: entry 2 is [255, 24, 0] at alpha 128
        let red = [255, 24, 0, 128];
        let want: Vec<u8> = [WHITE, WHITE, red, red, CLEAR, CLEAR, red, WHITE].concat();
        assert_eq!(b.rgba, want);
    }

    #[test]
    fn a_pgs_picture_of_a_standard_definition_stream_uses_the_601_matrix() {
        for (h, red) in [(480u16, [254, 0, 0, 128]), (576, [254, 0, 0, 128]), (577, [255, 24, 0, 128]), (720, [255, 24, 0, 128])] {
            let pcs1 = pcs(720, h, 0x80, &[(1, 0, 0, None)]);
            let sets = show_set(0.0, &pcs1, &palette(), &ods(1, 4, 2, &PICTURE));
            let (shown, size) = run(&sets);
            assert_eq!(size, Some((720, h as u32)));
            assert_eq!(&shown[0].bitmaps[0].rgba[8..12], &red, "height {h}");
        }
    }

    #[test]
    fn a_cropped_pgs_object_shows_only_its_crop() {
        // crop x 1, y 1, 2 wide, 1 high: the second line's pixels 1 and 2 are [0, 2]
        let pcs1 = pcs(1920, 1080, 0x80, &[(1, 50, 60, Some([1, 1, 2, 1]))]);
        let (shown, _) = run(&show_set(10.0, &pcs1, &palette(), &ods(1, 4, 2, &PICTURE)));
        let b = &shown[0].bitmaps[0];
        assert_eq!((b.x, b.y, b.w, b.h), (50, 60, 2, 1));
        assert_eq!(b.rgba, [CLEAR, [255, 24, 0, 128]].concat());
    }

    #[test]
    fn a_new_pgs_composition_ends_the_picture_before_it() {
        let pcs1 = pcs(1920, 1080, 0x80, &[(1, 0, 0, None)]);
        let mut sets = show_set(1000.0, &pcs1, &palette(), &ods(1, 4, 2, &PICTURE));
        let pcs2 = pcs(1920, 1080, 0x00, &[(1, 30, 40, None)]);
        sets.push((2200.0, 0x16, pcs2));
        sets.push((2200.0, 0x80, Vec::new()));
        let (shown, _) = run(&sets);
        assert_eq!(shown.len(), 2);
        assert_eq!((shown[0].start_ms, shown[0].end_ms), (1000.0, 2200.0));
        assert_eq!((shown[1].start_ms, shown[1].end_ms), (2200.0, f64::INFINITY));
        assert_eq!((shown[1].bitmaps[0].x, shown[1].bitmaps[0].y), (30, 40));
    }
}
