//! DVD-Video information files (VIDEO_TS.IFO, VTS_nn_0.IFO, and their .BUP copies), read from public descriptions of
//! their layout (the pages are listed in the README's "Discs"): the title table of the video manager (VMG), and for each
//! title set (VTS) its video, sound and subpicture attributes, the chapter table (PTT), the program chains (PGCs: their
//! programs, cells, cell playback and position tables, commands, stream control), the cell address table and the time
//! maps. Every table is read from the file's own octets with its bounds checked: a damaged file ends in an error, never
//! a read past the end or a count that asks for more memory than the file holds. Portable: no Windows types.

pub type Result<T> = std::result::Result<T, String>;

/// The largest information file read (they are kilobytes on real discs).
pub const MAX_IFO: u64 = 16 << 20;

/// The file's octets with bounds-checked readers.
struct Buf<'a> {
    d: &'a [u8],
    what: &'a str,
}

impl<'a> Buf<'a> {
    fn get(&self, at: usize, n: usize) -> Result<&'a [u8]> {
        at.checked_add(n).and_then(|e| self.d.get(at..e)).ok_or_else(|| format!("{}: a table runs past the end of the file (octet {at})", self.what))
    }
    fn u8(&self, at: usize) -> Result<u8> {
        Ok(self.get(at, 1)?[0])
    }
    fn u16(&self, at: usize) -> Result<u16> {
        let b = self.get(at, 2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&self, at: usize) -> Result<u32> {
        let b = self.get(at, 4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    /// A table that starts at sector `sector` of the file (0: none).
    fn table(&self, sector: u32) -> Result<Option<usize>> {
        if sector == 0 {
            return Ok(None);
        }
        let at = sector as usize * 2048;
        if at >= self.d.len() {
            return Err(format!("{}: a table starts at sector {sector}, past the end of the file", self.what));
        }
        Ok(Some(at))
    }
}

/// A playback time: hh:mm:ss:ff in BCD, the frame rate in the frame octet's top two bits (3: 30, 1: 25).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Time {
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
    pub frames: u8,
    /// 30 or 25 (0: not said).
    pub rate: u8,
}

fn bcd(b: u8) -> u8 {
    (b >> 4).min(9) * 10 + (b & 15).min(9)
}

impl Time {
    fn parse(b: &[u8]) -> Time {
        let rate = match b[3] >> 6 {
            3 => 30,
            1 => 25,
            _ => 0,
        };
        Time { hours: bcd(b[0]), minutes: bcd(b[1]), seconds: bcd(b[2]), frames: bcd(b[3] & 0x3F), rate }
    }
    /// Seconds: the frames counted at 30000/1001 a second for the 30 frame rate (NTSC), at 25 for 25.
    pub fn secs(&self) -> f64 {
        let whole = self.hours as f64 * 3600.0 + self.minutes as f64 * 60.0 + self.seconds as f64;
        match self.rate {
            30 => (whole * 30.0 + self.frames as f64) * 1001.0 / 30000.0,
            25 => whole + self.frames as f64 / 25.0,
            _ => whole,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoAttr {
    /// MPEG-2 (else MPEG-1).
    pub mpeg2: bool,
    pub pal: bool,
    /// 16:9 (else 4:3).
    pub wide: bool,
    /// The disc forbids the player's own pan-scan or letterbox for a 16:9 picture on a 4:3 screen.
    pub no_pan_scan: bool,
    pub no_letterbox: bool,
    pub width: u32,
    pub height: u32,
    /// The picture is letterboxed (black bars recorded in it).
    pub letterboxed: bool,
    /// PAL only: from film (else camera).
    pub film: bool,
}

impl VideoAttr {
    fn parse(b: &[u8]) -> VideoAttr {
        let pal = (b[0] >> 4) & 3 == 1;
        let res = (b[1] >> 3) & 7;
        let h = if pal { 576 } else { 480 };
        let (width, height) = match res {
            0 => (720, h),
            1 => (704, h),
            2 => (352, h),
            3 => (352, h / 2),
            _ => (720, h),
        };
        VideoAttr {
            mpeg2: b[0] >> 6 == 1,
            pal,
            wide: (b[0] >> 2) & 3 == 3,
            no_pan_scan: b[0] & 2 != 0,
            no_letterbox: b[0] & 1 != 0,
            width,
            height,
            letterboxed: b[1] & 4 != 0,
            film: pal && b[1] & 1 != 0,
        }
    }
    /// "16:9" or "4:3".
    pub fn aspect(&self) -> &'static str {
        if self.wide { "16:9" } else { "4:3" }
    }
    /// The shape of a stored pixel for this display aspect.
    pub fn sar(&self) -> crate::shape::Sar {
        let (dw, dh) = if self.wide { (16, 9) } else { (4, 3) };
        crate::shape::reduce(dw * self.height as u64, dh * self.width as u64).unwrap_or(crate::shape::SQUARE)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioAttr {
    /// 0 AC-3, 2 MPEG-1, 3 MPEG-2 with extension, 4 LPCM, 6 DTS (others unknown).
    pub coding: u8,
    /// Two letters (ISO 639-1) when the disc gives one, else empty.
    pub lang: String,
    pub channels: u8,
    /// Samples a second.
    pub rate: u32,
    /// LPCM: 16, 20 or 24 bits (0 for the others).
    pub bits: u8,
    /// 0 unspecified, 1 normal, 2 for the visually impaired, 3 and 4 director's comments.
    pub extension: u8,
}

fn lang_of(kind: u8, b: &[u8]) -> String {
    if kind == 1 && b[0].is_ascii_alphabetic() && b[1].is_ascii_alphabetic() {
        String::from_utf8_lossy(&b[..2]).to_ascii_lowercase()
    } else {
        String::new()
    }
}

impl AudioAttr {
    fn parse(b: &[u8]) -> AudioAttr {
        let coding = b[0] >> 5;
        let q = b[1] >> 6;
        let rate = match (b[1] >> 4) & 3 {
            0 => 48_000,
            1 => 96_000,
            _ => 0,
        };
        AudioAttr {
            coding,
            lang: lang_of((b[0] >> 2) & 3, &b[2..4]),
            channels: (b[1] & 7) + 1,
            rate,
            bits: if coding == 4 { [16, 20, 24, 0][q as usize] } else { 0 },
            extension: b[5],
        }
    }
    /// The format by name.
    pub fn format(&self) -> &'static str {
        match self.coding {
            0 => "AC-3",
            2 => "MPEG-1 audio",
            3 => "MPEG-2 audio",
            4 => "LPCM",
            6 => "DTS",
            _ => "unknown",
        }
    }
    /// The private stream 1 sub-stream (or, for MPEG audio, the stream_id) stream `n` is carried in.
    pub fn stream_id(&self, n: u8) -> (u8, Option<u8>) {
        match self.coding {
            2 | 3 => (0xC0 + n, None),
            4 => (0xBD, Some(0xA0 + n)),
            6 => (0xBD, Some(0x88 + n)),
            _ => (0xBD, Some(0x80 + n)),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubAttr {
    pub lang: String,
    pub extension: u8,
}

impl SubAttr {
    fn parse(b: &[u8]) -> SubAttr {
        SubAttr { lang: lang_of(b[0] & 3, &b[2..4]), extension: b[5] }
    }
}

/// One cell of a program chain: where it is (sectors of the title set's title VOBs, or of the menu VOBs for a menu
/// chain), how long it plays, and what it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    /// 0 normal, 1 first, 2 middle, 3 last of an angle block.
    pub kind: u8,
    /// 0 normal, 1 angle block.
    pub block: u8,
    pub seamless: bool,
    pub interleaved: bool,
    /// The clock starts again at this cell.
    pub stc_discontinuity: bool,
    pub still: u8,
    pub command: u8,
    pub time: Time,
    pub first_sector: u32,
    pub last_vobu_start: u32,
    pub last_sector: u32,
    pub vob_id: u16,
    pub cell_id: u8,
}

impl Cell {
    pub fn sectors(&self) -> u64 {
        (self.last_sector as u64 + 1).saturating_sub(self.first_sector as u64)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pgc {
    pub time: Time,
    /// Each program's first cell (1-based cell numbers).
    pub programs: Vec<u8>,
    pub cells: Vec<Cell>,
    /// Sound streams 0 to 7: the sub-stream number carrying each, None when not available.
    pub audio: [Option<u8>; 8],
    /// Subpicture streams 0 to 31: the sub-stream number for 4:3, wide, letterbox and pan-scan.
    pub subs: Vec<Option<[u8; 4]>>,
    pub next: u16,
    pub prev: u16,
    pub up: u16,
    pub still: u8,
    pub mode: u8,
    pub pre: Vec<[u8; 8]>,
    pub post: Vec<[u8; 8]>,
    pub cell_commands: Vec<[u8; 8]>,
    /// From the PGC table: the entry flag and the title (VTS title number) or menu type in the category.
    pub entry: bool,
    pub category: u8,
    /// The 16 colours subpictures and highlights pick from: (Y, Cr, Cb).
    pub palette: [[u8; 3]; 16],
}

/// A language unit of a menu table (VMGM_PGCI_UT, VTSM_PGCI_UT): its language, which menus it has (flags: VMGM 0x80
/// title; VTSM 0x80 root, 0x40 subpicture, 0x20 audio, 0x10 angle, 0x08 chapter) and its program chains, whose
/// category's low nibble names the menu an entry chain is (2 title, 3 root, 4 subpicture, 5 audio, 6 angle, 7 chapter).
#[derive(Clone, Debug, Default)]
pub struct MenuLu {
    pub lang: String,
    pub flags: u8,
    pub pgcs: Vec<Pgc>,
}

impl MenuLu {
    /// The entry chain of menu `id` (1-based number in the unit).
    pub fn entry(&self, id: u8) -> Option<u16> {
        self.pgcs.iter().position(|p| p.entry && p.category & 15 == id).map(|i| i as u16 + 1)
    }
}

/// Commands the stream control allows a PGC at most.
const MAX_COMMANDS: usize = 128;

fn pgc(b: &Buf, at: usize) -> Result<Pgc> {
    let programs = b.u8(at + 2)? as usize;
    let cells = b.u8(at + 3)? as usize;
    let mut p = Pgc { time: Time::parse(b.get(at + 4, 4)?), ..Default::default() };
    for i in 0..8 {
        let c = b.get(at + 0x0C + 2 * i, 2)?;
        p.audio[i] = (c[0] & 0x80 != 0).then_some(c[0] & 7);
    }
    for i in 0..32 {
        let c = b.get(at + 0x1C + 4 * i, 4)?;
        p.subs.push((c[0] & 0x80 != 0).then_some([c[0] & 0x1F, c[1] & 0x1F, c[2] & 0x1F, c[3] & 0x1F]));
    }
    while p.subs.last() == Some(&None) {
        p.subs.pop();
    }
    p.next = b.u16(at + 0x9C)?;
    p.prev = b.u16(at + 0x9E)?;
    p.up = b.u16(at + 0xA0)?;
    p.still = b.u8(at + 0xA2)?;
    p.mode = b.u8(at + 0xA3)?;
    for (i, c) in p.palette.iter_mut().enumerate() {
        let e = b.get(at + 0xA4 + 4 * i, 4)?;
        *c = [e[1], e[2], e[3]];
    }
    let (cmd, prog, play, pos) = (b.u16(at + 0xE4)? as usize, b.u16(at + 0xE6)? as usize, b.u16(at + 0xE8)? as usize, b.u16(at + 0xEA)? as usize);
    if cmd != 0 {
        let c = at + cmd;
        let (npre, npost, ncell) = (b.u16(c)? as usize, b.u16(c + 2)? as usize, b.u16(c + 4)? as usize);
        if npre + npost + ncell > MAX_COMMANDS {
            return Err(format!("{}: a program chain has {} commands (at most {MAX_COMMANDS})", b.what, npre + npost + ncell));
        }
        let one = |k: usize| -> Result<[u8; 8]> { Ok(b.get(c + 8 + 8 * k, 8)?.try_into().unwrap()) };
        p.pre = (0..npre).map(one).collect::<Result<_>>()?;
        p.post = (npre..npre + npost).map(one).collect::<Result<_>>()?;
        p.cell_commands = (npre + npost..npre + npost + ncell).map(one).collect::<Result<_>>()?;
    }
    if cells > 0 && (play == 0 || pos == 0) {
        return Err(format!("{}: a program chain has {cells} cells but no cell tables", b.what));
    }
    if programs > 0 && prog == 0 {
        return Err(format!("{}: a program chain has {programs} programs but no program map", b.what));
    }
    for i in 0..programs {
        let first = b.u8(at + prog + i)?;
        if first == 0 || first as usize > cells {
            return Err(format!("{}: program {} starts at cell {first} of {cells}", b.what, i + 1));
        }
        p.programs.push(first);
    }
    for i in 0..cells {
        let c = at + play + 24 * i;
        let cat = b.get(c, 4)?;
        let q = at + pos + 4 * i;
        let cell = Cell {
            kind: cat[0] >> 6,
            block: (cat[0] >> 4) & 3,
            seamless: cat[0] & 8 != 0,
            interleaved: cat[0] & 4 != 0,
            stc_discontinuity: cat[0] & 2 != 0,
            still: cat[2],
            command: cat[3],
            time: Time::parse(b.get(c + 4, 4)?),
            first_sector: b.u32(c + 8)?,
            last_vobu_start: b.u32(c + 16)?,
            last_sector: b.u32(c + 20)?,
            vob_id: b.u16(q)?,
            cell_id: b.u8(q + 3)?,
        };
        if cell.last_sector < cell.first_sector {
            return Err(format!("{}: cell {} ends (sector {}) before it starts (sector {})", b.what, i + 1, cell.last_sector, cell.first_sector));
        }
        p.cells.push(cell);
    }
    Ok(p)
}

/// A PGC information table (VTS_PGCI, or one language unit of a menu table): its chains in order.
fn pgci(b: &Buf, at: usize) -> Result<Vec<Pgc>> {
    let n = b.u16(at)? as usize;
    let mut out = Vec::with_capacity(n.min(b.d.len() / 8));
    for i in 0..n {
        let e = at + 8 + 8 * i;
        let cat = b.get(e, 4)?;
        let off = b.u32(e + 4)? as usize;
        let mut p = pgc(b, at.checked_add(off).ok_or("a PGC offset overflows")?).map_err(|err| format!("{err} (program chain {})", i + 1))?;
        p.entry = cat[0] & 0x80 != 0;
        p.category = cat[0] & 0x7F;
        out.push(p);
    }
    Ok(out)
}

/// A menu table (VMGM_PGCI_UT or VTSM_PGCI_UT): its language units, each laid out as a PGC table (offsets from the
/// unit's start).
fn pgci_ut(b: &Buf, at: usize) -> Result<Vec<MenuLu>> {
    let n = b.u16(at)? as usize;
    if n > 99 {
        return Err(format!("{}: a menu table has {n} language units (at most 99)", b.what));
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let e = b.get(at + 8 + 8 * i, 8)?;
        let off = u32::from_be_bytes([e[4], e[5], e[6], e[7]]) as usize;
        let lang = if e[0].is_ascii_alphabetic() && e[1].is_ascii_alphabetic() { String::from_utf8_lossy(&e[..2]).to_ascii_lowercase() } else { String::new() };
        let pgcs = pgci(b, at.checked_add(off).ok_or("a menu offset overflows")?).map_err(|err| format!("{err} (menu language unit {})", i + 1))?;
        out.push(MenuLu { lang, flags: e[3], pgcs });
    }
    Ok(out)
}

/// A VOBU address map: each VOBU's first sector in its VOBs, in order.
fn admap(b: &Buf, at: usize) -> Result<Vec<u32>> {
    let end = b.u32(at)? as usize;
    let n = end.saturating_add(1).saturating_sub(4) / 4;
    if at + 4 + 4 * n > b.d.len() {
        return Err(format!("{}: a VOBU address map runs past the end of the file", b.what));
    }
    (0..n).map(|i| b.u32(at + 4 + 4 * i)).collect()
}

/// Sound and subpicture attributes at `at` (count, then 8-octet entries) and `sat` (count, then 6-octet entries).
fn stream_attrs(b: &Buf, at: usize, sat: usize, max_subs: usize) -> Result<(Vec<AudioAttr>, Vec<SubAttr>)> {
    let na = (b.u16(at)? as usize).min(8);
    let audio = (0..na).map(|i| Ok(AudioAttr::parse(b.get(at + 2 + 8 * i, 8)?))).collect::<Result<_>>()?;
    let ns = (b.u16(sat)? as usize).min(max_subs);
    let subs = (0..ns).map(|i| Ok(SubAttr::parse(b.get(sat + 2 + 6 * i, 6)?))).collect::<Result<_>>()?;
    Ok((audio, subs))
}

/// One entry of the VMG's title table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleEntry {
    /// Bit 0: not one sequential PGC; the rest as the table gives it.
    pub kind: u8,
    pub angles: u8,
    pub chapters: u16,
    pub parental: u16,
    pub vts: u8,
    /// The title's number within its title set.
    pub ttn: u8,
    pub vts_sector: u32,
}

/// VIDEO_TS.IFO.
#[derive(Clone, Debug, Default)]
pub struct Vmg {
    pub version: u16,
    /// Regions the disc may not be played in (a bit each, region 1 in bit 0).
    pub region_mask: u8,
    pub title_sets: u16,
    pub provider: String,
    pub titles: Vec<TitleEntry>,
    pub first_play: Option<Pgc>,
    pub menu_video: VideoAttr,
    pub menu_audio: Vec<AudioAttr>,
    pub menu_subs: Vec<SubAttr>,
    /// The menus (VMGM_PGCI_UT): one unit per language.
    pub menus: Vec<MenuLu>,
    /// The menu VOBs' VOBU starts (VMGM_VOBU_ADMAP; empty when there is none).
    pub menu_vobus: Vec<u32>,
    /// Why the menu table could not be read (the disc then has no menus here).
    pub menu_error: Option<String>,
}

pub fn vmg(d: &[u8]) -> Result<Vmg> {
    let b = Buf { d, what: "VIDEO_TS.IFO" };
    if b.get(0, 12)? != b"DVDVIDEO-VMG" {
        return Err("VIDEO_TS.IFO does not start with DVDVIDEO-VMG".into());
    }
    let mut v = Vmg {
        version: b.u16(0x20)?,
        region_mask: b.u8(0x23)?,
        title_sets: b.u16(0x3E)?,
        provider: String::from_utf8_lossy(b.get(0x40, 32)?).trim_end_matches(['\0', ' ']).to_string(),
        menu_video: VideoAttr::parse(b.get(0x100, 2)?),
        ..Default::default()
    };
    let fp = b.u32(0x84)? as usize;
    if fp != 0 {
        v.first_play = Some(pgc(&b, fp).map_err(|e| format!("{e} (the first-play program chain)"))?);
    }
    (v.menu_audio, v.menu_subs) = stream_attrs(&b, 0x102, 0x154, 1)?;
    // the menus and the VOBU map are not needed to play titles: a damaged one leaves the disc without them (noted)
    match b.table(b.u32(0xC8)?).and_then(|t| t.map(|at| pgci_ut(&b, at)).transpose()) {
        Ok(m) => v.menus = m.unwrap_or_default(),
        Err(e) => v.menu_error = Some(e),
    }
    v.menu_vobus = b.table(b.u32(0xDC)?).ok().flatten().and_then(|at| admap(&b, at).ok()).unwrap_or_default();
    let Some(tt) = b.table(b.u32(0xC4)?)? else { return Err("VIDEO_TS.IFO has no title table".into()) };
    let n = b.u16(tt)? as usize;
    for i in 0..n {
        let e = b.get(tt + 8 + 12 * i, 12)?;
        v.titles.push(TitleEntry {
            kind: e[0],
            angles: e[1],
            chapters: u16::from_be_bytes([e[2], e[3]]),
            parental: u16::from_be_bytes([e[4], e[5]]),
            vts: e[6],
            ttn: e[7],
            vts_sector: u32::from_be_bytes([e[8], e[9], e[10], e[11]]),
        });
    }
    Ok(v)
}

/// One time map: entry k is the VOBU playing at (k + 1) * unit seconds into the chain (its sector in the title VOBs;
/// bit 31 set: its time codes don't follow on from the one before).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimeMap {
    pub unit: u8,
    pub entries: Vec<u32>,
}

/// An entry of the cell address table: a cell's sectors in the VOBs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellAddr {
    pub vob_id: u16,
    pub cell_id: u8,
    pub first: u32,
    pub last: u32,
}

/// VTS_nn_0.IFO.
#[derive(Clone, Debug, Default)]
pub struct Vts {
    pub video: VideoAttr,
    pub audio: Vec<AudioAttr>,
    pub subs: Vec<SubAttr>,
    pub menu_video: VideoAttr,
    pub menu_audio: Vec<AudioAttr>,
    pub menu_subs: Vec<SubAttr>,
    /// The title set's menus (VTSM_PGCI_UT): one unit per language.
    pub menus: Vec<MenuLu>,
    /// VOBU starts of the menu VOBs and of the title VOBs (the VOBU address maps; empty when there is none).
    pub menu_vobus: Vec<u32>,
    pub vobus: Vec<u32>,
    pub menu_error: Option<String>,
    /// Each title of the set (by its number in the set): its chapters as (PGC number, program number).
    pub ptt: Vec<Vec<(u16, u16)>>,
    pub pgcs: Vec<Pgc>,
    /// One per PGC (may be empty).
    pub time_maps: Vec<TimeMap>,
    pub cells: Vec<CellAddr>,
    /// Sector of the title VOBs and of the menu VOBs from the start of the IFO (0: none).
    pub title_vobs: u32,
    pub menu_vobs: u32,
}

pub fn vts(d: &[u8], what: &str) -> Result<Vts> {
    let b = Buf { d, what };
    if b.get(0, 12)? != b"DVDVIDEO-VTS" {
        return Err(format!("{what} does not start with DVDVIDEO-VTS"));
    }
    let mut v = Vts {
        menu_video: VideoAttr::parse(b.get(0x100, 2)?),
        video: VideoAttr::parse(b.get(0x200, 2)?),
        menu_vobs: b.u32(0xC0)?,
        title_vobs: b.u32(0xC4)?,
        ..Default::default()
    };
    let na = (b.u16(0x202)? as usize).min(8);
    for i in 0..na {
        v.audio.push(AudioAttr::parse(b.get(0x204 + 8 * i, 8)?));
    }
    let ns = (b.u16(0x254)? as usize).min(32);
    for i in 0..ns {
        v.subs.push(SubAttr::parse(b.get(0x256 + 6 * i, 6)?));
    }
    if let Some(at) = b.table(b.u32(0xCC)?)? {
        v.pgcs = pgci(&b, at)?;
    }
    if let Ok((a, s)) = stream_attrs(&b, 0x102, 0x154, 1) {
        (v.menu_audio, v.menu_subs) = (a, s);
    }
    match b.table(b.u32(0xD0)?).and_then(|t| t.map(|at| pgci_ut(&b, at)).transpose()) {
        Ok(m) => v.menus = m.unwrap_or_default(),
        Err(e) => v.menu_error = Some(e),
    }
    v.menu_vobus = b.table(b.u32(0xDC)?).ok().flatten().and_then(|at| admap(&b, at).ok()).unwrap_or_default();
    v.vobus = b.table(b.u32(0xE4)?).ok().flatten().and_then(|at| admap(&b, at).ok()).unwrap_or_default();
    if let Some(at) = b.table(b.u32(0xC8)?)? {
        let n = b.u16(at)? as usize;
        let end = (b.u32(at + 4)? as usize).saturating_add(1);
        let mut offs = Vec::with_capacity(n.min(d.len() / 4));
        for i in 0..n {
            offs.push(b.u32(at + 8 + 4 * i)? as usize);
        }
        for (i, &o) in offs.iter().enumerate() {
            // a title's chapters run to the next title's table (or the table's end)
            let stop = offs.get(i + 1).copied().unwrap_or(end).max(o);
            let count = (stop - o) / 4;
            if count > 999 {
                return Err(format!("{what}: title {} has {count} chapters (at most 999)", i + 1));
            }
            let mut ch = Vec::with_capacity(count);
            for k in 0..count {
                ch.push((b.u16(at + o + 4 * k)?, b.u16(at + o + 4 * k + 2)?));
            }
            v.ptt.push(ch);
        }
    }
    if let Some(at) = b.table(b.u32(0xD4)?)? {
        let n = b.u16(at)? as usize;
        for i in 0..n {
            let t = at + b.u32(at + 8 + 4 * i)? as usize;
            let count = b.u16(t + 2)? as usize;
            let mut entries = Vec::with_capacity(count.min(d.len() / 4));
            for k in 0..count {
                entries.push(b.u32(t + 4 + 4 * k)?);
            }
            v.time_maps.push(TimeMap { unit: b.u8(t)?, entries });
        }
    }
    if let Some(at) = b.table(b.u32(0xE0)?)? {
        let end = b.u32(at + 4)? as usize;
        let n = end.saturating_add(1).saturating_sub(8) / 12;
        for i in 0..n {
            let e = at + 8 + 12 * i;
            v.cells.push(CellAddr { vob_id: b.u16(e)?, cell_id: b.u8(e + 2)?, first: b.u32(e + 4)?, last: b.u32(e + 8)? });
        }
    }
    Ok(v)
}

#[cfg(test)]
pub(crate) mod build {
    //! Information files made in tests: a VMG and VTSs laid out as the public descriptions give them.

    pub struct PgcSpec {
        /// (first sector, last sector, seconds) of each cell; one program per cell.
        pub cells: Vec<(u32, u32, u32)>,
        pub pre: Vec<[u8; 8]>,
        pub audio: Vec<u8>,
        pub subs: Vec<[u8; 4]>,
    }

    fn put16(d: &mut [u8], at: usize, v: u16) {
        d[at..at + 2].copy_from_slice(&v.to_be_bytes());
    }
    fn put32(d: &mut [u8], at: usize, v: u32) {
        d[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    fn bcd(v: u32) -> u8 {
        (((v / 10 % 10) << 4) | (v % 10)) as u8
    }
    fn time(secs: u32, rate_bits: u8) -> [u8; 4] {
        [bcd(secs / 3600), bcd(secs / 60 % 60), bcd(secs % 60), rate_bits << 6]
    }

    /// What a menu or navigation test adds to a PGC: post and cell commands, per cell its still (0, seconds, 255
    /// endless) and command number, the PGC's still and its next, previous and up PGCs.
    #[derive(Clone, Default)]
    pub struct PgcMore {
        pub post: Vec<[u8; 8]>,
        pub cell_commands: Vec<[u8; 8]>,
        pub cell_still: Vec<u8>,
        pub cell_command: Vec<u8>,
        pub still: u8,
        pub next: u16,
        pub prev: u16,
        pub up: u16,
    }

    pub fn pgc_bytes(p: &PgcSpec, rate_bits: u8) -> Vec<u8> {
        pgc_more_bytes(p, &PgcMore::default(), rate_bits)
    }

    pub fn pgc_more_bytes(p: &PgcSpec, m: &PgcMore, rate_bits: u8) -> Vec<u8> {
        let n = p.cells.len();
        let cmd = 0xEC;
        let ncmd = p.pre.len() + m.post.len() + m.cell_commands.len();
        let cmd_len = 8 + 8 * ncmd;
        let prog = cmd + cmd_len;
        let play = prog + n.next_multiple_of(2);
        let pos = play + 24 * n;
        let mut d = vec![0u8; pos + 4 * n];
        d[2] = n as u8;
        d[3] = n as u8;
        let total: u32 = p.cells.iter().map(|c| c.2).sum();
        d[4..8].copy_from_slice(&time(total, rate_bits));
        for (i, a) in p.audio.iter().enumerate() {
            d[0x0C + 2 * i] = 0x80 | a;
        }
        for (i, s) in p.subs.iter().enumerate() {
            d[0x1C + 4 * i..0x1C + 4 * i + 4].copy_from_slice(&[0x80 | s[0], s[1], s[2], s[3]]);
        }
        put16(&mut d, 0xE4, cmd as u16);
        put16(&mut d, 0xE6, prog as u16);
        put16(&mut d, 0xE8, play as u16);
        put16(&mut d, 0xEA, pos as u16);
        put16(&mut d, cmd, p.pre.len() as u16);
        put16(&mut d, cmd + 2, m.post.len() as u16);
        put16(&mut d, cmd + 4, m.cell_commands.len() as u16);
        put16(&mut d, cmd + 6, (cmd_len - 1) as u16);
        for (i, c) in p.pre.iter().chain(&m.post).chain(&m.cell_commands).enumerate() {
            d[cmd + 8 + 8 * i..cmd + 16 + 8 * i].copy_from_slice(c);
        }
        put16(&mut d, 0x9C, m.next);
        put16(&mut d, 0x9E, m.prev);
        put16(&mut d, 0xA0, m.up);
        d[0xA2] = m.still;
        for (i, c) in p.cells.iter().enumerate() {
            d[prog + i] = (i + 1) as u8;
            let e = play + 24 * i;
            d[e + 2] = m.cell_still.get(i).copied().unwrap_or(0);
            d[e + 3] = m.cell_command.get(i).copied().unwrap_or(0);
            d[e + 4..e + 8].copy_from_slice(&time(c.2, rate_bits));
            put32(&mut d, e + 8, c.0);
            put32(&mut d, e + 16, c.1);
            put32(&mut d, e + 20, c.1);
            put16(&mut d, pos + 4 * i, 1);
            d[pos + 4 * i + 3] = (i + 1) as u8;
        }
        d
    }

    /// A VTS IFO with the given titles (one PGC each), 16:9 or 4:3, PAL or NTSC, the audio (coding, lang) and
    /// subpicture languages, and a time map per PGC (unit 1 s, entries as given).
    pub fn vts_bytes(titles: &[PgcSpec], wide: bool, pal: bool, audio: &[(u8, &str)], subs: &[&str], maps: &[Vec<u32>]) -> Vec<u8> {
        vts_more_bytes(titles, &[], wide, pal, audio, subs, maps)
    }

    /// vts_bytes with each title PGC's extras (`more[i]` for title i + 1; missing: none).
    pub fn vts_more_bytes(titles: &[PgcSpec], more: &[PgcMore], wide: bool, pal: bool, audio: &[(u8, &str)], subs: &[&str], maps: &[Vec<u32>]) -> Vec<u8> {
        let mut d = vec![0u8; 2048];
        d[..12].copy_from_slice(b"DVDVIDEO-VTS");
        d[0x200] = 0x40 | if pal { 0x10 } else { 0 } | if wide { 0x0C } else { 0 };
        put16(&mut d, 0x202, audio.len() as u16);
        for (i, (c, l)) in audio.iter().enumerate() {
            let a = 0x204 + 8 * i;
            d[a] = c << 5 | 0x04;
            d[a + 1] = 1;
            d[a + 2..a + 4].copy_from_slice(&l.as_bytes()[..2]);
        }
        put16(&mut d, 0x254, subs.len() as u16);
        for (i, l) in subs.iter().enumerate() {
            let a = 0x256 + 6 * i;
            d[a] = 1;
            d[a + 2..a + 4].copy_from_slice(&l.as_bytes()[..2]);
        }
        let rate = if pal { 1 } else { 3 };
        // PTT table at sector 1
        let mut ptt = vec![0u8; 8 + 4 * titles.len()];
        put16(&mut ptt, 0, titles.len() as u16);
        let mut body = Vec::new();
        for (t, p) in titles.iter().enumerate() {
            put32(&mut ptt, 8 + 4 * t, (8 + 4 * titles.len() + body.len()) as u32);
            for k in 0..p.cells.len() {
                body.extend_from_slice(&((t + 1) as u16).to_be_bytes());
                body.extend_from_slice(&((k + 1) as u16).to_be_bytes());
            }
        }
        ptt.extend_from_slice(&body);
        let end = ptt.len() as u32 - 1;
        put32(&mut ptt, 4, end);
        // PGCI
        let mut pgci = vec![0u8; 8 + 8 * titles.len()];
        put16(&mut pgci, 0, titles.len() as u16);
        for (t, p) in titles.iter().enumerate() {
            let off = pgci.len() as u32;
            pgci[8 + 8 * t] = 0x80 | (t + 1) as u8;
            put32(&mut pgci, 8 + 8 * t + 4, off);
            pgci.extend(pgc_more_bytes(p, more.get(t).unwrap_or(&PgcMore::default()), rate));
        }
        // TMAPTI
        let mut tm = vec![0u8; 8 + 4 * maps.len()];
        put16(&mut tm, 0, maps.len() as u16);
        for (i, m) in maps.iter().enumerate() {
            let off = tm.len() as u32;
            put32(&mut tm, 8 + 4 * i, off);
            tm.push(1);
            tm.push(0);
            tm.extend_from_slice(&(m.len() as u16).to_be_bytes());
            for e in m {
                tm.extend_from_slice(&e.to_be_bytes());
            }
        }
        for (field, table) in [(0xC8usize, ptt), (0xCC, pgci), (0xD4, tm)] {
            let sector = d.len() / 2048;
            put32(&mut d, field, sector as u32);
            d.extend_from_slice(&table);
            d.resize(d.len().next_multiple_of(2048), 0);
        }
        let vobs = (d.len() / 2048) as u32;
        put32(&mut d, 0xC4, vobs);
        d
    }

    /// A VMG IFO naming `titles` as (VTS, title in the set, chapters), with a first-play chain of `fp` commands.
    pub fn vmg_bytes(titles: &[(u8, u8, u16)], fp: &[[u8; 8]]) -> Vec<u8> {
        let mut d = vec![0u8; 2048];
        d[..12].copy_from_slice(b"DVDVIDEO-VMG");
        put16(&mut d, 0x3E, titles.iter().map(|t| t.0 as u16).max().unwrap_or(0));
        put32(&mut d, 0x84, 0x400);
        let p = pgc_bytes(&PgcSpec { cells: vec![], pre: fp.to_vec(), audio: vec![], subs: vec![] }, 3);
        d[0x400..0x400 + p.len()].copy_from_slice(&p);
        put32(&mut d, 0xC4, 1);
        let mut tt = vec![0u8; 8 + 12 * titles.len()];
        put16(&mut tt, 0, titles.len() as u16);
        for (i, t) in titles.iter().enumerate() {
            let e = 8 + 12 * i;
            tt[e + 1] = 1;
            put16(&mut tt, e + 2, t.2);
            tt[e + 6] = t.0;
            tt[e + 7] = t.1;
        }
        let end = tt.len() as u32 - 1;
        put32(&mut tt, 4, end);
        d.extend_from_slice(&tt);
        d.resize(4096, 0);
        d
    }

    /// One menu PGC: its category octet (0x80 entry | menu type: 2 title, 3 root, 4 subpicture, 5 audio, 6 angle, 7
    /// chapter; 0 not an entry), its cells and commands.
    pub struct MenuPgc {
        pub category: u8,
        pub pgc: PgcSpec,
        pub more: PgcMore,
    }

    /// A menu table (VMGM_PGCI_UT or VTSM_PGCI_UT) with one language unit ("en", `flags`).
    pub fn menu_table(pgcs: &[MenuPgc], flags: u8) -> Vec<u8> {
        let mut ut = vec![0u8; 16];
        put16(&mut ut, 0, 1);
        ut[8..10].copy_from_slice(b"en");
        ut[11] = flags;
        put32(&mut ut, 12, 16);
        let mut lu = vec![0u8; 8 + 8 * pgcs.len()];
        put16(&mut lu, 0, pgcs.len() as u16);
        for (i, m) in pgcs.iter().enumerate() {
            let off = lu.len() as u32;
            lu[8 + 8 * i] = m.category;
            put32(&mut lu, 8 + 8 * i + 4, off);
            lu.extend(pgc_more_bytes(&m.pgc, &m.more, 3));
        }
        let end = (16 + lu.len()) as u32 - 1;
        put32(&mut ut, 4, end);
        let lu_end = lu.len() as u32 - 1;
        put32(&mut lu, 4, lu_end);
        ut.extend(lu);
        ut
    }

    /// An information file with a menu table added at its end (VMG: field 0xC8; VTS: 0xD0); a VTS's title VOB start
    /// (0xC4) moves past it.
    pub fn with_menus(mut d: Vec<u8>, vts: bool, table: &[u8]) -> Vec<u8> {
        d.resize(d.len().next_multiple_of(2048), 0);
        let sector = (d.len() / 2048) as u32;
        put32(&mut d, if vts { 0xD0 } else { 0xC8 }, sector);
        d.extend_from_slice(table);
        d.resize(d.len().next_multiple_of(2048), 0);
        if vts {
            let end = (d.len() / 2048) as u32;
            put32(&mut d, 0xC4, end);
        }
        d
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;

    #[test]
    fn times_count_ntsc_frames_at_30000_over_1001() {
        let t = Time::parse(&[0x00, 0x01, 0x00, 0xC0]);
        assert_eq!((t.minutes, t.rate), (1, 30));
        assert!((t.secs() - 60.06).abs() < 1e-9);
        let p = Time::parse(&[0x01, 0x02, 0x03, 0x40 | 0x12]);
        assert!((p.secs() - (3723.0 + 12.0 / 25.0)).abs() < 1e-9);
    }

    #[test]
    fn a_made_disc_reads_back() {
        let t1 = PgcSpec { cells: vec![(0, 99, 10), (100, 199, 10)], pre: vec![], audio: vec![0, 1], subs: vec![[0, 1, 2, 3]] };
        let v = vts_bytes(&[t1], true, false, &[(0, "en"), (4, "fr")], &["de"], &[vec![10, 20, 0x8000_0005]]);
        let v = vts(&v, "VTS_01_0.IFO").unwrap();
        assert!(v.video.wide && !v.video.pal && v.video.mpeg2);
        assert_eq!((v.video.width, v.video.height), (720, 480));
        assert_eq!(v.video.sar(), (32, 27));
        assert_eq!(v.audio.iter().map(|a| (a.format(), a.lang.as_str())).collect::<Vec<_>>(), [("AC-3", "en"), ("LPCM", "fr")]);
        assert_eq!(v.audio[1].stream_id(1), (0xBD, Some(0xA1)));
        assert_eq!(v.subs[0].lang, "de");
        assert_eq!(v.ptt, vec![vec![(1, 1), (1, 2)]]);
        let p = &v.pgcs[0];
        assert_eq!((p.programs.clone(), p.cells.len(), p.audio[1], p.subs[0]), (vec![1, 2], 2, Some(1), Some([0, 1, 2, 3])));
        assert_eq!((p.cells[1].first_sector, p.cells[1].last_sector), (100, 199));
        assert_eq!(v.time_maps[0], TimeMap { unit: 1, entries: vec![10, 20, 0x8000_0005] });
        let g = vmg(&vmg_bytes(&[(1, 1, 2)], &[[0x30, 2, 0, 0, 0, 1, 0, 0]])).unwrap();
        assert_eq!((g.titles[0].vts, g.titles[0].ttn, g.titles[0].chapters), (1, 1, 2));
        assert_eq!(g.first_play.unwrap().pre, vec![[0x30, 2, 0, 0, 0, 1, 0, 0]]);
    }

    #[test]
    fn damaged_files_end_in_errors() {
        let t1 = PgcSpec { cells: vec![(0, 99, 10), (100, 199, 10)], pre: vec![], audio: vec![0], subs: vec![] };
        let good = vts_bytes(&[t1], false, true, &[(0, "en")], &[], &[vec![1, 2]]);
        // cut anywhere: an error or a reading, never a panic
        for n in (0..good.len()).step_by(7) {
            let _ = vts(&good[..n], "cut");
        }
        let mut bad = good.clone();
        bad[0xCC..0xD0].copy_from_slice(&900u32.to_be_bytes());
        assert!(vts(&bad, "x").unwrap_err().contains("past the end"));
        assert!(vmg(b"DVDVIDEO-VTS").is_err());
    }
}
