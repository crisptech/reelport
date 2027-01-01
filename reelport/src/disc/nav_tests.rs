//! Navigation tests: a disc made here with a first-play chain, a VMG title menu, a title set's root and chapter menus
//! and three titles whose commands call menus, keep resume points, hold stills and (title 3) loop; the machine is driven
//! through them as a player would (parts end, stills run out, keys, NAV packs' buttons). Then a mutation loop: discs
//! whose every command list, still and link is random or damaged, NAV packs damaged, and random events, with a
//! planted panic as its control.

use super::dvd::Dvd;
use super::ifo::build::{menu_table, vmg_bytes, vts_more_bytes, with_menus, MenuPgc, PgcMore, PgcSpec};
use super::nav::{Domain, Key, Nav, Next, Part};
use super::pci::{self, Button, Highlight, Hli, Scheme};
use super::tests::{file, udf_image, Content, FileSpec, UdfSpec};
use super::vm::sprm;
use super::{Disc, Options};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

type Cmd = [u8; 8];

const G1_IS_0: Cmd = [0x71, 0, 0, 1, 0, 0, 0, 0];
const TO_VMGM_PGC1: Cmd = [0x30, 0x06, 0, 1, 0, 0xC0, 0, 0];
const LINK_TOP: Cmd = [0x20, 0x01, 0, 0, 0, 0, 0, 0x09];
const RESUME: Cmd = [0x20, 0x01, 0, 0, 0, 0, 0, 0x10];
const CALL_CHAPTER_MENU_RSM1: Cmd = [0x30, 0x08, 0, 0, 1, 0x87, 0, 0];
const CALL_VMGM_PGC1_RSM1: Cmd = [0x30, 0x08, 0, 1, 1, 0xC0, 0, 0];
const TO_CHAPTER_MENU: Cmd = [0x30, 0x06, 0, 1, 1, 0x87, 0, 0];
const G15_IS_2_LINK_TAIL: Cmd = [0x71, 0x01, 0, 0x0F, 0, 2, 0, 0x0D];
const IF_G15_IS_2_GOTO_3: Cmd = [0x00, 0xA1, 0, 0x0F, 0, 2, 0, 3];
const AUDIO_IS_1: Cmd = [0x51, 0, 0, 0x81, 0, 0, 0, 0];
const G2_IS_7: Cmd = [0x71, 0, 0, 2, 0, 7, 0, 0];
const GOTO_1: Cmd = [0x00, 0x01, 0, 0, 0, 0, 0, 1];
const NOP: Cmd = [0; 8];

const fn jump_tt(n: u8) -> Cmd {
    [0x30, 0x02, 0, 0, 0, n, 0, 0]
}

/// JumpVTS_PTT: title 1 of the set, chapter `n`.
const fn chapter(n: u8) -> Cmd {
    [0x30, 0x05, 0, n, 0, 1, 0, 0]
}

#[derive(Clone)]
struct Made {
    files: Vec<FileSpec>,
}

/// Where the disc's command lists, stills and links come from: as written, or (the mutation loop) random.
struct Gen<'a>(Option<&'a mut Rng>);

impl Gen<'_> {
    fn list(&mut self, base: &[Cmd]) -> Vec<Cmd> {
        let Some(r) = self.0.as_deref_mut() else { return base.to_vec() };
        match r.below(4) {
            0 => base.to_vec(),
            1 => base.iter().map(|c| bent(*c, r)).collect(),
            _ => (0..r.below(6)).map(|_| random_cmd(r)).collect(),
        }
    }
    fn small(&mut self, base: u8, max: u64) -> u8 {
        match self.0.as_deref_mut() {
            Some(r) => if r.below(3) == 0 { r.below(max) as u8 } else { base },
            None => base,
        }
    }
    fn still(&mut self, base: u8) -> u8 {
        match self.0.as_deref_mut() {
            Some(r) => if r.below(3) == 0 { [0, 1, 3, 255, r.next() as u8][r.below(5) as usize] } else { base },
            None => base,
        }
    }
    fn category(&mut self, base: u8) -> u8 {
        match self.0.as_deref_mut() {
            Some(r) => if r.below(4) == 0 { r.next() as u8 } else { base },
            None => base,
        }
    }
}

