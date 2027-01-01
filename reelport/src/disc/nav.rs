//! The DVD-Video navigation machine: the first-play chain, the menus of the VMG and of each title set, titles, and the
//! commands that move between them (vm.rs), the resume point a call keeps, cell and PGC stills, the navigation timer,
//! and the buttons of the NAV packs (pci.rs) with their keys. It decides what plays next (a `Part`: a run of a PGC's
//! cells) and the player plays it; when a part ends, a still runs out or a key is pressed, it is asked again. Portable:
//! no Windows types, no threads; session.rs drives it.

use super::dvd::Dvd;
use super::ifo::Pgc;
use super::pci::{Button, Highlight, Hli};
use super::vm::{self, sprm, Flow, Jump, Link, Regs, RSM};
use std::sync::Arc;

pub type Result<T> = std::result::Result<T, String>;

/// Program chains entered and links followed between two pictures at most (a real disc's jump pads take a few).
pub const MAX_HOPS: u32 = 256;

/// Where the machine is: the first-play chain, the VMG's menus, a title set's menus, or a title set's titles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    FirstPlay,
    Vmgm,
    Vtsm(u8),
    Title(u8),
}

impl Domain {
    pub fn name(&self) -> &'static str {
        match self {
            Domain::FirstPlay => "first play",
            Domain::Vmgm => "vmgm menu",
            Domain::Vtsm(_) => "title set menu",
            Domain::Title(_) => "title",
        }
    }

    /// The title set (0: the VMG).
    pub fn vts(&self) -> u8 {
        match self {
            Domain::Vtsm(v) | Domain::Title(v) => *v,
            _ => 0,
        }
    }

    pub fn is_menu(&self) -> bool {
        !matches!(self, Domain::Title(_))
    }
}

/// What the player plays: cells `first`..=`last` of PGC `pgcn` (1-based) of `dom`. A title's PGC that is the whole of
/// its title is played as the title (`title`: its number), so its chapters, seeks and lists are the title's; `at`:
/// seconds into that stream to start at (None: the first cell's start).
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub dom: Domain,
    pub pgcn: u16,
    pub first: u16,
    pub last: u16,
    pub title: Option<u32>,
    pub at: Option<f64>,
    /// The sound stream (0-7) the registers choose, and the subpicture stream shown (None: none).
    pub audio: Option<u8>,
    pub subpicture: Option<u8>,
}

/// What happens next.
#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    Play(Part),
    /// The picture stays: for so many seconds, or (None) until a key moves on.
    Still(Option<f64>),
    /// The machine has stopped (an exit, or nothing more to play).
    Stop,
    /// Nothing to change (a button whose command did nothing).
    Same,
}

/// The keys of a remote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Activate,
    TitleMenu,
    RootMenu,
    /// Back to where a menu was called from.
    Resume,
}

/// Where a call left a title: its PGC and cell, the seconds into the stream played when it was a key (None: the
/// cell's start), and the title registers (4 to 7) as they were.
#[derive(Clone, Debug, PartialEq)]
struct Resume {
    vts: u8,
    pgcn: u16,
    cell: u16,
    at: Option<f64>,
    regs: [u16; 4],
}

/// After a still: the cell's command and the next cell, or the PGC's post commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterStill {
    Cell,
    Pgc,
}

pub struct Nav {
    pub dvd: Arc<Dvd>,
    pub regs: Regs,
    pub dom: Domain,
    pub pgcn: u16,
    /// The cell playing (1-based; 0: none yet).
    pub cell: u16,
    /// Seconds into the stream playing (the host's position), for a resume point.
    pub pos: f64,
    pub part: Option<Part>,
    resume: Option<Resume>,
    pending: Option<AfterStill>,
    /// Commands left before the next picture.
    steps: u32,
    /// Program chains entered and links followed left before the next picture (each one nests a call, so this
    /// bounds the stack as `steps` bounds the time).
    hops: u32,
    pub stopped: bool,
    pub error: Option<String>,
    /// The buttons shown (the NAV pack's highlight information and the group for the shape shown) and whether the
    /// selected one was activated.
    pub hli: Option<Hli>,
    pub buttons: Vec<Button>,
    pub activated: bool,
    /// The picture is shown wide (16:9): picks the button group.
    pub wide: bool,
}

