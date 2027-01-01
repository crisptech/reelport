//! The DVD-Video navigation commands, from the public description of their layout (the README's "Discs" lists the
//! pages): 8-octet commands of eight types (0 goto, break and the temporary parental level; 1 links within a domain,
//! and jumps and calls across domains; 2 system register sets; 3 general register sets and arithmetic; 4 to 6 a set,
//! a compare and a link together), each with an optional compare of a register against a register or a value. The
//! registers: 16 general (GPRM, 16 bits, each in register or counter mode) and 24 system (SPRM). Portable: what a
//! command does to the registers is done here; where it goes (a link, a jump) is handed back to nav.rs.

pub type Result<T> = std::result::Result<T, String>;

/// Commands run at most between two pictures (a disc whose commands go round without showing anything ends in an
/// error, not a hang).
pub const MAX_STEPS: u32 = 10_000;

/// The system registers players set: 0 menu language, 1 sound stream, 2 subpicture stream (bit 6: shown), 3 angle,
/// 4 title, 5 title in the set, 6 PGC, 7 chapter, 8 highlighted button (times 1024), 9 navigation timer, 10 its PGC,
/// 11 karaoke mixing, 12 parental country, 13 parental level, 14 video preference, 15 sound capabilities, 16 to 19
/// preferred sound and subpicture languages and their extensions, 20 region.
pub mod sprm {
    pub const MENU_LANG: usize = 0;
    pub const AUDIO: usize = 1;
    pub const SUBPICTURE: usize = 2;
    pub const ANGLE: usize = 3;
    pub const TITLE: usize = 4;
    pub const VTS_TITLE: usize = 5;
    pub const PGC: usize = 6;
    pub const CHAPTER: usize = 7;
    pub const BUTTON: usize = 8;
    pub const NV_TIMER: usize = 9;
    pub const NV_PGC: usize = 10;
    pub const MIXING: usize = 11;
    pub const PARENTAL: usize = 13;
}

/// The registers. Counter mode: a general register counts up once a second from the value last written to it.
#[derive(Clone, Debug)]
pub struct Regs {
    pub gprm: [u16; 16],
    /// Registers in counter mode: when (seconds on `clock`) their value was written.
    pub counting: [Option<f64>; 16],
    pub sprm: [u16; 24],
    /// Seconds on the navigation's clock (the caller moves it on); counters and the timer read it.
    pub clock: f64,
    /// When the navigation timer (SPRM 9) was set, on `clock`.
    pub timer_set: Option<f64>,
    /// The state of the random number generator (the `rnd` operation).
    pub seed: u32,
}

impl Default for Regs {
    fn default() -> Regs {
        let mut sprm = [0u16; 24];
        sprm[0] = u16::from_be_bytes(*b"en");
        sprm[sprm::AUDIO] = 15;
        sprm[sprm::SUBPICTURE] = 62;
        sprm[sprm::ANGLE] = 1;
        sprm[sprm::TITLE] = 1;
        sprm[sprm::VTS_TITLE] = 1;
        sprm[sprm::CHAPTER] = 1;
        sprm[sprm::BUTTON] = 1 << 10;
        sprm[12] = u16::from_be_bytes(*b"US");
        sprm[sprm::PARENTAL] = 15;
        // 16:9 screen preferred, normal mode
        sprm[14] = 3 << 10;
        // sound reelport plays: AC-3 (14), MPEG (12), DTS (11)
        sprm[15] = 1 << 14 | 1 << 12 | 1 << 11;
        sprm[16] = 0xFFFF;
        sprm[18] = 0xFFFF;
        // region 1
        sprm[20] = 1;
        Regs { gprm: [0; 16], counting: [None; 16], sprm, clock: 0.0, timer_set: None, seed: 0x2545_F491 }
    }
}