fn spec(cells: &[(u32, u32, u32)], pre: Vec<Cmd>, audio: Vec<u8>) -> PgcSpec {
    PgcSpec { cells: cells.to_vec(), pre, audio, subs: vec![[0, 0, 0, 0]] }
}

/// The disc. VMG: first play `g1 = 0; JumpSS VMGM PGC 1`; VMGM PGC 1 the title menu, one moving cell, whose post
/// commands either (g15 = 2, set by its second button) take sound stream 1 and jump to title 1, or loop the menu.
/// Title set 1's menus: PGC 1 the chapter menu (one cell, an endless still), PGC 2 the root menu (looping). Titles:
/// 1 = three chapters (cells of 10 s), its post calls the chapter menu with resume cell 1; 2 = two cells, the first
/// with a 3 s still and a cell command (g2 = 7), its post calls VMGM PGC 1 with resume cell 1; 3 = a pre command that
/// links to the top of its own PGC for ever (`title3_pre` replaces it, for the control).
fn disc_with(g: &mut Gen, title3_pre: Option<Cmd>) -> Made {
    let vmgm = menu_table(
        &[MenuPgc {
            category: g.category(0x82),
            pgc: spec(&[(0, 9, 10)], g.list(&[]), vec![]),
            more: PgcMore { post: g.list(&[IF_G15_IS_2_GOTO_3, LINK_TOP, AUDIO_IS_1, jump_tt(1)]), still: g.still(0), ..Default::default() },
        }],
        0x80,
    );
    let vmg = with_menus(vmg_bytes(&[(1, 1, 3), (1, 2, 2), (1, 3, 1)], &g.list(&[G1_IS_0, TO_VMGM_PGC1])), false, &vmgm);
    let vtsm = menu_table(
        &[
            MenuPgc {
                category: g.category(0x87),
                pgc: spec(&[(0, 9, 10)], g.list(&[]), vec![]),
                more: PgcMore { cell_still: vec![g.still(255)], post: g.list(&[]), next: g.small(0, 4) as u16, ..Default::default() },
            },
            MenuPgc {
                category: g.category(0x83),
                pgc: spec(&[(10, 19, 10)], g.list(&[]), vec![]),
                more: PgcMore { post: g.list(&[LINK_TOP]), up: g.small(0, 4) as u16, ..Default::default() },
            },
        ],
        0x88,
    );
    let t1 = spec(&[(0, 9, 10), (10, 19, 10), (20, 29, 10)], g.list(&[]), vec![0, 1]);
    let m1 = PgcMore { post: g.list(&[CALL_CHAPTER_MENU_RSM1]), cell_still: vec![g.still(0); 3], ..Default::default() };
    let t2 = spec(&[(30, 39, 5), (40, 49, 5)], g.list(&[]), vec![0]);
    let m2 = PgcMore {
        post: g.list(&[CALL_VMGM_PGC1_RSM1]),
        cell_still: vec![g.still(3), g.still(0)],
        cell_command: vec![g.small(1, 4), g.small(0, 4)],
        cell_commands: g.list(&[G2_IS_7]),
        prev: g.small(0, 5) as u16,
        ..Default::default()
    };
    let t3 = spec(&[(50, 59, 5)], g.list(&[title3_pre.unwrap_or(LINK_TOP)]), vec![0]);
    let m3 = PgcMore { next: g.small(0, 5) as u16, ..Default::default() };
    let vts = vts_more_bytes(&[t1, t2, t3], &[m1, m2, m3], false, false, &[(0, "en"), (4, "fr")], &["en"], &[vec![], vec![], vec![]]);
    let vts = with_menus(vts, true, &vtsm);
    let bytes = |v: Vec<u8>| Content::Bytes(v.into());
    Made {
        files: vec![
            file("VIDEO_TS/VIDEO_TS.IFO", bytes(vmg.clone())),
            file("VIDEO_TS/VIDEO_TS.BUP", bytes(vmg)),
            file("VIDEO_TS/VIDEO_TS.VOB", Content::Pattern(10 * 2048, 1)),
            file("VIDEO_TS/VTS_01_0.IFO", bytes(vts.clone())),
            file("VIDEO_TS/VTS_01_0.BUP", bytes(vts)),
            file("VIDEO_TS/VTS_01_0.VOB", Content::Pattern(20 * 2048, 2)),
            file("VIDEO_TS/VTS_01_1.VOB", Content::Pattern(60 * 2048, 3)),
        ],
    }
}