impl Nav {
    pub fn new(dvd: Arc<Dvd>) -> Nav {
        Nav {
            dvd,
            regs: Regs::default(),
            dom: Domain::FirstPlay,
            pgcn: 0,
            cell: 0,
            pos: 0.0,
            part: None,
            resume: None,
            pending: None,
            steps: vm::MAX_STEPS,
            hops: MAX_HOPS,
            stopped: false,
            error: None,
            hli: None,
            buttons: Vec::new(),
            activated: false,
            wide: false,
        }
    }

    /// An outcome kept: a stop marks the machine stopped, an error stops it and keeps the reason.
    fn kept(&mut self, r: Result<Next>) -> Result<Next> {
        match &r {
            Ok(Next::Stop) => self.stopped = true,
            Ok(Next::Play(p)) => {
                self.part = Some(p.clone());
                self.hli = None;
                self.buttons.clear();
                self.activated = false;
            }
            Err(e) => {
                self.stopped = true;
                self.error = Some(e.clone());
            }
            _ => {}
        }
        r
    }

    /// Runs `f` as one event: a fresh count of commands (between two pictures), the outcome kept.
    fn event(&mut self, f: impl FnOnce(&mut Nav) -> Result<Next>) -> Result<Next> {
        if self.stopped {
            return Ok(Next::Stop);
        }
        self.steps = vm::MAX_STEPS;
        self.hops = MAX_HOPS;
        let r = f(self);
        self.kept(r)
    }

    /// The first-play chain, or (none) the VMG's title menu, else title 1.
    pub fn start(&mut self) -> Result<Next> {
        self.event(|n| {
            if n.dvd.vmg.first_play.is_some() {
                n.enter(Domain::FirstPlay, 0, 1, true)
            } else {
                n.fallback()
            }
        })
    }

    /// Where a first-play chain that goes nowhere leads: the VMG's title menu, else title 1.
    fn fallback(&mut self) -> Result<Next> {
        match self.vmgm_entry(2) {
            Some(p) => self.enter(Domain::Vmgm, p, 1, true),
            None => self.jump_tt(1, 1),
        }
    }

    fn vmgm_entry(&self, menu: u8) -> Option<u16> {
        self.dvd.vmg.menus.first().and_then(|lu| lu.entry(menu))
    }

    fn vtsm_entry(&self, vts: u8, menu: u8) -> Option<u16> {
        let set = self.dvd.sets.get((vts as usize).checked_sub(1)?)?.as_ref().ok()?;
        set.ifo.menus.first().and_then(|lu| lu.entry(menu))
    }

    /// PGC `pgcn` of a domain.
    pub fn pgc(&self, dom: Domain, pgcn: u16) -> Result<&Pgc> {
        self.dvd.pgc_in(dom, pgcn).map_err(|e| format!("the disc's commands lead nowhere: {e}"))
    }

    /// Title `tt` (on the disc): its title set, number in the set, and the (PGC, program) of chapter `ptt`.
    fn title_entry(&self, tt: u32, ptt: u16) -> Result<(u8, u8, u16, u16)> {
        let e = tt.checked_sub(1).and_then(|i| self.dvd.vmg.titles.get(i as usize)).ok_or_else(|| format!("the disc's commands name title {tt}, which it doesn't have"))?;
        self.vts_entry(e.vts, e.ttn, ptt).map(|(p, g)| (e.vts, e.ttn, p, g))
    }

