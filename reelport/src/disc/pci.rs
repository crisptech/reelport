//! The presentation control information (PCI) of a DVD's NAV packs, from the public description of its layout (the
//! README's "Discs" lists the pages): each VOBU's start and end time and its highlight information: when buttons may be
//! selected, how many there are in up to three groups (one per display shape), their colour schemes for selected and
//! activated, and per button its rectangle, its neighbours, whether it acts as soon as it is selected, and its command.

/// One button as a NAV pack describes it. The rectangle's corners are inclusive, in the picture's stored pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Button {
    pub x1: u16,
    pub y1: u16,
    pub x2: u16,
    pub y2: u16,
    /// The colour scheme (1-3; 0: none).
    pub scheme: u8,
    /// Acts as soon as it is selected.
    pub auto: bool,
    /// The buttons selected by up, down, left and right (1-36; 0 or out of range: stay).
    pub up: u8,
    pub down: u8,
    pub left: u8,
    pub right: u8,
    pub command: [u8; 8],
}

/// A colour scheme: for selected (0) and activated (1), the palette index and the opacity (0-15) of each of the
/// subpicture's four pixel codes (0 background, 1 pattern, 2 and 3 emphasis).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scheme {
    pub colour: [[u8; 4]; 2],
    pub alpha: [[u8; 4]; 2],
}

/// A NAV pack's highlight information.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hli {
    /// 1: new information for this VOBU; 2: the previous VOBU's; 3: the previous VOBU's with this one's commands.
    pub status: u8,
    pub start: u32,
    pub end: u32,
    /// Buttons can't be selected after this (90 kHz; 0xFFFFFFFF: never).
    pub select_end: u32,
    /// Groups (1-3) and their display types (bit 0 wide, bit 1 letterbox, bit 2 pan-scan; 0: 4:3).
    pub groups: u8,
    pub group_types: [u8; 3],
    pub offset: u8,
    pub count: u8,
    pub numeric: u8,
    pub force_select: u8,
    pub force_action: u8,
    pub schemes: [Scheme; 3],
    /// All 36 button entries (the groups split them evenly).
    pub buttons: Vec<Button>,
}

/// A NAV pack's PCI: its VOBU's start and end time (90 kHz) and, when it has some, its highlight information.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pci {
    pub start: u32,
    pub end: u32,
    pub hli: Option<Hli>,
}

fn be16(d: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([d[i], d[i + 1]])
}

fn be32(d: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]])
}

/// The PCI of a NAV pack (a sector: pack header, system header, then private stream 2 with sub-stream 0 at 0x26);
/// None when the sector is no NAV pack.
pub fn parse(s: &[u8]) -> Option<Pci> {
    if s.len() < 0x400 || s[..4] != [0, 0, 1, 0xBA] || s[0x26..0x2A] != [0, 0, 1, 0xBF] || s[0x2C] != 0 {
        return None;
    }
    let p = &s[0x2D..0x2D + 0x3D3];
    let mut pci = Pci { start: be32(p, 0x0C), end: be32(p, 0x10), hli: None };
    let status = (be16(p, 0x60) & 3) as u8;
    if status != 0 {
        let md = be16(p, 0x6E);
        let groups = ((md >> 12) & 3) as u8;
        let mut h = Hli {
            status,
            start: be32(p, 0x62),
            end: be32(p, 0x66),
            select_end: be32(p, 0x6A),
            groups: groups.clamp(1, 3),
            group_types: [((md >> 8) & 7) as u8, ((md >> 4) & 7) as u8, (md & 7) as u8],
            offset: p[0x70],
            count: p[0x71].min(36),
            numeric: p[0x72],
            force_select: p[0x74],
            force_action: p[0x75],
            ..Default::default()
        };
        for (k, sc) in h.schemes.iter_mut().enumerate() {
            let c = &p[0x76 + 8 * k..0x7E + 8 * k];
            for (m, at) in [(0, 0), (1, 4)] {
                // nibbles from the top: codes 3, 2, 1, 0
                sc.colour[m] = [c[at + 1] & 15, c[at + 1] >> 4, c[at] & 15, c[at] >> 4];
                sc.alpha[m] = [c[at + 3] & 15, c[at + 3] >> 4, c[at + 2] & 15, c[at + 2] >> 4];
            }
        }
        for b in 0..36 {
            let t = &p[0x8E + 18 * b..0x8E + 18 * (b + 1)];
            h.buttons.push(Button {
                scheme: t[0] >> 6,
                x1: ((t[0] as u16 & 0x3F) << 4) | (t[1] as u16 >> 4),
                x2: ((t[1] as u16 & 3) << 8) | t[2] as u16,
                auto: t[3] >> 6 == 1,
                y1: ((t[3] as u16 & 0x3F) << 4) | (t[4] as u16 >> 4),
                y2: ((t[4] as u16 & 3) << 8) | t[5] as u16,
                up: t[6] & 0x3F,
                down: t[7] & 0x3F,
                left: t[8] & 0x3F,
                right: t[9] & 0x3F,
                command: t[10..18].try_into().unwrap(),
            });
        }
        pci.hli = Some(h);
    }
    Some(pci)
}