fn disc() -> Made {
    disc_with(&mut Gen(None), None)
}

fn open(m: &Made) -> Result<Arc<Dvd>, String> {
    let img = udf_image(&UdfSpec::new(0x0102, m.files.clone())).0;
    let d = Disc::from_source(Box::new(img), &Options::default())?;
    Ok(Arc::new(Dvd::from_disc(Arc::new(d), Path::new("menus.iso"))?))
}

fn button(x1: u16, y1: u16, up: u8, down: u8, command: Cmd) -> Button {
    Button { x1, y1, x2: x1 + 99, y2: y1 + 29, scheme: 1, auto: false, up, down, left: 0, right: 0, command }
}

/// Highlight information with `bs` in one 4:3 group: scheme 1 selected = palette colour 4 on pattern pixels at
/// contrast 15, activated = colour 5.
fn hli(bs: &[Button], force_select: u8, force_action: u8) -> Hli {
    let mut buttons = bs.to_vec();
    buttons.resize(36, Button::default());
    let sc = Scheme { colour: [[0, 4, 0, 0], [0, 5, 0, 0]], alpha: [[0, 15, 0, 0], [0, 15, 0, 0]] };
    Hli { status: 1, groups: 1, count: bs.len() as u8, force_select, force_action, schemes: [sc; 3], buttons, ..Default::default() }
}

/// The title menu's five buttons, one above the other: title 1; "french" (g15 = 2, then the post commands); the chapter
/// menu; resume; title 3.
fn title_menu() -> Hli {
    let cmds = [jump_tt(1), G15_IS_2_LINK_TAIL, TO_CHAPTER_MENU, RESUME, jump_tt(3)];
    let bs: Vec<Button> = cmds.iter().enumerate().map(|(i, c)| button(100, 50 + 40 * i as u16, i as u8, if i < 4 { i as u8 + 2 } else { 0 }, *c)).collect();
    hli(&bs, 0, 0)
}

/// The chapter menu's three buttons: chapter 2; resume; the title menu.
fn chapter_menu() -> Hli {
    hli(&[button(100, 50, 0, 2, chapter(2)), button(100, 90, 1, 3, RESUME), button(100, 130, 2, 0, TO_VMGM_PGC1)], 0, 0)
}

fn play(r: Result<Next, String>) -> Part {
    match r {
        Ok(Next::Play(p)) => p,
        other => panic!("expected a part to play, got {other:?}"),
    }
}

fn some_play(r: Result<Option<Next>, String>) -> Part {
    play(r.map(|n| n.expect("the key did something")))
}

fn part(dom: Domain, pgcn: u16, first: u16, last: u16, title: Option<u32>, at: Option<f64>, audio: Option<u8>) -> Part {
    Part { dom, pgcn, first, last, title, at, audio, subpicture: None }
}