    fn vts_entry(&self, vts: u8, ttn: u8, ptt: u16) -> Result<(u16, u16)> {
        let set = self.dvd.sets.get((vts as usize).wrapping_sub(1)).and_then(|s| s.as_ref().ok()).ok_or_else(|| format!("title set {vts} can't be read"))?;
        let chapters = set.ifo.ptt.get((ttn as usize).wrapping_sub(1)).ok_or_else(|| format!("title set {vts} has no title {ttn}"))?;
        chapters.get((ptt as usize).wrapping_sub(1)).copied().ok_or_else(|| format!("title {ttn} of title set {vts} has no chapter {ptt}"))
    }

    /// The title on the disc a title set's title is.
    fn global_title(&self, vts: u8, ttn: u8) -> Option<u32> {
        self.dvd.vmg.titles.iter().position(|t| t.vts == vts && t.ttn == ttn).map(|i| i as u32 + 1)
    }

    /// The title set's title whose chapters are in PGC `pgcn`.
    fn ttn_of(&self, vts: u8, pgcn: u16) -> Option<u8> {
        let set = self.dvd.sets.get((vts as usize).wrapping_sub(1))?.as_ref().ok()?;
        set.ifo.ptt.iter().position(|ch| ch.iter().any(|c| c.0 == pgcn)).map(|i| i as u8 + 1)
    }

    /// Enters PGC `pgcn` of `dom` at cell `cell`, running its pre commands first when `pre`.
    fn enter(&mut self, dom: Domain, pgcn: u16, cell: u16, pre: bool) -> Result<Next> {
        self.hop()?;
        let p = self.pgc(dom, pgcn)?.clone();
        self.dom = dom;
        self.pgcn = pgcn;
        self.cell = 0;
        self.pending = None;
        if let Domain::Title(v) = dom {
            self.regs.sprm[sprm::PGC] = pgcn;
            if let Some(ttn) = self.ttn_of(v, pgcn) {
                self.regs.sprm[sprm::VTS_TITLE] = ttn as u16;
                if let Some(tt) = self.global_title(v, ttn) {
                    self.regs.sprm[sprm::TITLE] = tt as u16;
                }
            }
        }
        if pre {
            if let Some(f) = vm::run(&mut self.regs, &p.pre, &mut self.steps)? {
                return self.follow(f);
            }
        }
        self.play_cell(cell)
    }

    /// Plays from cell `c` of the PGC: to the PGC's end, or to the first cell with a still or a command.
    fn play_cell(&mut self, c: u16) -> Result<Next> {
        let p = self.pgc(self.dom, self.pgcn)?.clone();
        let n = p.cells.len() as u16;
        if c == 0 || c > n {
            return self.pgc_end();
        }
        let stop_at = |k: u16| {
            let cell = &p.cells[k as usize - 1];
            cell.still != 0 || cell.command != 0
        };
        let last = (c..=n).find(|&k| stop_at(k)).unwrap_or(n);
        self.cell = c;
        self.chapter_of(c);
        let (audio, subpicture) = self.streams(&p);
        // a title's PGC played as its title when the title is that one PGC and no cell before its last stops
        let title = match self.dom {
            Domain::Title(v) if last == n => self.ttn_of(v, self.pgcn).and_then(|ttn| {
                let set = self.dvd.sets.get((v as usize).wrapping_sub(1))?.as_ref().ok()?;
                let one = set.ifo.ptt.get(ttn as usize - 1)?.iter().all(|c| c.0 == self.pgcn);
                one.then(|| self.global_title(v, ttn)).flatten()
            }),
            _ => None,
        };
        Ok(Next::Play(Part { dom: self.dom, pgcn: self.pgcn, first: c, last, title, at: None, audio, subpicture }))
    }

    /// The sound and subpicture streams the registers choose in a title's PGC (the first available sound when the
    /// register names none available); menus play their own.
    fn streams(&mut self, p: &Pgc) -> (Option<u8>, Option<u8>) {
        if self.dom.is_menu() {
            return (None, None);
        }
        let a = self.regs.sprm[sprm::AUDIO] as usize;
        let audio = if a < 8 && p.audio[a].is_some() {
            Some(a as u8)
        } else {
            let first = p.audio.iter().position(|x| x.is_some());
            if let Some(f) = first {
                self.regs.sprm[sprm::AUDIO] = f as u16;
            }
            first.map(|f| f as u8)
        };
        let s = self.regs.sprm[sprm::SUBPICTURE];
        let n = (s & 0x3F) as usize;
        let sub = (s & 0x40 != 0 && n < 32 && p.subs.get(n).copied().flatten().is_some()).then_some(n as u8);
        (audio, sub)
    }

