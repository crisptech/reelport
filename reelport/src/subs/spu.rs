//! DVD subpictures (SPU, as in VobSub files and DVD streams) and DivX XSUB, which share the DVD's 2-bit run-length
//! code: control sequences (when to show and hide, the 4 colours and their opacity, the box, where each field's
//! rows start) and two interlaced fields of 2-bit pixels.

use super::picture::{Bitmap, Shown};

/// Reads nibbles from a position in a buffer.
struct Nibbles<'a> {
    d: &'a [u8],
    /// Position in nibbles.
    at: usize,
}

impl Nibbles<'_> {
    fn next(&mut self) -> u32 {
        let b = self.d.get(self.at / 2).copied().unwrap_or(0);
        let n = if self.at.is_multiple_of(2) { b >> 4 } else { b & 0x0F };
        self.at += 1;
        n as u32
    }

    fn align(&mut self) {
        self.at += self.at % 2;
    }
}

/// Decodes rows of 2-bit pixels (the DVD run-length code) starting at octet `start` into every `step`-th row of
/// `out` (`w` wide) from row `first`.
fn field(d: &[u8], start: usize, out: &mut [u8], w: usize, first: usize, step: usize) {
    let h = out.len() / w.max(1);
    let mut r = Nibbles { d, at: start * 2 };
    let mut y = first;
    while y < h && r.at / 2 < d.len() {
        let mut x = 0;
        while x < w {
            let mut v = r.next();
            if v < 0x4 {
                v = v << 4 | r.next();
                if v < 0x10 {
                    v = v << 4 | r.next();
                    if v < 0x40 {
                        v = v << 4 | r.next();
                    }
                }
            }
            let (run, c) = ((v >> 2) as usize, (v & 3) as u8);
            // run 0: the rest of the row
            let n = if run == 0 { w - x } else { run.min(w - x) };
            out[y * w + x..y * w + x + n].fill(c);
            x += n;
        }
        r.align();
        y += step;
    }
}

/// 2-bit pixels (`w` x `h`) as straight RGBA through 4 colours.
fn paint(px: &[u8], colours: &[[u8; 4]; 4]) -> Vec<u8> {
    px.iter().flat_map(|&c| colours[c as usize & 3]).collect()
}

fn be16(d: &[u8], i: usize) -> usize {
    d.get(i..i + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]) as usize)
}

/// Decodes one SPU that starts showing `ms` ms after the file's start (its packet's time); `palette` is the
/// 16-colour CLUT (RGB) the SPU's colour indices pick from. None when it shows nothing.
pub fn decode(d: &[u8], ms: f64, palette: &[[u8; 3]; 16]) -> Option<Shown> {
    decode_lit(d, ms, palette, None)
}

/// A DVD button's highlight: inside the rectangle (inclusive corners, in the picture's pixels) each pixel code takes
/// this palette index and opacity (0-15) instead of the subpicture's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lit {
    pub rect: [u16; 4],
    pub colour: [u8; 4],
    pub alpha: [u8; 4],
}