#[test]
fn first_play_leads_to_the_title_menu_whose_buttons_go_where_their_commands_say() {
    let mut n = Nav::new(open(&disc()).unwrap());
    // first play: g1 = 0, then VMGM PGC 1 (the title menu), which loops when its cell ends
    let menu = part(Domain::Vmgm, 1, 1, 1, None, None, None);
    assert_eq!(play(n.start()), menu);
    assert_eq!(play(n.ended()), menu);
    assert_eq!(n.set_hli(Some(title_menu())), Ok(None));
    assert_eq!((n.buttons.len(), n.regs.button()), (5, 1));
    // down: button 2, its highlight in the selected colours; a point on button 4's rectangle is button 4
    assert_eq!(n.key(Key::Down), Ok(Some(Next::Same)));
    assert_eq!(n.regs.button(), 2);
    assert_eq!(n.highlight(), Some(Highlight { rect: [100, 90, 199, 119], colour: [0, 4, 0, 0], alpha: [0, 15, 0, 0] }));
    assert_eq!((n.button_at(150, 175), n.button_at(10, 10)), (Some(4), None));
    assert_eq!(n.key(Key::Up), Ok(Some(Next::Same)));
    assert_eq!(n.key(Key::Up), Ok(None), "button 1 has nothing above it");
    assert_eq!(n.key(Key::Down), Ok(Some(Next::Same)));
    // "french": g15 = 2 and the post commands: sound stream 1, title 1
    let t1 = play(n.key(Key::Activate).map(|x| x.unwrap()));
    assert_eq!(t1, part(Domain::Title(1), 1, 1, 3, Some(1), None, Some(1)));
    assert_eq!((n.regs.gpr(15), n.regs.sprm[sprm::AUDIO], n.regs.sprm[sprm::TITLE], n.regs.sprm[sprm::CHAPTER]), (2, 1, 1, 1));
    assert!(n.buttons.is_empty() && n.highlight().is_none(), "a title has no buttons");
    // 12.5 s in, chapter 2: the root menu key calls the title set's root menu and keeps the place
    n.pos = 12.5;
    n.at_cell(2);
    assert_eq!(n.regs.sprm[sprm::CHAPTER], 2);
    assert_eq!(some_play(n.key(Key::RootMenu)), part(Domain::Vtsm(1), 2, 1, 1, None, None, None));
    assert!(n.has_resume());
    assert_eq!(play(n.ended()), part(Domain::Vtsm(1), 2, 1, 1, None, None, None), "the root menu loops");
    // resume: back to cell 2 at 12.5 s, as the title (its chapters and seeks)
    assert_eq!(some_play(n.key(Key::Resume)), part(Domain::Title(1), 1, 2, 3, Some(1), Some(12.5), Some(1)));
    // the title ends: its post commands call the chapter menu (resume cell 1), an endless still
    assert_eq!(play(n.ended()), part(Domain::Vtsm(1), 1, 1, 1, None, None, None));
    assert_eq!(n.ended(), Ok(Next::Still(None)));
    assert!(n.in_still());
    n.set_hli(Some(chapter_menu())).unwrap();
    assert_eq!(n.regs.button(), 2, "the button register stays when it is in range");
    // resume (button 2) goes to cell 1, the call's resume cell, from its start
    assert_eq!(some_play(n.key(Key::Activate)), part(Domain::Title(1), 1, 1, 3, Some(1), None, Some(1)));
    // the title menu key from a title calls the VMG's title menu
    assert_eq!(some_play(n.key(Key::TitleMenu)), part(Domain::Vmgm, 1, 1, 1, None, None, None));
    n.set_hli(Some(title_menu())).unwrap();
    // the chapter menu button (3), then its chapter 2 button
    n.select(3).unwrap();
    assert_eq!(some_play(n.key(Key::Activate)), part(Domain::Vtsm(1), 1, 1, 1, None, None, None));
    n.set_hli(Some(chapter_menu())).unwrap();
    n.select(1).unwrap();
    assert_eq!(some_play(n.key(Key::Activate)), part(Domain::Title(1), 1, 2, 3, Some(1), None, Some(1)));
    assert_eq!(n.regs.sprm[sprm::CHAPTER], 2);
    // menus the disc doesn't have do nothing
    assert_eq!(n.menu(5), Ok(None));
    assert!(n.json().contains("\"domain\":\"title\",\"titleset\":1,\"pgc\":1,\"cell\":2,\"title\":1,\"chapter\":2,\"audio\":1"), "{}", n.json());
}