impl Regs {
    /// Register `r` as a command names it: 0-15 general, 0x80-0x97 system.
    pub fn get(&self, r: u8) -> Result<u16> {
        match r {
            0..=15 => Ok(self.gpr(r as usize)),
            0x80..=0x97 => Ok(if r == 0x89 { self.timer_left() } else { self.sprm[(r - 0x80) as usize] }),
            _ => Err(format!("a command names register {r:#04x}, which there is none of")),
        }
    }

    /// General register `i` (a counter's value counted on to now).
    pub fn gpr(&self, i: usize) -> u16 {
        match self.counting[i] {
            Some(at) => self.gprm[i].wrapping_add(((self.clock - at).max(0.0) as u64 & 0xFFFF) as u16),
            None => self.gprm[i],
        }
    }

    /// Writes general register `i`, keeping its mode (a counter counts on from the new value).
    pub fn set_gpr(&mut self, i: usize, v: u16) {
        self.gprm[i] = v;
        if self.counting[i].is_some() {
            self.counting[i] = Some(self.clock);
        }
    }

    /// The navigation timer's seconds left.
    pub fn timer_left(&self) -> u16 {
        match self.timer_set {
            Some(at) => (self.sprm[sprm::NV_TIMER] as f64 - (self.clock - at).max(0.0)).max(0.0) as u16,
            None => self.sprm[sprm::NV_TIMER],
        }
    }

    /// The highlighted button (1-36; SPRM 8 holds it times 1024).
    pub fn button(&self) -> u8 {
        (self.sprm[sprm::BUTTON] >> 10) as u8
    }

    pub fn set_button(&mut self, b: u8) {
        self.sprm[sprm::BUTTON] = (b as u16) << 10;
    }

    fn random(&mut self, top: u16) -> u16 {
        // xorshift32
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.seed = x;
        if top == 0 { 0 } else { (x % top as u32) as u16 + 1 }
    }
}

/// A link within the domain: the link subset codes (1 top cell, 2 next cell, 3 previous cell, 5 top program, 6 next
/// program, 7 previous program, 9 top PGC, 10 next PGC, 11 previous PGC, 12 up PGC, 13 tail PGC (its post commands),
/// 16 resume), or a PGC, chapter, program or cell by number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Sub(u8),
    Pgcn(u16),
    Pttn(u16),
    Pgn(u8),
    Cn(u8),
}

pub const RSM: u8 = 0x10;

/// A jump or call across domains. Calls keep a resume point (`rsm`: the cell to resume at, 0 the one playing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Jump {
    Exit,
    /// A title by its number on the disc.
    Tt(u8),
    /// A title of the title set playing, and a chapter of it.
    VtsTt(u8),
    VtsPtt(u8, u16),
    FirstPlay,
    /// A VMGM menu by its type (2: title).
    VmgmMenu(u8),
    /// A title set's menu: the set, its title, the menu type (3 root, 4 subpicture, 5 audio, 6 angle, 7 chapter).
    VtsmMenu { vts: u8, ttn: u8, menu: u8 },
    VmgmPgcn(u16),
    CallFirstPlay { rsm: u8 },
    CallVmgmMenu { menu: u8, rsm: u8 },
    CallVtsmMenu { menu: u8, rsm: u8 },
    CallVmgmPgcn { pgcn: u16, rsm: u8 },
}

/// What a command does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Next,
    Goto(u8),
    Break,
    /// A link, and the button to highlight after it (0: as it is).
    Link(Link, u8),
    Jump(Jump),
}

fn be16(c: &[u8; 8], i: usize) -> u16 {
    u16::from_be_bytes([c[i], c[i + 1]])
}

/// A compare (op 1 BC, 2 EQ, 3 NE, 4 GE, 5 GT, 6 LE, 7 LT).
fn compare(op: u8, a: u16, b: u16) -> bool {
    match op {
        1 => a & b != 0,
        2 => a == b,
        3 => a != b,
        4 => a >= b,
        5 => a > b,
        6 => a <= b,
        _ => a < b,
    }
}