/// `decode`, with a button's highlight laid on the pixels inside its rectangle.
pub fn decode_lit(d: &[u8], ms: f64, palette: &[[u8; 3]; 16], lit: Option<Lit>) -> Option<Shown> {
    if d.len() < 4 {
        return None;
    }
    let mut at = be16(d, 2);
    let (mut start, mut stop) = (None, None);
    let (mut colour, mut alpha) = ([0usize; 4], [0u8; 4]);
    let mut area = None;
    let mut fields = None;
    let mut seen = 0;
    while at + 4 <= d.len() && seen < 64 {
        seen += 1;
        // the delay is in 1024ths of a 90 kHz tick: 1024 / 90 ms
        let t = ms + be16(d, at) as f64 * 1024.0 / 90.0;
        let next = be16(d, at + 2);
        let mut i = at + 4;
        while i < d.len() {
            let cmd = d[i];
            i += 1;
            match cmd {
                0x00 | 0x01 => start = start.or(Some(t)),
                0x02 => stop = stop.or(Some(t)),
                0x03 if i + 2 <= d.len() => {
                    // nibbles from the top: pixel 3, 2, 1, 0
                    let v = be16(d, i);
                    colour = [v & 15, v >> 4 & 15, v >> 8 & 15, v >> 12 & 15];
                    i += 2;
                }
                0x04 if i + 2 <= d.len() => {
                    let v = be16(d, i);
                    alpha = [(v & 15) as u8 * 17, (v >> 4 & 15) as u8 * 17, (v >> 8 & 15) as u8 * 17, (v >> 12 & 15) as u8 * 17];
                    i += 2;
                }
                0x05 if i + 6 <= d.len() => {
                    let b = &d[i..i + 6];
                    let x1 = (b[0] as usize) << 4 | (b[1] as usize) >> 4;
                    let x2 = (b[1] as usize & 15) << 8 | b[2] as usize;
                    let y1 = (b[3] as usize) << 4 | (b[4] as usize) >> 4;
                    let y2 = (b[4] as usize & 15) << 8 | b[5] as usize;
                    area = Some((x1, y1, x2, y2));
                    i += 6;
                }
                0x06 if i + 4 <= d.len() => {
                    fields = Some((be16(d, i), be16(d, i + 2)));
                    i += 4;
                }
                // colour and contrast changes by line: skipped by their size
                0x07 if i + 2 <= d.len() => i += be16(d, i).max(2),
                _ => break, // 0xFF ends the sequence; anything else can't be read on
            }
        }
        if next <= at || next >= d.len() {
            break;
        }
        at = next;
    }
    let (x1, y1, x2, y2) = area?;
    let (top, bottom) = fields?;
    if x2 < x1 || y2 < y1 || (x2 - x1 + 1) * (y2 - y1 + 1) > 1 << 24 {
        return None;
    }
    let (w, h) = (x2 - x1 + 1, y2 - y1 + 1);
    let mut px = vec![0u8; w * h];
    field(d, top, &mut px, w, 0, 2);
    field(d, bottom, &mut px, w, 1, 2);
    let colours: [[u8; 4]; 4] = std::array::from_fn(|k| {
        let c = palette[colour[k]];
        [c[0], c[1], c[2], alpha[k]]
    });
    let mut rgba = paint(&px, &colours);
    if let Some(l) = lit {
        let lc: [[u8; 4]; 4] = std::array::from_fn(|k| {
            let c = palette[l.colour[k] as usize & 15];
            [c[0], c[1], c[2], (l.alpha[k] & 15) * 17]
        });
        let [rx1, ry1, rx2, ry2] = l.rect.map(|v| v as usize);
        for y in ry1.max(y1)..=ry2.min(y2) {
            for x in rx1.max(x1)..=rx2.min(x2) {
                let i = (y - y1) * w + (x - x1);
                rgba[i * 4..i * 4 + 4].copy_from_slice(&lc[px[i] as usize & 3]);
            }
        }
    }
    Some(Shown { start_ms: start.unwrap_or(ms), end_ms: stop.unwrap_or(f64::INFINITY), bitmaps: vec![Bitmap { x: x1 as i32, y: y1 as i32, w: w as u32, h: h as u32, rgba }] })
}

/// A time "HH:MM:SS.mmm" in ms.
fn hms(s: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(s).ok()?;
    let mut p = s.split([':', '.']);
    let (h, m, sec, ms): (f64, f64, f64, f64) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.parse().ok()?);
    Some(((h * 60.0 + m) * 60.0 + sec) * 1000.0 + ms)
}

