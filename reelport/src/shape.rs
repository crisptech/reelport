//! A picture's display shape: the sample aspect ratio (SAR, the shape of one stored pixel, width : height) and the
//! size the picture shows at. Where each file says it: H.264 and HEVC in their VUI (aspect_ratio_idc, Table E-1 of
//! both standards, 255 = Extended_SAR), MP4 in the sample entry's `pasp` box (ISO/IEC 14496-12 12.1.4), Matroska in
//! DisplayWidth / DisplayHeight (RFC 9559 5.1.4.1.28.12 to 14), FFmpeg's pictures in the Matroska it writes to the
//! pipe (DisplayUnit 3, the display aspect). Portable: no Windows types.
//!
//! The rule when the container and the stream disagree: the container wins, as FFmpeg plays it (checked as a black
//! box on files made with `-aspect` over a stream that says 4:3: ffprobe's and the decoded frames' SAR follow the
//! `pasp` box and the Matroska display size, a Matroska track without one counting as square, its default) and as
//! VLC 3.0.24 shows it (stage 12b-2's window measurements). A container's value is what a user changes when they fix
//! a file's shape (FFmpeg's `-aspect` with stream copy, mkvmerge's display size) without encoding again.

/// width : height of one stored pixel, in lowest terms, both above 0.
pub type Sar = (u32, u32);

pub const SQUARE: Sar = (1, 1);

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// n : d in lowest terms; None for a zero or a shape no real video has (wider or narrower than 16 : 1 a pixel),
/// which a player can only take for damage.
pub fn reduce(n: u64, d: u64) -> Option<Sar> {
    if n == 0 || d == 0 || n > 16 * d || d > 16 * n {
        return None;
    }
    let g = gcd(n, d);
    let (n, d) = (n / g, d / g);
    // keep both in u32: a ratio of huge numbers is rounded to 1/65536 steps of the smaller side
    if n > u32::MAX as u64 || d > u32::MAX as u64 {
        let s = n.max(d) as f64 / 65536.0;
        return reduce((n as f64 / s).round() as u64, (d as f64 / s).round() as u64);
    }
    Some((n as u32, d as u32))
}

/// H.264 and HEVC aspect_ratio_idc (Table E-1 / E.1; the two tables are the same); `ext` is sar_width and sar_height
/// for 255 (Extended_SAR). None: unspecified (0, reserved 17 to 254, or a zero in the extended pair).
pub fn sar_of_idc(idc: u8, ext: (u32, u32)) -> Option<Sar> {
    const TABLE: [(u32, u32); 17] =
        [(0, 0), (1, 1), (12, 11), (10, 11), (16, 11), (40, 33), (24, 11), (20, 11), (32, 11), (80, 33), (18, 11), (15, 11), (64, 33), (160, 99), (4, 3), (3, 2), (2, 1)];
    let (n, d) = match idc {
        255 => ext,
        i if (i as usize) < TABLE.len() => TABLE[i as usize],
        _ => return None,
    };
    reduce(n as u64, d as u64)
}

/// The SAR a Matroska track's display size gives a stored picture of `w` x `h` (after its PixelCrop): every
/// DisplayUnit (pixels, centimetres, inches, the display aspect, unknown) gives the shape the picture shows at.
pub fn sar_of_display(w: u32, h: u32, dw: u64, dh: u64) -> Option<Sar> {
    reduce(dw.checked_mul(h as u64)?, dh.checked_mul(w as u64)?)
}

/// The SAR to show with: the container's when it says one, else the stream's, else square.
pub fn pick(container: Option<Sar>, stream: Option<Sar>) -> Sar {
    container.or(stream).unwrap_or(SQUARE)
}

/// The size a `w` x `h` picture shows at with `sar`: the height kept and the width scaled (as FFmpeg and VLC give a
/// display size), rounded to a whole pixel.
pub fn display_size(w: u32, h: u32, sar: Sar) -> (u32, u32) {
    let dw = (w as u64 * sar.0 as u64 + sar.1 as u64 / 2) / sar.1.max(1) as u64;
    (dw.clamp(1, u32::MAX as u64) as u32, h)
}

/// The width a `w` x `h` picture shows at with `sar`, unrounded (for fitting it into a window exactly).
pub fn display_width(w: u32, sar: Sar) -> f64 {
    w as f64 * sar.0 as f64 / sar.1.max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_and_extended_sar() {
        assert_eq!(sar_of_idc(0, (0, 0)), None);
        assert_eq!(sar_of_idc(1, (0, 0)), Some((1, 1)));
        assert_eq!(sar_of_idc(2, (0, 0)), Some((12, 11)));
        assert_eq!(sar_of_idc(13, (0, 0)), Some((160, 99)));
        assert_eq!(sar_of_idc(14, (0, 0)), Some((4, 3)));
        assert_eq!(sar_of_idc(16, (0, 0)), Some((2, 1)));
        // reserved values are unspecified (E.3.1: as 0)
        assert_eq!(sar_of_idc(17, (5, 4)), None);
        assert_eq!(sar_of_idc(254, (5, 4)), None);
        assert_eq!(sar_of_idc(255, (5, 4)), Some((5, 4)));
        // reduced, and a zero side unspecified
        assert_eq!(sar_of_idc(255, (128, 90)), Some((64, 45)));
        assert_eq!(sar_of_idc(255, (0, 4)), None);
        assert_eq!(sar_of_idc(255, (4, 0)), None);
        // a pixel 100 times as wide as tall is damage, not a shape
        assert_eq!(sar_of_idc(255, (100, 1)), None);
    }

    #[test]
    fn matroska_display_sizes() {
        // FFmpeg's pipe and its muxer: DisplayUnit 3 with the display aspect
        assert_eq!(sar_of_display(720, 576, 16, 9), Some((64, 45)));
        assert_eq!(sar_of_display(720, 480, 16, 9), Some((32, 27)));
        assert_eq!(sar_of_display(640, 352, 16, 9), Some((44, 45)));
        // mkvmerge: pixels
        assert_eq!(sar_of_display(1440, 1080, 1920, 1080), Some((4, 3)));
        assert_eq!(sar_of_display(1920, 1080, 1920, 1080), Some((1, 1)));
        assert_eq!(sar_of_display(720, 576, 0, 576), None);
    }

    #[test]
    fn the_container_wins() {
        assert_eq!(pick(Some((1, 1)), Some((4, 3))), (1, 1));
        assert_eq!(pick(None, Some((4, 3))), (4, 3));
        assert_eq!(pick(Some((64, 45)), None), (64, 45));
        assert_eq!(pick(None, None), SQUARE);
    }

    #[test]
    fn display_sizes_keep_the_height() {
        assert_eq!(display_size(720, 576, (64, 45)), (1024, 576));
        assert_eq!(display_size(720, 480, (32, 27)), (853, 480));
        assert_eq!(display_size(1440, 1080, (4, 3)), (1920, 1080));
        assert_eq!(display_size(640, 352, (44, 45)), (626, 352));
        assert_eq!(display_size(1920, 1080, SQUARE), (1920, 1080));
        assert!((display_width(720, (32, 27)) - 853.333).abs() < 1e-3);
    }
}