    /// SPRM 7 from the program cell `c` is in (a title's chapter is its program, for a one-PGC title).
    fn chapter_of(&mut self, c: u16) {
        if let (Domain::Title(_), Ok(p)) = (self.dom, self.pgc(self.dom, self.pgcn)) {
            let prog = p.programs.iter().rposition(|&f| f as u16 <= c).map_or(1, |i| i + 1);
            if let Some(ttn) = self.ttn_of(self.dom.vts(), self.pgcn) {
                let set = self.dvd.sets.get((self.dom.vts() as usize).wrapping_sub(1)).and_then(|s| s.as_ref().ok());
                let ptt = set.and_then(|s| s.ifo.ptt.get(ttn as usize - 1)).and_then(|ch| ch.iter().position(|&(g, pg)| g == self.pgcn && pg as usize == prog));
                if let Some(k) = ptt {
                    self.regs.sprm[sprm::CHAPTER] = k as u16 + 1;
                }
            }
        }
    }

    /// The host's position moved on: the cell playing (and the chapter register) follow it.
    pub fn at_cell(&mut self, c: u16) {
        if c != 0 && c != self.cell {
            self.cell = c;
            self.chapter_of(c);
        }
    }

    /// After the PGC's last cell: its still, then its post commands.
    fn pgc_end(&mut self) -> Result<Next> {
        let still = self.pgc(self.dom, self.pgcn)?.still;
        if still != 0 {
            self.pending = Some(AfterStill::Pgc);
            return Ok(Next::Still((still != 255).then_some(still as f64)));
        }
        self.post()
    }

    /// The post commands; with no link or jump, the next PGC, else (first play) the title menu or title 1, else the
    /// end.
    fn post(&mut self) -> Result<Next> {
        let p = self.pgc(self.dom, self.pgcn)?.clone();
        if let Some(f) = vm::run(&mut self.regs, &p.post, &mut self.steps)? {
            return self.follow(f);
        }
        if self.dom == Domain::FirstPlay {
            return self.fallback();
        }
        if p.next != 0 {
            return self.enter(self.dom, p.next, 1, true);
        }
        Ok(Next::Stop)
    }

    /// The part playing came to its end.
    pub fn ended(&mut self) -> Result<Next> {
        self.event(|n| {
            let Some(part) = n.part.clone() else { return Ok(Next::Stop) };
            n.cell = part.last;
            let still = n.pgc(n.dom, n.pgcn)?.cells.get((part.last as usize).wrapping_sub(1)).map_or(0, |c| c.still);
            if still != 0 {
                n.pending = Some(AfterStill::Cell);
                return Ok(Next::Still((still != 255).then_some(still as f64)));
            }
            n.after_cell()
        })
    }

    /// A timed still ran out.
    pub fn still_over(&mut self) -> Result<Next> {
        self.event(|n| match n.pending.take() {
            Some(AfterStill::Cell) => n.after_cell(),
            Some(AfterStill::Pgc) => n.post(),
            None => Ok(Next::Same),
        })
    }

    /// Whether the machine holds a still (timed or not).
    pub fn in_still(&self) -> bool {
        self.pending.is_some()
    }

    /// One more program chain or link before the next picture; none left is an error.
    fn hop(&mut self) -> Result<()> {
        if self.hops == 0 {
            return Err(format!("the disc's commands went through {MAX_HOPS} program chains and links without showing a picture (a loop)"));
        }
        self.hops -= 1;
        Ok(())
    }