impl Hli {
    /// The buttons of the group for the picture as shown: a wide picture shown wide takes the group marked wide (else
    /// one marked neither letterbox nor pan-scan), a 4:3 picture the group marked 4:3; else the first group.
    pub fn group(&self, wide: bool) -> &[Button] {
        let g = self.groups.clamp(1, 3) as usize;
        let per = 36 / g;
        let pick = (0..g)
            .find(|&k| if wide { self.group_types[k] & 1 == 1 && self.group_types[k] & 6 == 0 } else { self.group_types[k] == 0 })
            .or_else(|| (0..g).find(|&k| self.group_types[k] & 6 == 0))
            .unwrap_or(0);
        let n = (self.count as usize).min(per);
        let from = (pick * per).min(self.buttons.len());
        &self.buttons[from..(from + n).min(self.buttons.len())]
    }
}

/// A highlight to draw: the button's rectangle (inclusive) and, for each of the subpicture's pixel codes inside it,
/// its palette index and opacity (0-15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Highlight {
    pub rect: [u16; 4],
    pub colour: [u8; 4],
    pub alpha: [u8; 4],
}

impl Hli {
    /// The highlight for button `b` (1-based in `buttons`), selected or activated; None when its scheme is none.
    pub fn highlight(&self, buttons: &[Button], b: u8, activated: bool) -> Option<Highlight> {
        let btn = buttons.get((b as usize).checked_sub(1)?)?;
        let sc = self.schemes.get((btn.scheme as usize).checked_sub(1)?)?;
        let m = activated as usize;
        Some(Highlight { rect: [btn.x1, btn.y1, btn.x2, btn.y2], colour: sc.colour[m], alpha: sc.alpha[m] })
    }
}

#[cfg(test)]
pub(crate) mod build {
    //! NAV packs with highlight information, made in tests.
    use super::Button;