#[test]
fn a_cell_still_runs_its_time_then_its_cell_command_and_the_post_call_keeps_a_resume_cell() {
    let mut n = Nav::new(open(&disc()).unwrap());
    n.start().unwrap();
    n.regs.sprm[sprm::AUDIO] = 1;
    // title 2: its first cell alone (it holds a still); sound stream 1 isn't in it, so the first one there is taken
    assert_eq!(play(n.play_title(2)), part(Domain::Title(1), 2, 1, 1, None, None, Some(0)));
    assert_eq!(n.regs.sprm[sprm::AUDIO], 0);
    assert_eq!(n.ended(), Ok(Next::Still(Some(3.0))));
    assert!(n.in_still());
    // with no buttons, activate goes on past a still as its running out does: cell command 1 (g2 = 7), then cell 2
    // to the PGC's end, played as the title
    assert_eq!(some_play(n.key(Key::Activate)), part(Domain::Title(1), 2, 2, 2, Some(2), None, Some(0)));
    assert_eq!(n.key(Key::Activate), Ok(None), "no still and no buttons: nothing to do");
    assert_eq!((n.regs.gpr(2), n.in_still()), (7, false));
    // the post commands call VMGM PGC 1 with resume cell 1; resume plays cell 1 from its start
    assert_eq!(play(n.ended()), part(Domain::Vmgm, 1, 1, 1, None, None, None));
    assert_eq!(some_play(n.key(Key::Resume)), part(Domain::Title(1), 2, 1, 1, None, None, Some(0)));
    assert_eq!((n.regs.sprm[sprm::TITLE], n.regs.sprm[sprm::VTS_TITLE]), (2, 2));
}

#[test]
fn a_link_loop_ends_as_an_error_and_the_machine_stops() {
    // the control: title 3's pre command a jump to title 1 instead of the loop plays title 1
    let mut c = Nav::new(open(&disc_with(&mut Gen(None), Some(jump_tt(1)))).unwrap());
    c.start().unwrap();
    assert_eq!(play(c.play_title(3)).dom, Domain::Title(1));
    let mut n = Nav::new(open(&disc()).unwrap());
    n.start().unwrap();
    let t0 = Instant::now();
    let e = n.play_title(3).unwrap_err();
    assert!(e.contains("(a loop)"), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(1), "the loop took {:?}", t0.elapsed());
    assert!(n.stopped && n.error.as_deref() == Some(e.as_str()));
    assert_eq!(n.key(Key::Down), Ok(None));
    assert_eq!(n.ended(), Ok(Next::Stop));
    assert!(n.json().contains("\"stopped\":true,\"error\":\"the disc"), "{}", n.json());
    // a button whose command goes to itself for ever: an error too; a title played again starts over
    play(n.play_title(1));
    play(n.key(Key::TitleMenu).map(|x| x.unwrap()));
    n.set_hli(Some(hli(&[button(0, 0, 0, 0, GOTO_1)], 0, 0))).unwrap();
    let e = n.key(Key::Activate).unwrap_err();
    assert!(e.contains("ran 10000 times without showing a picture (a loop)"), "{e}");
}

#[test]
fn forced_selection_forced_action_and_auto_action_buttons() {
    let mut n = Nav::new(open(&disc()).unwrap());
    n.start().unwrap();
    // forced select: button 3
    let mut h = title_menu();
    h.force_select = 3;
    assert_eq!(n.set_hli(Some(h.clone())), Ok(None));
    assert_eq!(n.regs.button(), 3);
    // the same information again (the next VOBU) changes nothing, even after a key
    n.select(1).unwrap();
    assert_eq!(n.set_hli(Some(h)), Ok(None));
    assert_eq!(n.regs.button(), 1);
    // a button that does nothing when activated shows the activated colours
    n.set_hli(Some(hli(&[button(0, 0, 0, 0, NOP), button(0, 40, 0, 0, NOP)], 0, 0))).unwrap();
    assert_eq!(n.activate(), Ok(Next::Same));
    assert_eq!(n.highlight().unwrap().colour, [0, 5, 0, 0]);
    n.select(2).unwrap();
    assert_eq!(n.highlight().unwrap().colour, [0, 4, 0, 0], "selecting again shows the selected colours");
    // forced action: button 1 (title 1) acts as the information arrives
    let mut f = title_menu();
    f.force_action = 1;
    assert_eq!(some_play(n.set_hli(Some(f))).dom, Domain::Title(1));
    // an auto-action button acts as soon as it is selected
    play(n.key(Key::TitleMenu).map(|x| x.unwrap()));
    let mut a = title_menu();
    a.buttons[1].auto = true;
    n.set_hli(Some(a)).unwrap();
    n.select(1).unwrap();
    assert_eq!(some_play(n.key(Key::Down)).dom, Domain::Title(1));
    // buttons read from a NAV pack select and act the same way
    play(n.key(Key::TitleMenu).map(|x| x.unwrap()));
    let pack = pci::build::nav_pack(0, 3003, Some(&title_menu().buttons[..5]), 4);
    n.set_hli(pci::parse(&pack).unwrap().hli).unwrap();
    assert_eq!((n.buttons.len(), n.regs.button()), (5, 4));
}