/// Set operation `op` (1 mov, 2 swap, 3 add, 4 sub, 5 mul, 6 div, 7 mod, 8 rnd, 9 and, 10 or, 11 xor) on general
/// register `d` with value `v` (`src`: the register it came from, for swap).
fn set_op(r: &mut Regs, op: u8, d: usize, v: u16, src: Option<u8>) -> Result<()> {
    let a = r.gpr(d);
    let out = match op {
        1 => v,
        2 => {
            let Some(s) = src.filter(|s| *s < 16) else { return Err("a swap with something not a general register".into()) };
            r.set_gpr(s as usize, a);
            v
        }
        3 => a.saturating_add(v),
        4 => a.saturating_sub(v),
        5 => a.saturating_mul(v),
        6 => a.checked_div(v).unwrap_or(0xFFFF),
        7 => a.checked_rem(v).unwrap_or(0xFFFF),
        8 => r.random(v),
        9 => a & v,
        10 => a | v,
        11 => a ^ v,
        _ => return Err(format!("set operation {op} is not one there is")),
    };
    r.set_gpr(d, out);
    Ok(())
}

/// A link of a type 1 to 3 command: `cmd` (1 subset, 4 PGC, 5 chapter, 6 program, 7 cell) with its operand in
/// octets 6 and 7.
fn link(cmd: u8, c: &[u8; 8]) -> Result<Flow> {
    let hl = c[6] >> 2;
    Ok(match cmd {
        1 => match c[7] & 0x1F {
            0 => Flow::Next,
            s @ (1..=3 | 5..=7 | 9..=13 | RSM) => Flow::Link(Link::Sub(s), hl),
            s => return Err(format!("link subset code {s:#04x} is not one there is")),
        },
        4 => Flow::Link(Link::Pgcn(be16(c, 6) & 0x7FFF), 0),
        5 => Flow::Link(Link::Pttn(be16(c, 6) & 0x3FF), hl),
        6 => Flow::Link(Link::Pgn(c[7] & 0x7F), hl),
        7 => Flow::Link(Link::Cn(c[7]), hl),
        _ => return Err(format!("link command {cmd} is not one there is")),
    })
}

/// A link subset code with its button (types 4 to 6).
fn sub_link(c: &[u8; 8]) -> Result<Flow> {
    match c[7] & 0x1F {
        0 => Ok(Flow::Next),
        s @ (1..=3 | 5..=7 | 9..=13 | RSM) => Ok(Flow::Link(Link::Sub(s), c[6] >> 2)),
        s => Err(format!("link subset code {s:#04x} is not one there is")),
    }
}