    /// The cell's command, then the next cell.
    fn after_cell(&mut self) -> Result<Next> {
        let p = self.pgc(self.dom, self.pgcn)?.clone();
        let c = self.cell;
        let cmd = p.cells.get((c as usize).wrapping_sub(1)).map_or(0, |x| x.command);
        if cmd != 0 {
            let one = p.cell_commands.get(cmd as usize - 1).copied().ok_or_else(|| format!("cell {c} names cell command {cmd}, which its PGC doesn't have"))?;
            if let Some(f) = vm::run(&mut self.regs, &[one], &mut self.steps)? {
                return self.follow(f);
            }
        }
        self.play_cell(c + 1)
    }

    /// A link or jump.
    fn follow(&mut self, f: Flow) -> Result<Next> {
        self.hop()?;
        match f {
            Flow::Link(l, hl) => {
                if hl != 0 {
                    self.regs.set_button(hl);
                }
                self.link(l)
            }
            Flow::Jump(j) => self.jump(j),
            _ => Ok(Next::Same),
        }
    }

    fn link(&mut self, l: Link) -> Result<Next> {
        let p = self.pgc(self.dom, self.pgcn)?.clone();
        let c = self.cell.max(1);
        let prog = p.programs.iter().rposition(|&f| f as u16 <= c).map_or(0, |i| i + 1);
        let prog_cell = |k: usize| p.programs.get(k.wrapping_sub(1)).map(|&f| f as u16);
        match l {
            Link::Sub(1) => self.play_cell(c),
            Link::Sub(2) => self.play_cell(c + 1),
            Link::Sub(3) => self.play_cell(c.saturating_sub(1).max(1)),
            Link::Sub(5) => self.play_cell(prog_cell(prog).unwrap_or(1)),
            Link::Sub(6) => match prog_cell(prog + 1) {
                Some(cell) => self.play_cell(cell),
                None => self.pgc_end(),
            },
            Link::Sub(7) => self.play_cell(prog_cell(prog.saturating_sub(1).max(1)).unwrap_or(1)),
            Link::Sub(9) => self.enter(self.dom, self.pgcn, 1, true),
            Link::Sub(10) => self.enter(self.dom, nonzero(p.next, "next")?, 1, true),
            Link::Sub(11) => self.enter(self.dom, nonzero(p.prev, "previous")?, 1, true),
            Link::Sub(12) => self.enter(self.dom, nonzero(p.up, "up")?, 1, true),
            Link::Sub(13) => self.post(),
            Link::Sub(RSM) => self.resume_now(),
            Link::Sub(s) => Err(format!("link subset code {s:#04x} is not one there is")),
            Link::Pgcn(n) => self.enter(self.dom, n, 1, true),
            Link::Pgn(n) => self.play_cell(prog_cell(n as usize).ok_or_else(|| format!("the disc's commands name program {n} of a PGC with {}", p.programs.len()))?),
            Link::Cn(n) => self.play_cell(n as u16),
            Link::Pttn(n) => {
                let Domain::Title(v) = self.dom else { return Err("a chapter link outside a title".into()) };
                let ttn = self.regs.sprm[sprm::VTS_TITLE] as u8;
                let (pgcn, pg) = self.vts_entry(v, ttn, n)?;
                let cell = self.pgc(self.dom, pgcn)?.programs.get((pg as usize).wrapping_sub(1)).copied().unwrap_or(1) as u16;
                self.enter(self.dom, pgcn, cell, pgcn != self.pgcn)
            }
        }
    }

    /// Title `tt` from chapter `ptt`.
    fn jump_tt(&mut self, tt: u32, ptt: u16) -> Result<Next> {
        let (vts, ttn, pgcn, pg) = self.title_entry(tt, ptt)?;
        self.regs.sprm[sprm::TITLE] = tt as u16;
        self.regs.sprm[sprm::VTS_TITLE] = ttn as u16;
        let cell = self.pgc(Domain::Title(vts), pgcn)?.programs.get((pg as usize).wrapping_sub(1)).copied().unwrap_or(1) as u16;
        self.enter(Domain::Title(vts), pgcn, cell, true)
    }