/// Decodes a DivX XSUB chunk: its times are in its first 27 octets ("[HH:MM:SS.mmm-HH:MM:SS.mmm]"), then the
/// picture's size and corners (16-bit little-endian), the length of its top field's data, 4 RGB colours (and with
/// `alpha`, 4 opacities), then the two fields of DVD-coded pixels. Colour 0 is the clear background.
pub fn decode_xsub(d: &[u8], alpha: bool) -> Option<Shown> {
    if d.len() < 53 || d[0] != b'[' {
        return None;
    }
    let start = hms(&d[1..13])?;
    let end = hms(&d[14..26])?;
    let le = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]) as usize;
    let (w, h, x, y) = (le(27), le(29), le(31), le(33));
    let top_len = le(39);
    let mut colours = [[0u8; 4]; 4];
    for (k, c) in colours.iter_mut().enumerate() {
        *c = [d[41 + k * 3], d[42 + k * 3], d[43 + k * 3], if k == 0 { 0 } else { 255 }];
    }
    let mut data_at = 53;
    if alpha {
        if d.len() < 57 {
            return None;
        }
        for (k, c) in colours.iter_mut().enumerate() {
            c[3] = d[53 + k];
        }
        data_at = 57;
    }
    if w == 0 || h == 0 || w * h > 1 << 24 {
        return None;
    }
    let mut px = vec![0u8; w * h];
    field(d, data_at, &mut px, w, 0, 2);
    field(d, data_at + top_len, &mut px, w, 1, 2);
    Some(Shown { start_ms: start, end_ms: end, bitmaps: vec![Bitmap { x: x as i32, y: y as i32, w: w as u32, h: h as u32, rgba: paint(&px, &colours) }] })
}

/// A DVD's 16-colour palette (RGB).
pub type Palette = [[u8; 3]; 16];