/// Runs one command on the registers; where it goes next comes back. A command that is not one there is, or names a
/// register there is none of, is an error.
pub fn step(r: &mut Regs, c: &[u8; 8]) -> Result<Flow> {
    let kind = c[0] >> 5;
    let direct = c[0] & 0x10 != 0;
    let set = c[0] & 15;
    let imm_cmp = c[1] & 0x80 != 0;
    let cmp = (c[1] >> 4) & 7;
    let cmd = c[1] & 15;
    match kind {
        0 => {
            if cmp != 0 {
                let b = if imm_cmp { be16(c, 4) } else { r.get(c[5])? };
                if !compare(cmp, r.get(c[3])?, b) {
                    return Ok(Flow::Next);
                }
            }
            match cmd {
                0 => Ok(Flow::Next),
                1 => Ok(Flow::Goto(c[7])),
                2 => Ok(Flow::Break),
                3 => {
                    // the temporary parental level: taken (no lock here), then on at its line
                    r.sprm[sprm::PARENTAL] = (c[6] & 15) as u16;
                    Ok(Flow::Goto(c[7]))
                }
                _ => Err(format!("special command {cmd} is not one there is")),
            }
        }
        1 if !direct => {
            if cmp != 0 {
                let b = if imm_cmp { be16(c, 4) } else { r.get(c[5])? };
                if !compare(cmp, r.get(c[3])?, b) {
                    return Ok(Flow::Next);
                }
            }
            if cmd == 0 { Ok(Flow::Next) } else { link(cmd, c) }
        }
        1 => {
            if cmp != 0 && !compare(cmp, r.get(c[6])?, r.get(c[7])?) {
                return Ok(Flow::Next);
            }
            let sel = c[5] >> 6;
            let menu = c[5] & 15;
            Ok(Flow::Jump(match cmd {
                0 => return Ok(Flow::Next),
                1 => Jump::Exit,
                2 => Jump::Tt(c[5]),
                3 => Jump::VtsTt(c[5]),
                5 => Jump::VtsPtt(c[5], be16(c, 2) & 0x3FF),
                6 => match sel {
                    0 => Jump::FirstPlay,
                    1 => Jump::VmgmMenu(menu),
                    2 => Jump::VtsmMenu { vts: c[4], ttn: c[3], menu },
                    _ => Jump::VmgmPgcn(be16(c, 2) & 0x7FFF),
                },
                8 => match sel {
                    0 => Jump::CallFirstPlay { rsm: c[4] },
                    1 => Jump::CallVmgmMenu { menu, rsm: c[4] },
                    2 => Jump::CallVtsmMenu { menu, rsm: c[4] },
                    _ => Jump::CallVmgmPgcn { pgcn: be16(c, 2) & 0x7FFF, rsm: c[4] },
                },
                _ => return Err(format!("jump command {cmd} is not one there is")),
            }))
        }
        2 => {
            if cmp != 0 {
                if cmd != 0 {
                    return Err("a system set with both a compare and a link".into());
                }
                if !compare(cmp, r.get(c[6])?, r.get(c[7])?) {
                    return Ok(Flow::Next);
                }
            }
            match set {
                0 => {}
                1 => {
                    // sound, subpicture, angle: each when its flag is set
                    for (k, reg) in [(3, sprm::AUDIO), (4, sprm::SUBPICTURE), (5, sprm::ANGLE)] {
                        if c[k] & 0x80 != 0 {
                            let v = if direct { (c[k] & 0x7F) as u16 } else { r.get(c[k] & 15)? };
                            let ok = match reg {
                                sprm::AUDIO => v < 8 || v == 15,
                                sprm::SUBPICTURE => v & 0x3F < 32 || matches!(v & 0x3F, 62 | 63),
                                _ => (1..=9).contains(&v),
                            };
                            if ok {
                                r.sprm[reg] = if reg == sprm::SUBPICTURE { v & 0x7F } else { v };
                            }
                        }
                    }
                }
                2 => {
                    r.sprm[sprm::NV_TIMER] = if direct { be16(c, 2) } else { r.get(c[3])? };
                    r.sprm[sprm::NV_PGC] = be16(c, 4);
                    r.timer_set = Some(r.clock);
                }
                3 => {
                    let v = if direct { be16(c, 2) } else { r.get(c[3])? };
                    let d = (c[5] & 15) as usize;
                    r.counting[d] = (c[5] & 0x80 != 0).then_some(r.clock);
                    r.gprm[d] = v;
                }
                4 => r.sprm[sprm::MIXING] = if direct { be16(c, 4) } else { r.gpr((c[5] & 15) as usize) },
                6 => {
                    let v = if direct { be16(c, 4) } else { r.gpr((c[5] & 15) as usize) };
                    let b = v >> 10;
                    if (1..=36).contains(&b) {
                        r.sprm[sprm::BUTTON] = b << 10;
                    }
                }
                _ => return Err(format!("system set {set} is not one there is")),
            }
            if cmp == 0 && cmd != 0 { link(cmd, c) } else { Ok(Flow::Next) }
        }
        3 => {
            if cmp != 0 {
                if cmd != 0 {
                    return Err("a set with both a compare and a link".into());
                }
                let b = if imm_cmp { be16(c, 6) } else { r.get(c[7])? };
                if !compare(cmp, r.get(c[2])?, b) {
                    return Ok(Flow::Next);
                }
            }
            if set != 0 {
                let d = (c[3] & 15) as usize;
                let (v, src) = if direct { (be16(c, 4), None) } else { (r.get(c[5])?, Some(c[5])) };
                set_op(r, set, d, v, src)?;
            }
            if cmp == 0 && cmd != 0 { link(cmd, c) } else { Ok(Flow::Next) }
        }
        4 => {
            // set, then compare the register set, then link when true
            let d = (c[1] & 15) as usize;
            let (v, src) = if direct { (be16(c, 2), None) } else { (r.get(c[3])?, Some(c[3])) };
            set_op(r, set, d, v, src)?;
            let b = if imm_cmp { be16(c, 4) } else { r.get(c[5])? };
            if cmp == 0 || compare(cmp, r.gpr(d), b) { sub_link(c) } else { Ok(Flow::Next) }
        }
        5 | 6 => {
            // compare; when true set (and for 5 link); 6 links whatever the compare
            let d = (c[1] & 15) as usize;
            let (a, b) = if direct {
                if imm_cmp {
                    return Err("a compare-set-link with both values immediate".into());
                }
                (r.get(c[4])?, r.get(c[5])?)
            } else {
                (r.get(c[3])?, if imm_cmp { be16(c, 4) } else { r.get(c[5])? })
            };
            let yes = cmp == 0 || compare(cmp, a, b);
            if yes {
                let (v, src) = if direct { (be16(c, 2), None) } else { (r.get(c[2])?, Some(c[2])) };
                set_op(r, set, d, v, src)?;
            }
            if yes || kind == 6 { sub_link(c) } else { Ok(Flow::Next) }
        }
        _ => Err(format!("command type {kind} is not one there is")),
    }
}