    /// A NAV pack: VOBU `start`..`end` (90 kHz), and when `buttons` is given new highlight information (status 1)
    /// from `start` on with one group of 4:3 buttons, scheme 1 selected = colour 2 opaque on pattern pixels, activated =
    /// colour 3; `force` the force-select button.
    pub fn nav_pack(start: u32, end: u32, buttons: Option<&[Button]>, force: u8) -> Vec<u8> {
        let mut s = vec![0u8; 2048];
        s[..14].copy_from_slice(&[0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xC3, 0xF8]);
        s[14..20].copy_from_slice(&[0, 0, 1, 0xBB, 0, 18]);
        s[0x26..0x2C].copy_from_slice(&[0, 0, 1, 0xBF, 0x03, 0xD4]);
        let p = 0x2D;
        s[p + 0x0C..p + 0x10].copy_from_slice(&start.to_be_bytes());
        s[p + 0x10..p + 0x14].copy_from_slice(&end.to_be_bytes());
        if let Some(bs) = buttons {
            s[p + 0x61] = 1;
            s[p + 0x62..p + 0x66].copy_from_slice(&start.to_be_bytes());
            s[p + 0x66..p + 0x6A].copy_from_slice(&u32::MAX.to_be_bytes());
            s[p + 0x6A..p + 0x6E].copy_from_slice(&u32::MAX.to_be_bytes());
            s[p + 0x6E] = 0x10;
            s[p + 0x71] = bs.len() as u8;
            s[p + 0x72] = bs.len() as u8;
            s[p + 0x74] = force;
            // scheme 1: selected pattern colour 2 contrast 15, activated pattern colour 3 contrast 15
            s[p + 0x76..p + 0x7E].copy_from_slice(&[0, 0x20, 0, 0xF0, 0, 0x30, 0, 0xF0]);
            for (k, b) in bs.iter().enumerate() {
                let e = p + 0x8E + 18 * k;
                s[e] = b.scheme << 6 | (b.x1 >> 4) as u8;
                s[e + 1] = ((b.x1 & 15) << 4) as u8 | (b.x2 >> 8) as u8;
                s[e + 2] = b.x2 as u8;
                s[e + 3] = (b.auto as u8) << 6 | (b.y1 >> 4) as u8;
                s[e + 4] = ((b.y1 & 15) << 4) as u8 | (b.y2 >> 8) as u8;
                s[e + 5] = b.y2 as u8;
                s[e + 6..e + 10].copy_from_slice(&[b.up, b.down, b.left, b.right]);
                s[e + 10..e + 18].copy_from_slice(&b.command);
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::build::nav_pack;
    use super::*;

    #[test]
    fn a_nav_pack_reads_back_its_buttons_and_colours() {
        let bs = [
            Button { x1: 200, y1: 150, x2: 520, y2: 198, scheme: 1, auto: false, up: 2, down: 2, left: 1, right: 1, command: [0x30, 2, 0, 0, 0, 1, 0, 0] },
            Button { x1: 200, y1: 214, x2: 719, y2: 575, scheme: 1, auto: true, up: 1, down: 1, left: 2, right: 2, command: [0x30, 2, 0, 0, 0, 2, 0, 0] },
        ];
        let pci = parse(&nav_pack(48_003, 87_042, Some(&bs), 2)).unwrap();
        assert_eq!((pci.start, pci.end), (48_003, 87_042));
        let h = pci.hli.unwrap();
        assert_eq!((h.status, h.count, h.force_select, h.groups), (1, 2, 2, 1));
        assert_eq!(h.group(false), &bs[..]);
        let hl = h.highlight(h.group(false), 1, false).unwrap();
        assert_eq!(hl, Highlight { rect: [200, 150, 520, 198], colour: [0, 2, 0, 0], alpha: [0, 15, 0, 0] });
        assert_eq!(h.highlight(h.group(false), 2, true).unwrap().colour, [0, 3, 0, 0]);
        assert!(h.highlight(h.group(false), 3, false).is_none());
        // no highlight information, and not a NAV pack at all
        assert!(parse(&nav_pack(0, 3003, None, 0)).unwrap().hli.is_none());
        assert!(parse(&[0u8; 2048]).is_none());
    }

    #[test]
    fn the_group_for_the_shape_shown_is_picked() {
        let mut h = Hli { groups: 2, group_types: [1, 2, 0], count: 3, ..Default::default() };
        h.buttons = (0..36).map(|i| Button { up: i as u8, ..Default::default() }).collect();
        assert_eq!(h.group(true)[0].up, 0);
        h.group_types = [2, 1, 0];
        assert_eq!(h.group(true)[0].up, 18);
        assert_eq!(h.group(true).len(), 3);
        // a 4:3 picture: the group marked 4:3; none: the first
        h.group_types = [1, 0, 0];
        assert_eq!(h.group(false)[0].up, 18);
        h.groups = 3;
        h.group_types = [1, 2, 4];
        assert_eq!(h.group(false)[0].up, 0);
    }
}