// ---- the mutation loop -------------------------------------------------------------------------------------------
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Commands of every kind, to bend.
const KINDS: [Cmd; 22] = [
    G1_IS_0,
    TO_VMGM_PGC1,
    LINK_TOP,
    RESUME,
    CALL_CHAPTER_MENU_RSM1,
    CALL_VMGM_PGC1_RSM1,
    TO_CHAPTER_MENU,
    G15_IS_2_LINK_TAIL,
    IF_G15_IS_2_GOTO_3,
    AUDIO_IS_1,
    G2_IS_7,
    GOTO_1,
    jump_tt(2),
    chapter(3),
    [0x30, 0x08, 0, 0, 0, 0x42, 0, 0],
    [0x20, 0x07, 0, 0, 0, 0, 0x0C, 2],
    [0x20, 0x05, 0, 0, 0, 0, 0, 3],
    [0x56, 0, 0, 0, 0x0C, 0, 0, 0],
    [0x93, 0xA2, 0, 1, 0, 1, 0x08, 2],
    [0xA1, 0xA2, 5, 2, 0, 2, 0, 9],
    [0xB1, 0x22, 0, 4, 2, 3, 0, 9],
    [0x30, 0x01, 0, 0, 0, 0, 0, 0],
];

/// A command with some of its octets changed (small values, so it still names registers, PGCs and titles there are).
fn bent(mut c: Cmd, r: &mut Rng) -> Cmd {
    for _ in 0..1 + r.below(3) {
        let i = r.below(8) as usize;
        c[i] = if r.below(2) == 0 { r.below(8) as u8 } else { r.next() as u8 };
    }
    c
}

fn random_cmd(r: &mut Rng) -> Cmd {
    if r.below(3) == 0 {
        r.next().to_be_bytes()
    } else {
        let c = KINDS[r.below(KINDS.len() as u64) as usize];
        if r.below(2) == 0 { c } else { bent(c, r) }
    }
}

/// A NAV pack with the title menu's buttons, damaged: octets of its PCI changed, its count and forced buttons random.
fn damaged_pack(r: &mut Rng) -> Vec<u8> {
    let bs: Vec<Button> = title_menu().buttons[..5].iter().map(|b| Button { command: random_cmd(r), auto: r.below(8) == 0, ..b.clone() }).collect();
    let mut s = pci::build::nav_pack(0, 3003, Some(&bs), r.below(8) as u8);
    for _ in 0..r.below(24) {
        let i = 0x2D + r.below(0x3D3) as usize;
        s[i] = r.next() as u8;
    }
    if r.below(4) == 0 {
        s[0x2D + 0x71] = r.next() as u8;
        s[0x2D + 0x75] = r.below(8) as u8;
    }
    s
}

#[derive(Default, Debug, Clone, Copy)]
struct Tally {
    events: usize,
    errors: usize,
    loops: usize,
    parts: usize,
}

const KEYS: [Key; 8] = [Key::Up, Key::Down, Key::Left, Key::Right, Key::Activate, Key::TitleMenu, Key::RootMenu, Key::Resume];

