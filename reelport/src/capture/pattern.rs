//! The test camera's picture (examples/testcam.rs draws it; the tests and Latheport's scorecard read it back): a
//! grey picture of 16 x 9 cells. The top five rows are 80 bits, one a cell (white 1, black 0, a grey margin round
//! each): the frame number (32 bits), the performance-counter time the frame was sent in microseconds (its low 32
//! bits) and a CRC-16 over both, so a read is exact or refused. The bottom rows show the frame number in large
//! digits for a person looking at it. Read at the cells' centres, so any scale and the usual sampling keep it.

pub const COLS: usize = 16;
pub const ROWS: usize = 9;
/// Bit cells: the top five rows.
pub const BITS: usize = 80;
/// Luma of the background, a 1 and a 0 (limited range).
pub const GREY: u8 = 128;
pub const ONE: u8 = 235;
pub const ZERO: u8 = 16;

/// CRC-16/CCITT-FALSE (polynomial 0x1021, start 0xFFFF).
pub fn crc16(data: &[u8]) -> u16 {
    let mut c = 0xFFFFu16;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

/// The 80 bits for frame `n` sent at `us` microseconds (low 32 bits), most significant bit of each octet first.
pub fn bits(n: u32, us: u32) -> [bool; BITS] {
    let mut bytes = [0u8; 10];
    bytes[..4].copy_from_slice(&n.to_le_bytes());
    bytes[4..8].copy_from_slice(&us.to_le_bytes());
    let crc = crc16(&bytes[..8]);
    bytes[8..].copy_from_slice(&crc.to_le_bytes());
    let mut out = [false; BITS];
    for (i, o) in out.iter_mut().enumerate() {
        *o = bytes[i / 8] & (0x80 >> (i % 8)) != 0;
    }
    out
}

/// The frame number and time read from 80 bits, or None when the CRC does not match.
pub fn from_bits(b: &[bool; BITS]) -> Option<(u32, u32)> {
    let mut bytes = [0u8; 10];
    for (i, &v) in b.iter().enumerate() {
        if v {
            bytes[i / 8] |= 0x80 >> (i % 8);
        }
    }
    let crc = u16::from_le_bytes([bytes[8], bytes[9]]);
    (crc16(&bytes[..8]) == crc).then(|| {
        (u32::from_le_bytes(bytes[..4].try_into().unwrap_or_default()), u32::from_le_bytes(bytes[4..8].try_into().unwrap_or_default()))
    })
}

/// 5 x 7 digits, a row an octet (bit 4 the left column).
const FONT: [[u8; 7]; 10] = [
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
];

/// Draws the picture's luma into `y` (`w` x `h`, rows `pitch` apart) with `put(row slice, x0, x1, value)`.
fn luma(w: usize, h: usize, n: u32, us: u32, mut fill: impl FnMut(usize, usize, usize, u8)) {
    for row in 0..h {
        fill(row, 0, w, GREY);
    }
    let b = bits(n, us);
    for (i, &v) in b.iter().enumerate() {
        let (c, r) = (i % COLS, i / COLS);
        let (x0, x1) = (c * w / COLS, (c + 1) * w / COLS);
        let (y0, y1) = (r * h / ROWS, (r + 1) * h / ROWS);
        let (mx, my) = ((x1 - x0) / 5, (y1 - y0) / 5);
        for row in y0 + my..y1 - my {
            fill(row, x0 + mx, x1 - mx, if v { ONE } else { ZERO });
        }
    }
    // the frame number in digits, rows 5.5 to 8.5
    let text = format!("{n:08}");
    let top = h * 11 / 18;
    let px = (h * 3 / ROWS / 8).max(1);
    let width = text.len() * 6 * px;
    let left = w.saturating_sub(width) / 2;
    for (k, ch) in text.bytes().enumerate() {
        let glyph = FONT[(ch - b'0') as usize];
        for (gy, bitsrow) in glyph.iter().enumerate() {
            for gx in 0..5 {
                if bitsrow & (0x10 >> gx) != 0 {
                    let x0 = left + (k * 6 + gx) * px;
                    for row in top + gy * px..top + (gy + 1) * px {
                        if row < h && x0 + px <= w {
                            fill(row, x0, x0 + px, ONE);
                        }
                    }
                }
            }
        }
    }
}

/// Draws frame `n` (sent at `us`) as NV12 into `out` (`w` x `h` luma rows `pitch` apart, then the chroma rows).
pub fn draw_nv12(out: &mut [u8], w: usize, h: usize, pitch: usize, n: u32, us: u32) {
    luma(w, h, n, us, |row, x0, x1, v| out[row * pitch + x0..row * pitch + x1].fill(v));
    let uv = pitch * h;
    for row in 0..h / 2 {
        out[uv + row * pitch..uv + row * pitch + w].fill(128);
    }
}

/// Draws frame `n` as YUY2 (Y0 U Y1 V for each pair of pixels) into `out`, rows `pitch` octets apart.
pub fn draw_yuy2(out: &mut [u8], w: usize, h: usize, pitch: usize, n: u32, us: u32) {
    luma(w, h, n, us, |row, x0, x1, v| {
        let r = &mut out[row * pitch..row * pitch + 2 * w];
        for x in x0..x1 {
            r[2 * x] = v;
            r[2 * x + 1] = 128;
        }
    });
}

/// Reads the bits back through `at(fx, fy)`: the luma (or any brightness 0 to 255) at the fraction (fx, fy) of the
/// picture. A cell's centre over 180 is a 1, under 75 a 0; anything between refuses the read.
pub fn read(at: impl Fn(f64, f64) -> u8) -> Option<(u32, u32)> {
    let mut b = [false; BITS];
    for (i, o) in b.iter_mut().enumerate() {
        let (c, r) = (i % COLS, i / COLS);
        let v = at((c as f64 + 0.5) / COLS as f64, (r as f64 + 0.5) / ROWS as f64);
        *o = match v {
            181..=255 => true,
            0..=74 => false,
            _ => return None,
        };
    }
    from_bits(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_nv12(buf: &[u8], w: usize, h: usize) -> Option<(u32, u32)> {
        read(|fx, fy| buf[(fy * h as f64) as usize * w + (fx * w as f64) as usize])
    }

    #[test]
    fn a_drawn_frame_reads_back_exactly_at_every_size() {
        for (w, h) in [(1280, 720), (1920, 1080), (640, 360), (176, 144)] {
            let mut buf = vec![0u8; w * h * 3 / 2];
            for (n, us) in [(0u32, 0u32), (1, 33_333), (123_456, u32::MAX), (u32::MAX, 7)] {
                draw_nv12(&mut buf, w, h, w, n, us);
                assert_eq!(read_nv12(&buf, w, h), Some((n, us)), "{w}x{h} frame {n}");
            }
        }
        // YUY2: the luma at even octets
        let (w, h) = (1280, 720);
        let mut buf = vec![0u8; w * h * 2];
        draw_yuy2(&mut buf, w, h, 2 * w, 4242, 99);
        assert_eq!(read(|fx, fy| buf[(fy * h as f64) as usize * 2 * w + 2 * (fx * w as f64) as usize]), Some((4242, 99)));
    }

    #[test]
    fn a_wrong_bit_or_a_grey_cell_is_refused() {
        let (w, h) = (640, 360);
        let mut buf = vec![0u8; w * h * 3 / 2];
        draw_nv12(&mut buf, w, h, w, 77, 1234);
        // the control: the same frame read right
        assert_eq!(read_nv12(&buf, w, h), Some((77, 1234)));
        // one bit cell's centre flipped
        let (cx, cy) = (w / COLS / 2 + 3 * w / COLS, h / ROWS / 2);
        let v = buf[cy * w + cx];
        buf[cy * w + cx] = if v > 128 { ZERO } else { ONE };
        assert_eq!(read_nv12(&buf, w, h), None);
        // a cell gone grey
        buf[cy * w + cx] = GREY;
        assert_eq!(read_nv12(&buf, w, h), None);
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }
}