    fn jump(&mut self, j: Jump) -> Result<Next> {
        let vts = self.dom.vts();
        match j {
            Jump::Exit => Ok(Next::Stop),
            Jump::Tt(n) => self.jump_tt(n as u32, 1),
            Jump::VtsTt(ttn) | Jump::VtsPtt(ttn, _) => {
                let ptt = if let Jump::VtsPtt(_, p) = j { p } else { 1 };
                let tt = self.global_title(vts, ttn).ok_or_else(|| format!("title set {vts} has no title {ttn}"))?;
                self.jump_tt(tt, ptt)
            }
            Jump::FirstPlay | Jump::CallFirstPlay { .. } => {
                self.keep_resume(j);
                self.enter(Domain::FirstPlay, 0, 1, true)
            }
            Jump::VmgmMenu(m) | Jump::CallVmgmMenu { menu: m, .. } => {
                let p = self.vmgm_entry(m).ok_or_else(|| format!("the disc has no VMG menu of type {m}"))?;
                self.keep_resume(j);
                self.enter(Domain::Vmgm, p, 1, true)
            }
            Jump::VmgmPgcn(p) | Jump::CallVmgmPgcn { pgcn: p, .. } => {
                self.keep_resume(j);
                self.enter(Domain::Vmgm, p, 1, true)
            }
            Jump::VtsmMenu { vts: v, ttn, menu } => {
                let p = self.vtsm_entry(v, menu).ok_or_else(|| format!("title set {v} has no menu of type {menu}"))?;
                self.regs.sprm[sprm::VTS_TITLE] = ttn as u16;
                if let Some(tt) = self.global_title(v, ttn) {
                    self.regs.sprm[sprm::TITLE] = tt as u16;
                }
                self.enter(Domain::Vtsm(v), p, 1, true)
            }
            Jump::CallVtsmMenu { menu, .. } => {
                let p = self.vtsm_entry(vts, menu).ok_or_else(|| format!("title set {vts} has no menu of type {menu}"))?;
                self.keep_resume(j);
                self.enter(Domain::Vtsm(vts), p, 1, true)
            }
        }
    }

    /// A call from a title keeps where it was: the cell it names (rsm), else the cell and position playing.
    fn keep_resume(&mut self, j: Jump) {
        let rsm = match j {
            Jump::CallFirstPlay { rsm } | Jump::CallVmgmMenu { rsm, .. } | Jump::CallVtsmMenu { rsm, .. } | Jump::CallVmgmPgcn { rsm, .. } => rsm,
            _ => return,
        };
        if let Domain::Title(v) = self.dom {
            let r = &self.regs.sprm;
            self.resume = Some(Resume {
                vts: v,
                pgcn: self.pgcn,
                cell: if rsm != 0 { rsm as u16 } else { self.cell.max(1) },
                at: (rsm == 0).then_some(self.pos),
                regs: [r[4], r[5], r[6], r[7]],
            });
        }
    }

    /// Back to the resume point (Next::Same when there is none).
    fn resume_now(&mut self) -> Result<Next> {
        let Some(r) = self.resume.clone() else { return Ok(Next::Same) };
        self.regs.sprm[4..8].copy_from_slice(&r.regs);
        self.dom = Domain::Title(r.vts);
        self.pgcn = r.pgcn;
        self.pending = None;
        match self.play_cell(r.cell)? {
            Next::Play(mut p) => {
                p.at = r.at;
                Ok(Next::Play(p))
            }
            other => Ok(other),
        }
    }

    pub fn has_resume(&self) -> bool {
        self.resume.is_some()
    }