/// How a list of commands (pre, post, cell, or a button's one) ended: it ran out or broke off (None), or a link or
/// jump with the button to highlight.
pub type Ending = Option<Flow>;

/// Runs commands from line 1 (gotos move within the list) until one links or jumps, a break, or the end. `steps`
/// counts down the commands run since the last picture: none left is an error.
pub fn run(r: &mut Regs, list: &[[u8; 8]], steps: &mut u32) -> Result<Ending> {
    let mut i = 0usize;
    while i < list.len() {
        if *steps == 0 {
            return Err(format!("the disc's commands ran {MAX_STEPS} times without showing a picture (a loop)"));
        }
        *steps -= 1;
        match step(r, &list[i]).map_err(|e| format!("{e} (command {}: {})", i + 1, hex(&list[i])))? {
            Flow::Next => i += 1,
            Flow::Goto(0) => return Ok(None),
            Flow::Goto(n) => i = n as usize - 1,
            Flow::Break => return Ok(None),
            f => return Ok(Some(f)),
        }
    }
    Ok(None)
}

pub fn hex(c: &[u8; 8]) -> String {
    c.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run1(r: &mut Regs, c: [u8; 8]) -> Flow {
        step(r, &c).unwrap()
    }

    #[test]
    fn sets_and_arithmetic_work_on_general_registers() {
        let mut r = Regs::default();
        // g1 = 0; g15 = 4 (dvdauthor's "g1 = 0", a button's "g15 = 4; tail")
        assert_eq!(run1(&mut r, [0x71, 0, 0, 1, 0, 0, 0, 0]), Flow::Next);
        assert_eq!(run1(&mut r, [0x71, 0x01, 0, 0x0F, 0, 4, 0, 0x0D]), Flow::Link(Link::Sub(13), 0));
        assert_eq!(r.gpr(15), 4);
        // g14 = g15 (register mov), g14 += g15, g15 &= 0xff, g14 -= g15, swap g14 <-> g15
        run1(&mut r, [0x61, 0, 0, 0x0E, 0, 0x0F, 0, 0]);
        run1(&mut r, [0x63, 0, 0, 0x0E, 0, 0x0F, 0, 0]);
        assert_eq!(r.gpr(14), 8);
        run1(&mut r, [0x79, 0, 0, 0x0F, 0, 0xFF, 0, 0]);
        run1(&mut r, [0x64, 0, 0, 0x0E, 0, 0x0F, 0, 0]);
        assert_eq!(r.gpr(14), 4);
        r.set_gpr(15, 9);
        run1(&mut r, [0x62, 0, 0, 0x0E, 0, 0x0F, 0, 0]);
        assert_eq!((r.gpr(14), r.gpr(15)), (9, 4));
        // mul, div, mod, and, or, xor; div by 0 gives 0xFFFF
        r.set_gpr(2, 7);
        run1(&mut r, [0x75, 0, 0, 2, 0, 6, 0, 0]);
        assert_eq!(r.gpr(2), 42);
        run1(&mut r, [0x76, 0, 0, 2, 0, 5, 0, 0]);
        assert_eq!(r.gpr(2), 8);
        run1(&mut r, [0x77, 0, 0, 2, 0, 3, 0, 0]);
        assert_eq!(r.gpr(2), 2);
        run1(&mut r, [0x7A, 0, 0, 2, 0, 0x10, 0, 0]);
        run1(&mut r, [0x7B, 0, 0, 2, 0, 0x12, 0, 0]);
        assert_eq!(r.gpr(2), 0);
        run1(&mut r, [0x76, 0, 0, 2, 0, 0, 0, 0]);
        assert_eq!(r.gpr(2), 0xFFFF);
        // add saturates, rnd stays in 1..=n
        run1(&mut r, [0x73, 0, 0, 2, 0, 5, 0, 0]);
        assert_eq!(r.gpr(2), 0xFFFF);
        for _ in 0..50 {
            run1(&mut r, [0x78, 0, 0, 3, 0, 6, 0, 0]);
            assert!((1..=6).contains(&r.gpr(3)));
        }
    }

    #[test]
    fn compares_guard_their_command() {
        let mut r = Regs::default();
        r.set_gpr(15, 0x8101);
        // if (g15 == 0x8101) g15 = 0x8102 (dvdauthor's jump pad)
        run1(&mut r, [0x71, 0xA0, 0x0F, 0x0F, 0x81, 0x02, 0x81, 0x01]);
        assert_eq!(r.gpr(15), 0x8102);
        run1(&mut r, [0x71, 0xA0, 0x0F, 0x0F, 0x99, 0x99, 0x81, 0x01]);
        assert_eq!(r.gpr(15), 0x8102);
        // if (g1 != 1) goto 4
        assert_eq!(run1(&mut r, [0x00, 0xB1, 0, 1, 0, 1, 0, 4]), Flow::Goto(4));
        r.set_gpr(1, 1);
        assert_eq!(run1(&mut r, [0x00, 0xB1, 0, 1, 0, 1, 0, 4]), Flow::Next);
        // a jump guarded by a register compare: if (g14 == g13) JumpSS VTSM vts 1 title 1 menu 7
        r.set_gpr(14, 2);
        r.set_gpr(13, 2);
        assert_eq!(run1(&mut r, [0x30, 0x26, 0, 1, 1, 0x87, 0x0E, 0x0D]), Flow::Jump(Jump::VtsmMenu { vts: 1, ttn: 1, menu: 7 }));
        r.set_gpr(13, 3);
        assert_eq!(run1(&mut r, [0x30, 0x26, 0, 1, 1, 0x87, 0x0E, 0x0D]), Flow::Next);
        // every compare operator
        for (op, a, b, want) in [(1, 6, 2, true), (1, 4, 2, false), (2, 3, 3, true), (3, 3, 3, false), (4, 3, 3, true), (5, 3, 3, false), (6, 2, 3, true), (7, 3, 3, false)] {
            assert_eq!(compare(op, a, b), want, "op {op}");
        }
        // a link guarded by a value compare: if (g14 == 0x7b00) LinkPGCN 1
        r.set_gpr(14, 0x7B00);
        assert_eq!(run1(&mut r, [0x20, 0xA4, 0, 0x0E, 0x7B, 0, 0, 1]), Flow::Link(Link::Pgcn(1), 0));
    }

    #[test]
    fn jumps_and_calls_name_their_targets() {
        let mut r = Regs::default();
        assert_eq!(run1(&mut r, [0x30, 0x02, 0, 0, 0, 3, 0, 0]), Flow::Jump(Jump::Tt(3)));
        assert_eq!(run1(&mut r, [0x30, 0x01, 0, 0, 0, 0, 0, 0]), Flow::Jump(Jump::Exit));
        assert_eq!(run1(&mut r, [0x30, 0x05, 0, 4, 0, 1, 0, 0]), Flow::Jump(Jump::VtsPtt(1, 4)));
        assert_eq!(run1(&mut r, [0x30, 0x03, 0, 0, 0, 2, 0, 0]), Flow::Jump(Jump::VtsTt(2)));
        assert_eq!(run1(&mut r, [0x30, 0x06, 0, 1, 0, 0xC0, 0, 0]), Flow::Jump(Jump::VmgmPgcn(1)));
        assert_eq!(run1(&mut r, [0x30, 0x06, 0, 0, 0, 0x42, 0, 0]), Flow::Jump(Jump::VmgmMenu(2)));
        assert_eq!(run1(&mut r, [0x30, 0x06, 0, 0, 0, 0x00, 0, 0]), Flow::Jump(Jump::FirstPlay));
        assert_eq!(run1(&mut r, [0x30, 0x08, 0, 0, 1, 0x87, 0, 0]), Flow::Jump(Jump::CallVtsmMenu { menu: 7, rsm: 1 }));
        assert_eq!(run1(&mut r, [0x30, 0x08, 0, 1, 1, 0xC0, 0, 0]), Flow::Jump(Jump::CallVmgmPgcn { pgcn: 1, rsm: 1 }));
        assert_eq!(run1(&mut r, [0x30, 0x08, 0, 0, 0, 0x42, 0, 0]), Flow::Jump(Jump::CallVmgmMenu { menu: 2, rsm: 0 }));
        // links: resume, a cell with a button, a chapter
        assert_eq!(run1(&mut r, [0x20, 0x01, 0, 0, 0, 0, 0, 0x10]), Flow::Link(Link::Sub(RSM), 0));
        assert_eq!(run1(&mut r, [0x20, 0x07, 0, 0, 0, 0, 0x0C, 2]), Flow::Link(Link::Cn(2), 3));
        assert_eq!(run1(&mut r, [0x20, 0x05, 0, 0, 0, 0, 0, 3]), Flow::Link(Link::Pttn(3), 0));
    }

    #[test]
    fn system_sets_change_streams_buttons_and_the_timer() {
        let mut r = Regs::default();
        // audio = 1 (immediate), then from g3 = 2; subpicture 1 shown
        run1(&mut r, [0x51, 0, 0, 0x81, 0, 0, 0, 0]);
        assert_eq!(r.sprm[sprm::AUDIO], 1);
        r.set_gpr(3, 2);
        run1(&mut r, [0x41, 0, 0, 0x83, 0, 0, 0, 0]);
        assert_eq!(r.sprm[sprm::AUDIO], 2);
        run1(&mut r, [0x51, 0, 0, 0, 0xC1, 0, 0, 0]);
        assert_eq!(r.sprm[sprm::SUBPICTURE], 0x41);
        // an audio stream past 7 (and not 15) is not taken
        run1(&mut r, [0x51, 0, 0, 0x89, 0, 0, 0, 0]);
        assert_eq!(r.sprm[sprm::AUDIO], 2);
        // SetHL_BTNN 3 (immediate, times 1024), and from g4
        run1(&mut r, [0x56, 0, 0, 0, 0x0C, 0, 0, 0]);
        assert_eq!(r.button(), 3);
        r.set_gpr(4, 5 << 10);
        run1(&mut r, [0x46, 0, 0, 0, 0, 4, 0, 0]);
        assert_eq!(r.button(), 5);
        // the navigation timer: 10 s to PGC 2, counting down on the clock
        run1(&mut r, [0x52, 0, 0, 10, 0, 2, 0, 0]);
        r.clock = 4.5;
        assert_eq!((r.get(0x89).unwrap(), r.sprm[sprm::NV_PGC]), (5, 2));
        // a counter: g6 = 100 in counter mode counts a second at a time
        run1(&mut r, [0x53, 0, 0, 100, 0, 0x86, 0, 0]);
        r.clock = 7.6;
        assert_eq!(r.gpr(6), 103);
        // a system register read: SPRM 8 into g0
        run1(&mut r, [0x61, 0, 0, 0, 0, 0x88, 0, 0]);
        assert_eq!(r.gpr(0), 5 << 10);
    }

    #[test]
    fn combined_set_compare_link_commands() {
        let mut r = Regs::default();
        // type 4: g2 += 1, if g2 == 1 link next cell (button 2)
        assert_eq!(run1(&mut r, [0x93, 0xA2, 0, 1, 0, 1, 0x08, 2]), Flow::Link(Link::Sub(2), 2));
        assert_eq!(run1(&mut r, [0x93, 0xA2, 0, 1, 0, 1, 0x08, 2]), Flow::Next);
        assert_eq!(r.gpr(2), 2);
        // type 5: if g2 == 2 { g2 = g5; link top PGC }
        r.set_gpr(5, 9);
        assert_eq!(run1(&mut r, [0xA1, 0xA2, 5, 2, 0, 2, 0, 9]), Flow::Link(Link::Sub(9), 0));
        assert_eq!(r.gpr(2), 9);
        assert_eq!(run1(&mut r, [0xA1, 0xA2, 5, 2, 0, 2, 0, 9]), Flow::Next);
        // with the set immediate: if g2 == g3 { g2 = 4; ... }; both immediate is not a command
        r.set_gpr(3, 9);
        assert_eq!(run1(&mut r, [0xB1, 0x22, 0, 4, 2, 3, 0, 9]), Flow::Link(Link::Sub(9), 0));
        assert_eq!(r.gpr(2), 4);
        assert!(step(&mut r, &[0xB1, 0xA2, 0, 4, 2, 3, 0, 9]).is_err());
        // type 6: the link happens whatever the compare
        assert_eq!(run1(&mut r, [0xC1, 0xA2, 5, 2, 0, 2, 0, 9]), Flow::Link(Link::Sub(9), 0));
        assert_eq!(r.gpr(2), 4);
    }

    #[test]
    fn bad_commands_end_in_errors_and_loops_run_out() {
        let mut r = Regs::default();
        for bad in [[0xE0, 0, 0, 0, 0, 0, 0, 0], [0x00, 0x05, 0, 0, 0, 0, 0, 0], [0x20, 0x02, 0, 0, 0, 0, 0, 0], [0x61, 0, 0, 0, 0, 0x40, 0, 0], [0x7C, 0, 0, 0, 0, 0, 0, 0]] {
            assert!(step(&mut r, &bad).is_err(), "{}", hex(&bad));
        }
        // goto 1 forever
        let mut steps = MAX_STEPS;
        let e = run(&mut r, &[[0x00, 0x01, 0, 0, 0, 0, 0, 1]], &mut steps).unwrap_err();
        assert!(e.contains("without showing a picture"), "{e}");
        // goto past the end and break end the list quietly
        let mut steps = MAX_STEPS;
        assert_eq!(run(&mut r, &[[0x00, 0x01, 0, 0, 0, 0, 0, 9], [0x30, 1, 0, 0, 0, 0, 0, 0]], &mut steps).unwrap(), None);
        assert_eq!(run(&mut r, &[[0x00, 0x02, 0, 0, 0, 0, 0, 0], [0x30, 1, 0, 0, 0, 0, 0, 0]], &mut steps).unwrap(), None);
        // every 8-octet pattern of a few seeds: an answer or an error, never a panic
        let mut x = 0x1234_5678u64;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let c = x.to_le_bytes();
            let _ = step(&mut r, &c);
        }
    }
}