/// A VobSub .idx text's frame size and 16-colour palette.
pub fn idx_header(text: &str) -> (Option<(u32, u32)>, Option<Palette>) {
    let mut size = None;
    let mut palette = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("size:") {
            let mut p = v.trim().split('x');
            if let (Some(Ok(w)), Some(Ok(h))) = (p.next().map(|s| s.trim().parse()), p.next().map(|s| s.trim().parse())) {
                size = Some((w, h));
            }
        } else if let Some(v) = line.strip_prefix("palette:") {
            let cols: Vec<[u8; 3]> = v.split(',').filter_map(|c| u32::from_str_radix(c.trim(), 16).ok())
                .map(|c| [(c >> 16) as u8, (c >> 8) as u8, c as u8]).collect();
            if cols.len() >= 16 {
                palette = Some(std::array::from_fn(|k| cols[k]));
            }
        }
    }
    (size, palette)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CLUT whose entry k is [10k, 10k + 1, 10k + 2].
    fn clut() -> [[u8; 3]; 16] {
        std::array::from_fn(|k| [k as u8 * 10, k as u8 * 10 + 1, k as u8 * 10 + 2])
    }

    /// The RGBA of pixel value 0..3 under SET_COLOR 0x7429 (pixel 3 -> 7, 2 -> 4, 1 -> 2, 0 -> 9) and SET_CONTR
    /// 0xF830 (opacity nibbles F, 8, 3, 0 times 17).
    fn colour(v: u8) -> [u8; 4] {
        match v {
            0 => [90, 91, 92, 0],
            1 => [20, 21, 22, 51],
            2 => [40, 41, 42, 136],
            _ => [70, 71, 72, 255],
        }
    }

    /// The pixel values of the 4 x 4 picture the fields below hold.
    const GRID: [[u8; 4]; 4] = [[3, 3, 1, 1], [2, 2, 2, 2], [2, 0, 0, 0], [1, 1, 1, 3]];

    /// A subpicture: the box x 300..=303, y 500..=503, top field (rows 0 and 2) at offset 4, bottom field (rows
    /// 1 and 3) at offset 8, a first control sequence at offset 11 (24 octets) that starts the picture with
    /// `start_cmd` after `start_delay`, and with a `stop_delay` a second sequence at offset 35 that stops it.
    fn spu(start_cmd: u8, start_delay: u16, stop_delay: Option<u16>) -> Vec<u8> {
        let mut d = vec![0x00, 0x00, 0x00, 0x0B];
        d.extend_from_slice(&[0xB9, 0x60, 0x00, 0x00]); // row 0: 2 x 3, 2 x 1; row 2: 1 x 2, rest 0
        d.extend_from_slice(&[0x00, 0x02, 0xD7]); // row 1: rest 2; row 3: 3 x 1, 1 x 3
        d.extend_from_slice(&start_delay.to_be_bytes());
        d.extend_from_slice(&(if stop_delay.is_some() { 35u16 } else { 11 }).to_be_bytes());
        d.push(start_cmd);
        d.extend_from_slice(&[0x03, 0x74, 0x29]);
        d.extend_from_slice(&[0x04, 0xF8, 0x30]);
        d.extend_from_slice(&[0x05, 0x12, 0xC1, 0x2F, 0x1F, 0x41, 0xF7]);
        d.extend_from_slice(&[0x06, 0x00, 0x04, 0x00, 0x08]);
        d.push(0xFF);
        if let Some(s) = stop_delay {
            d.extend_from_slice(&s.to_be_bytes());
            d.extend_from_slice(&35u16.to_be_bytes());
            d.extend_from_slice(&[0x02, 0xFF]);
        }
        let n = d.len() as u16;
        d[..2].copy_from_slice(&n.to_be_bytes());
        d
    }

    /// A row of pixel values as (value, length) runs.
    fn runs(row: &[u8]) -> Vec<(u8, usize)> {
        let mut out: Vec<(u8, usize)> = Vec::new();
        for &c in row {
            match out.last_mut() {
                Some(l) if l.0 == c => l.1 += 1,
                _ => out.push((c, 1)),
            }
        }
        out
    }

    #[test]
    fn a_dvd_row_uses_codes_of_one_to_four_nibbles_and_a_run_of_zero() {
        // row 0: E (3 x 2), 17 (5 x 3), 051 (20 x 1), 011A (70 x 2), 5 (1 x 1), 0003 (rest, colour 3), 1 pad nibble
        // row 1: 0001 (the whole row of 1)
        // row 2: F (3 x 3), 0002 (rest of 2), pad
        // row 3: 5 (1 x 1), 0002, pad
        let d = [0xE1, 0x70, 0x51, 0x01, 0x1A, 0x50, 0x00, 0x30, 0x00, 0x01, 0xF0, 0x00, 0x20, 0x50, 0x00, 0x20];
        let mut out = vec![0u8; 400];
        field(&d, 0, &mut out, 100, 0, 1);
        assert_eq!(runs(&out[..100]), [(2, 3), (3, 5), (1, 20), (2, 70), (1, 1), (3, 1)]);
        assert_eq!(runs(&out[100..200]), [(1, 100)]);
        assert_eq!(runs(&out[200..300]), [(3, 3), (2, 97)]);
        assert_eq!(runs(&out[300..]), [(1, 1), (2, 99)]);
    }

    #[test]
    fn a_dvd_code_changes_length_at_each_boundary_of_its_value() {
        // 5 (value 0x5: 1 x 1), 12 (0x12: 4 x 2), 3F (0x3F: 15 x 3), 041 (0x041: 16 x 1), 0FE (0x0FE: 63 x 2),
        // 0101 (0x101: 64 x 1), 03FF (0x3FF: 255 x 3): the least and greatest value of each length, 418 pixels
        let d = [0x51, 0x23, 0xF0, 0x41, 0x0F, 0xE0, 0x10, 0x10, 0x3F, 0xF0];
        let mut out = vec![0u8; 418];
        field(&d, 0, &mut out, 418, 0, 1);
        assert_eq!(runs(&out), [(1, 1), (2, 4), (3, 15), (1, 16), (2, 63), (1, 64), (3, 255)]);
    }

    #[test]
    fn a_dvd_field_fills_every_other_row_from_its_first_and_starts_where_it_is_told() {
        // 3 octets of junk, then row A: E (3 x 2), 5 (1 x 1); row B: 4 (1 x 0), 0003 (rest of 3), pad
        let d = [0xAA, 0xAA, 0xAA, 0xE5, 0x40, 0x00, 0x30];
        let a = [2, 2, 2, 1];
        let b = [0, 3, 3, 3];
        let mut top = vec![0u8; 16];
        field(&d, 3, &mut top, 4, 0, 2);
        assert_eq!(top, [a, [0; 4], b, [0; 4]].concat());
        let mut bottom = vec![0u8; 16];
        field(&d, 3, &mut bottom, 4, 1, 2);
        assert_eq!(bottom, [[0; 4], a, [0; 4], b].concat());
    }

    #[test]
    fn a_dvd_row_ends_on_a_whole_octet_before_the_next_starts() {
        // row 0: F (3 x 3), 0002 (rest of the row, colour 2): 5 nibbles, then a pad nibble
        // row 1 begins in the next octet: 5 (1 x 1), 0003 (rest, colour 3), pad
        let d = [0xF0, 0x00, 0x20, 0x50, 0x00, 0x30];
        let mut out = vec![0u8; 8];
        field(&d, 0, &mut out, 4, 0, 1);
        assert_eq!(out, [3, 3, 3, 2, 1, 3, 3, 3]);
    }

    #[test]
    fn a_dvd_subpicture_gets_its_times_box_and_pixels() {
        let s = decode(&spu(0x01, 0, Some(100)), 5000.0, &clut()).unwrap();
        // start at the packet's time, stop 100 delay units later: 100 * 1024 / 90 = 1137.78 ms
        assert_eq!(s.start_ms, 5000.0);
        assert!((s.end_ms - 6137.7778).abs() < 0.001, "{}", s.end_ms);
        assert_eq!(s.bitmaps.len(), 1);
        let b = &s.bitmaps[0];
        // the area is x 300 to 303 and y 500 to 503, both ends inside
        assert_eq!((b.x, b.y, b.w, b.h), (300, 500, 4, 4));
        let want: Vec<u8> = GRID.iter().flatten().flat_map(|&v| colour(v)).collect();
        assert_eq!(b.rgba, want);
    }

    #[test]
    fn a_button_highlight_recolours_exactly_the_pixels_inside_its_rectangle() {
        // x 301..=302, y 501..=502 lit: code 2 -> palette 5 opaque, code 0 -> palette 6 at 3/15, codes 1 and 3 clear
        let lit = Lit { rect: [301, 501, 302, 502], colour: [6, 0, 5, 0], alpha: [3, 0, 15, 0] };
        let s = decode_lit(&spu(0x01, 0, None), 0.0, &clut(), Some(lit)).unwrap();
        let b = &s.bitmaps[0];
        for (y, row) in GRID.iter().enumerate() {
            for (x, &v) in row.iter().enumerate() {
                let inside = (1..=2).contains(&x) && (1..=2).contains(&y);
                let want = if !inside {
                    colour(v)
                } else {
                    match v {
                        2 => [50, 51, 52, 255],
                        0 => [60, 61, 62, 51],
                        _ => [0, 1, 2, 0],
                    }
                };
                assert_eq!(b.rgba[(y * 4 + x) * 4..][..4], want, "pixel {x},{y}");
            }
        }
        // a rectangle beside the picture changes nothing
        let off = Lit { rect: [0, 0, 10, 10], ..lit };
        assert_eq!(decode_lit(&spu(0x01, 0, None), 0.0, &clut(), Some(off)), decode(&spu(0x01, 0, None), 0.0, &clut()));
    }

    #[test]
    fn a_dvd_subpicture_with_a_start_delay_and_no_stop_stays_until_told_otherwise() {
        // the forced start command (0x00) counts as a start; 16 units = 16 * 1024 / 90 = 182.04 ms
        let s = decode(&spu(0x00, 16, None), 2000.0, &clut()).unwrap();
        assert!((s.start_ms - 2182.0444).abs() < 0.001, "{}", s.start_ms);
        assert_eq!(s.end_ms, f64::INFINITY);
    }

    #[test]
    fn a_dvd_subpicture_missing_its_box_or_its_fields_shows_nothing() {
        assert!(decode(&[0, 4, 0, 4], 0.0, &clut()).is_none());
        assert!(decode(&[0, 0], 0.0, &clut()).is_none());
        // the same subpicture with the area command, then with the field offsets command, replaced by plain starts
        for (cmd, len) in [(0x05, 7), (0x06, 5)] {
            let mut d = spu(0x01, 0, None);
            let at = d.iter().position(|&b| b == cmd).unwrap();
            d[at..at + len].fill(0x01);
            assert!(decode(&d, 0.0, &clut()).is_none(), "without command {cmd:#x}");
        }
        assert!(decode(&spu(0x01, 0, None), 0.0, &clut()).is_some());
    }

    /// An XSUB chunk: times "[HH:MM:SS.mmm-HH:MM:SS.mmm]", a 4 x 4 picture at (100, 200), the top field's length
    /// 4, the colours (1,2,3), (10,20,30), (40,50,60), (70,80,90), the opacities when given, and the two fields.
    fn xsub(times: &str, alpha: Option<[u8; 4]>) -> Vec<u8> {
        let mut d = times.as_bytes().to_vec();
        assert_eq!(d.len(), 27);
        for n in [4u16, 4, 100, 200, 104, 204, 4] {
            d.extend_from_slice(&n.to_le_bytes());
        }
        d.extend_from_slice(&[1, 2, 3, 10, 20, 30, 40, 50, 60, 70, 80, 90]);
        if let Some(a) = alpha {
            d.extend_from_slice(&a);
        }
        d.extend_from_slice(&[0xB9, 0x60, 0x00, 0x00]);
        d.extend_from_slice(&[0x00, 0x02, 0xD7]);
        d
    }

    #[test]
    fn an_xsub_chunk_has_its_times_box_colours_and_a_clear_background() {
        let d = xsub("[01:02:03.004-01:02:04.500]", None);
        let s = decode_xsub(&d, false).unwrap();
        // ((1 * 60 + 2) * 60 + 3) * 1000 + 4 and the same with 4.500
        assert_eq!((s.start_ms, s.end_ms), (3_723_004.0, 3_724_500.0));
        let b = &s.bitmaps[0];
        assert_eq!((b.x, b.y, b.w, b.h), (100, 200, 4, 4));
        let rgb = [[1, 2, 3, 0], [10, 20, 30, 255], [40, 50, 60, 255], [70, 80, 90, 255]];
        let want: Vec<u8> = GRID.iter().flatten().flat_map(|&v| rgb[v as usize]).collect();
        assert_eq!(b.rgba, want);
    }

    #[test]
    fn an_xsub_chunk_with_alpha_reads_the_four_opacities_before_the_pixels() {
        let d = xsub("[00:00:01.500-00:00:03.250]", Some([0, 100, 200, 255]));
        let s = decode_xsub(&d, true).unwrap();
        assert_eq!((s.start_ms, s.end_ms), (1500.0, 3250.0));
        let rgb = [[1, 2, 3, 0], [10, 20, 30, 100], [40, 50, 60, 200], [70, 80, 90, 255]];
        let want: Vec<u8> = GRID.iter().flatten().flat_map(|&v| rgb[v as usize]).collect();
        assert_eq!(s.bitmaps[0].rgba, want);
    }

    #[test]
    fn an_xsub_chunk_that_is_too_short_or_does_not_open_with_a_bracket_is_refused() {
        let d = xsub("[00:00:01.500-00:00:03.250]", None);
        assert!(decode_xsub(&d[..52], false).is_none());
        let mut bad = d.clone();
        bad[0] = b'(';
        assert!(decode_xsub(&bad, false).is_none());
        // with alpha the four opacities must be there too: 53 octets are too few
        assert!(decode_xsub(&d[..56], true).is_none());
    }

    #[test]
    fn an_idx_text_gives_its_frame_size_and_sixteen_colours() {
        let text = "# VobSub index file, v7 (do not modify this line!)\r\nsize: 720x576\r\norg: 0, 0\r\n\
            palette: 000000, ffffff, ff8040, 123456, 0000ff, 00ff00, ff0000, 808080, 010203, 040506, 070809, \
            0a0b0c, 0d0e0f, 101112, 131415, fedcba\r\nlangidx: 0\r\n";
        let (size, palette) = idx_header(text);
        assert_eq!(size, Some((720, 576)));
        let p = palette.unwrap();
        assert_eq!(p[0], [0, 0, 0]);
        assert_eq!(p[1], [255, 255, 255]);
        assert_eq!(p[2], [255, 128, 64]);
        assert_eq!(p[3], [0x12, 0x34, 0x56]);
        assert_eq!(p[7], [128, 128, 128]);
        assert_eq!(p[15], [0xFE, 0xDC, 0xBA]);
    }

    #[test]
    fn an_idx_text_with_too_few_colours_or_no_size_gives_nothing_for_them() {
        let (size, palette) = idx_header("size: 720x480\npalette: 000000, ffffff, ff0000\n");
        assert_eq!(size, Some((720, 480)));
        assert!(palette.is_none());
        let (size, palette) = idx_header("org: 0, 0\n");
        assert!(size.is_none() && palette.is_none());
    }
}