    /// A key pressed. None: it has nothing to act on here (no button, no such menu, no resume point).
    pub fn key(&mut self, k: Key) -> Result<Option<Next>> {
        if self.stopped {
            return Ok(None);
        }
        match k {
            Key::Up | Key::Down | Key::Left | Key::Right => {
                let cur = self.regs.button();
                let Some(b) = self.buttons.get((cur as usize).wrapping_sub(1)) else { return Ok(None) };
                let to = match k {
                    Key::Up => b.up,
                    Key::Down => b.down,
                    Key::Left => b.left,
                    _ => b.right,
                };
                if to == 0 || to as usize > self.buttons.len() {
                    return Ok(None);
                }
                self.select(to)
            }
            Key::Activate => {
                if self.buttons.is_empty() {
                    // a still with no buttons (one that waits for ever, at a title's end): activate goes on past it
                    if self.in_still() {
                        return self.still_over().map(Some);
                    }
                    return Ok(None);
                }
                self.activate().map(Some)
            }
            Key::TitleMenu => self.menu(2),
            Key::RootMenu => self.menu(3),
            Key::Resume => {
                if self.resume.is_none() {
                    return Ok(None);
                }
                self.event(|n| n.resume_now()).map(Some)
            }
        }
    }

    /// Goes to menu `id` (2 title, 3 root, 4 subpicture, 5 audio, 6 angle, 7 chapter): from a title it is a call
    /// (resume comes back to where it was). The root menu of a title set that has none is the title menu. None: the
    /// disc has no such menu.
    pub fn menu(&mut self, id: u8) -> Result<Option<Next>> {
        if self.stopped {
            return Ok(None);
        }
        let vts = match self.dom {
            Domain::Vtsm(v) | Domain::Title(v) => v,
            _ => self.dvd.vmg.titles.get((self.regs.sprm[sprm::TITLE] as usize).wrapping_sub(1)).map_or(0, |t| t.vts),
        };
        let call = matches!(self.dom, Domain::Title(_));
        let target = if id == 2 {
            self.vmgm_entry(2).map(|_| if call { Jump::CallVmgmMenu { menu: 2, rsm: 0 } } else { Jump::VmgmMenu(2) })
        } else if self.vtsm_entry(vts, id).is_some() {
            Some(if call { Jump::CallVtsmMenu { menu: id, rsm: 0 } } else { Jump::VtsmMenu { vts, ttn: self.regs.sprm[sprm::VTS_TITLE] as u8, menu: id } })
        } else if id == 3 && self.vmgm_entry(2).is_some() {
            Some(if call { Jump::CallVmgmMenu { menu: 2, rsm: 0 } } else { Jump::VmgmMenu(2) })
        } else {
            None
        };
        match target {
            Some(j) => self.event(|n| n.jump(j)).map(Some),
            None => Ok(None),
        }
    }

    /// Title `n` from its start (a host's title call): pre commands run, menus come after as its commands say.
    pub fn play_title(&mut self, n: u32) -> Result<Next> {
        self.stopped = false;
        self.error = None;
        self.event(|nav| nav.jump_tt(n, 1))
    }

    /// The NAV pack's highlight information for the picture shown (None: no buttons). New information picks the
    /// group for the shape shown, keeps the button register in range, and takes its forced select and forced action
    /// (an action's outcome comes back).
    pub fn set_hli(&mut self, h: Option<Hli>) -> Result<Option<Next>> {
        if self.hli == h {
            return Ok(None);
        }
        let fresh = match (&self.hli, &h) {
            (Some(a), Some(b)) => a.buttons != b.buttons || a.count != b.count || a.force_select != b.force_select || a.force_action != b.force_action,
            _ => true,
        };
        self.buttons = h.as_ref().map(|x| x.group(self.wide).to_vec()).unwrap_or_default();
        self.hli = h;
        if !fresh || self.buttons.is_empty() {
            return Ok(None);
        }
        self.activated = false;
        let n = self.buttons.len() as u8;
        if !(1..=n).contains(&self.regs.button()) {
            self.regs.set_button(1);
        }
        let (fs, fa) = self.hli.as_ref().map_or((0, 0), |h| (h.force_select, h.force_action));
        if (1..=n).contains(&fs) {
            self.regs.set_button(fs);
        }
        if (1..=n).contains(&fa) {
            self.regs.set_button(fa);
            return self.activate().map(Some);
        }
        Ok(None)
    }