/// Opens a random disc and drives its machine with 60 random events.
fn run_case(m: Made, seed: u64, plant: bool) -> Result<Tally, String> {
    if plant {
        panic!("planted");
    }
    let mut r = Rng(seed | 1);
    let mut n = Nav::new(open(&m)?);
    let mut t = Tally::default();
    let count = |res: Result<Option<Next>, String>, t: &mut Tally| {
        t.events += 1;
        match res {
            Ok(Some(Next::Play(_))) => t.parts += 1,
            Ok(_) => {}
            Err(e) => {
                t.errors += 1;
                if e.contains("(a loop)") {
                    t.loops += 1;
                }
            }
        }
    };
    count(n.start().map(Some), &mut t);
    for _ in 0..60 {
        let res = match r.below(11) {
            0 | 1 => n.ended().map(Some),
            2 => n.still_over().map(Some),
            3 => n.key(KEYS[r.below(8) as usize]),
            4 => n.menu(r.below(9) as u8),
            5 => n.play_title(r.below(5) as u32).map(Some),
            6 => n.set_hli(pci::parse(&damaged_pack(&mut r)).and_then(|p| p.hli)),
            7 => {
                n.pos = r.below(100) as f64;
                n.at_cell(r.below(5) as u16);
                n.timer()
            }
            8 => n.select(r.below(40) as u8),
            9 => {
                n.wide = r.below(2) == 0;
                let _ = (n.button_at(r.below(800) as i32, r.below(600) as i32), n.highlight());
                n.activate().map(Some)
            }
            _ => n.set_hli(None),
        };
        count(res, &mut t);
        let _ = n.json();
    }
    Ok(t)
}

#[derive(Default, Debug)]
struct Loop {
    tally: Tally,
    unopened: usize,
    panics: usize,
    hangs: usize,
    slowest: Duration,
}

fn nav_loop(cases: usize, plant: bool, seed: u64) -> Loop {
    let limit = Duration::from_secs(10);
    type Outcome = std::thread::Result<Result<Tally, String>>;
    let spawn = || {
        let (jobs_tx, jobs_rx) = mpsc::channel::<(Made, u64)>();
        let (done_tx, done_rx) = mpsc::channel::<Outcome>();
        std::thread::spawn(move || {
            for (m, s) in jobs_rx {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_case(m, s, plant)));
                if done_tx.send(r).is_err() {
                    break;
                }
            }
        });
        (jobs_tx, done_rx)
    };
    let (mut jobs, mut results) = spawn();
    let mut rng = Rng(seed);
    let mut out = Loop::default();
    for _ in 0..cases {
        let m = disc_with(&mut Gen(Some(&mut rng)), None);
        let t0 = Instant::now();
        jobs.send((m, rng.next())).unwrap();
        match results.recv_timeout(limit) {
            Ok(Ok(Ok(t))) => {
                out.tally.events += t.events;
                out.tally.errors += t.errors;
                out.tally.loops += t.loops;
                out.tally.parts += t.parts;
            }
            Ok(Ok(Err(_))) => out.unopened += 1,
            Ok(Err(_)) => out.panics += 1,
            Err(_) => {
                out.hangs += 1;
                (jobs, results) = spawn();
            }
        }
        out.slowest = out.slowest.max(t0.elapsed());
    }
    out
}

/// Random and damaged command lists, stills, links and NAV packs, driven by random events, never panic or hang, and
/// memory stays put; the control first: a planted panic in the case must be counted every time.
#[test]
fn nav_mutation_loop_never_panics_or_hangs() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let planted = nav_loop(8, true, 7);
    let before = crate::mutate::peak_private_mb();
    let t0 = Instant::now();
    let cases = 20_000;
    let r = nav_loop(cases, false, 0x14d0_0000_0001);
    std::panic::set_hook(hook);
    let after = crate::mutate::peak_private_mb();
    println!(
        "nav mutation loop: {cases} discs in {:.1} s (slowest {:.0} ms), {} not opened: {} events, {} parts played, {} errors ({} loops), {} panics, {} hangs; peak private memory {before:.0} MB before, {after:.0} MB after; control: {} of 8 planted panics caught",
        t0.elapsed().as_secs_f64(),
        r.slowest.as_secs_f64() * 1000.0,
        r.unopened,
        r.tally.events,
        r.tally.parts,
        r.tally.errors,
        r.tally.loops,
        r.panics,
        r.hangs,
        planted.panics
    );
    assert_eq!(planted.panics, 8, "the control: {planted:?}");
    assert_eq!((r.panics, r.hangs), (0, 0), "{r:?}");
    assert!(r.tally.parts > cases && r.tally.loops > 0, "the loop reaches parts and loops: {r:?}");
    assert!(after - before < 1000.0, "memory grew by {:.0} MB", after - before);
}