    /// Selects button `b` (an auto-action button acts at once). None when it isn't one of the buttons shown.
    pub fn select(&mut self, b: u8) -> Result<Option<Next>> {
        let Some(btn) = self.buttons.get((b as usize).wrapping_sub(1)) else { return Ok(None) };
        let auto = btn.auto;
        self.regs.set_button(b);
        self.activated = false;
        if auto {
            return self.activate().map(Some);
        }
        Ok(Some(Next::Same))
    }

    /// The button under (x, y) in the picture's stored pixels, if any.
    pub fn button_at(&self, x: i32, y: i32) -> Option<u8> {
        self.buttons.iter().position(|b| x >= b.x1 as i32 && x <= b.x2 as i32 && y >= b.y1 as i32 && y <= b.y2 as i32).map(|i| i as u8 + 1)
    }

    /// Activates the selected button: its command runs.
    pub fn activate(&mut self) -> Result<Next> {
        let b = self.regs.button();
        let Some(cmd) = self.buttons.get((b as usize).wrapping_sub(1)).map(|x| x.command) else { return Ok(Next::Same) };
        self.activated = true;
        self.event(|n| match vm::run(&mut n.regs, &[cmd], &mut n.steps)? {
            Some(f) => n.follow(f),
            None => Ok(Next::Same),
        })
    }

    /// The highlight to draw: the selected button, in its selected or activated colours.
    pub fn highlight(&self) -> Option<Highlight> {
        self.hli.as_ref()?.highlight(&self.buttons, self.regs.button(), self.activated)
    }

    /// The navigation timer ran out (in a title, SPRM 9 counting down from SetNVTMR): its PGC.
    pub fn timer(&mut self) -> Result<Option<Next>> {
        let (Some(_), Domain::Title(_)) = (self.regs.timer_set, self.dom) else { return Ok(None) };
        if self.regs.timer_left() > 0 {
            return Ok(None);
        }
        self.regs.timer_set = None;
        self.regs.sprm[sprm::NV_TIMER] = 0;
        let pgcn = self.regs.sprm[sprm::NV_PGC];
        self.event(|n| n.enter(n.dom, pgcn, 1, true)).map(Some)
    }

    /// The machine's state as JSON (rp_stats' "nav").
    pub fn json(&self) -> String {
        use crate::json_str as q;
        let g: Vec<String> = (0..16).map(|i| self.regs.gpr(i).to_string()).collect();
        let s: Vec<String> = (0..24).map(|i| if i == sprm::NV_TIMER { self.regs.timer_left() } else { self.regs.sprm[i] }.to_string()).collect();
        format!(
            "{{\"domain\":{},\"titleset\":{},\"pgc\":{},\"cell\":{},\"title\":{},\"chapter\":{},\"audio\":{},\"subpicture\":{},\"button\":{},\"buttons\":{},\"activated\":{},\"still\":{},\"resume\":{},\"stopped\":{},\"error\":{},\"gprm\":[{}],\"sprm\":[{}]}}",
            q(self.dom.name()),
            self.dom.vts(),
            self.pgcn,
            self.cell,
            self.regs.sprm[sprm::TITLE],
            self.regs.sprm[sprm::CHAPTER],
            self.regs.sprm[sprm::AUDIO],
            self.regs.sprm[sprm::SUBPICTURE],
            if self.buttons.is_empty() { 0 } else { self.regs.button() },
            self.buttons.len(),
            self.activated,
            self.pending.is_some(),
            self.resume.is_some(),
            self.stopped,
            self.error.as_deref().map_or("null".into(), q),
            g.join(","),
            s.join(",")
        )
    }
}

fn nonzero(v: u16, what: &str) -> Result<u16> {
    if v == 0 { Err(format!("a link to the {what} PGC of a PGC that has none")) } else { Ok(v) }
}
