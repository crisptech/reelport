//! A DVD opened as a whole, played by its navigation (disc::nav): the machine decides each part (a run of a PGC's
//! cells, or a title), the session loads it in the same window, and a thread of its own watches it play: the cell
//! and chapter the position is in, the buttons of the NAV pack for the picture shown (drawn as the highlight over the
//! menu's subpicture), the part's end, stills and the navigation timer. The host's keys (rp_dvd_key, rp_dvd_point,
//! rp_dvd_menu) go to the machine on the host's thread.

use super::*;
use crate::disc::dvd::{self, Dvd};
use crate::disc::nav::{Key, Nav, Next, Part};
use crate::disc::pci::{Hli, Pci};
use crate::subs::picture::{Packets, Pictures};
use std::sync::Weak;

/// Parts in a row that end without showing a picture before the navigation gives up (a loop of empty cells).
const EMPTY_PARTS: u32 = 20;
/// How often the thread looks at the part playing.
const TICK: Duration = Duration::from_millis(10);
/// NAV packs read per part at most (a part's VOBUs, from its address map).
const MAX_PACKS: usize = 20_000;

/// Whether a path opens a disc's navigation: a DVD named as a whole (no title, no part).
pub(super) fn navigable(p: &Path) -> bool {
    !dvd::is_title(p) && dvd::is_disc(p)
}

/// A menu's subpicture packets, the PGC's palette and the picture's stored size.
type MenuSpu = (Packets, [[u8; 3]; 16], (u32, u32));

/// What the thread knows of the part playing.
#[derive(Default)]
struct Cur {
    /// The part asked for and the path it plays (loaded, not yet seen playing until `shared` is set).
    part: Option<Part>,
    path: PathBuf,
    shared: Option<Weak<Shared>>,
    /// Each VOBU's start (seconds in the stream) and its highlight information as it applies there.
    packs: Vec<(f64, Option<Hli>)>,
    /// Each cell's start (seconds in the stream) and its number in its PGC.
    cells: Vec<(f64, u16)>,
    /// A menu's subpicture packets and the colours they and the highlights pick from.
    spu: Option<MenuSpu>,
    /// The highlight last drawn (None: none drawn yet).
    drawn: Option<Option<crate::disc::pci::Highlight>>,
    ended: bool,
    /// Where the part starts in its stream, and whether the position has got there (before, it may still read 0).
    from: f64,
    settled: bool,
    /// A still: until when (None: until a key).
    still: Option<Option<Instant>>,
    empty: u32,
}

pub(super) struct DvdNav {
    pub disc: PathBuf,
    pub dvd: Arc<Dvd>,
    pub nav: Mutex<Nav>,
    cur: Mutex<Cur>,
    session: Weak<Session>,
    stop: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    epoch: Instant,
    /// Each stream's start (90 kHz) and its cells' starts, by path (worked out once).
    starts: Mutex<HashMap<PathBuf, (i64, Vec<f64>)>>,
}

fn code_of(e: &str) -> i32 {
    crate::net::code_of(e).unwrap_or(if e.contains(dvd::PROTECTED) { RP_E_PROTECTED } else { RP_E_IO })
}

impl DvdNav {
    /// The disc at `path` opened and its navigation started: what the first part is (as a Start for the session).
    pub(super) fn begin(path: &Path, flags: u32) -> Result<(Nav, Start), (i32, String)> {
        let d = dvd::dvd_of(path).map_err(|e| (code_of(&e), e))?;
        let mut nav = Nav::new(d.clone());
        let next = nav.start().map_err(|e| (RP_E_IO, e))?;
        let Next::Play(part) = next else { return Err((RP_E_IO, "the disc's first-play commands play nothing".into())) };
        let disc = dvd::split(path).0;
        let start = Self::start_of(&d, &disc, &mut HashMap::new(), &part, flags, &mut nav).map_err(|e| (code_of(&e), e))?;
        Ok((nav, start))
    }

    /// Starts the thread for a session whose first part is loading.
    pub(super) fn run(session: &Arc<Session>, nav: Nav, start: &Start) -> Arc<DvdNav> {
        let d = Arc::new(DvdNav {
            disc: dvd::split(&start.path).0,
            dvd: nav.dvd.clone(),
            cur: Mutex::new(Cur { part: nav.part.clone(), path: start.path.clone(), ..Default::default() }),
            nav: Mutex::new(nav),
            session: Arc::downgrade(session),
            stop: AtomicBool::new(false),
            thread: Mutex::new(None),
            epoch: Instant::now(),
            starts: Mutex::new(HashMap::new()),
        });
        session.win.nav_shown.store(false, Ordering::Release);
        session.win.nav_hold.store(true, Ordering::Release);
        let me = d.clone();
        *d.thread.lock().unwrap_or_else(|e| e.into_inner()) = spawn("reelport-dvd-nav", Box::new(move || me.watch()));
        d
    }

    pub(super) fn end(&self) {
        self.stop.store(true, Ordering::Release);
        let t = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = t {
            if t.thread().id() != std::thread::current().id() {
                let _ = t.join();
            }
        }
    }

    fn lock_nav(&self) -> MutexGuard<'_, Nav> {
        self.nav.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_cur(&self) -> MutexGuard<'_, Cur> {
        self.cur.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The stream's start (90 kHz) and its cells' starts (seconds) for the path a part plays.
    fn starts_of(d: &Arc<Dvd>, cache: &mut HashMap<PathBuf, (i64, Vec<f64>)>, path: &Path) -> Result<(i64, Vec<f64>), String> {
        if let Some(v) = cache.get(path) {
            return Ok(v.clone());
        }
        let _ = d;
        let mut f = crate::net::open(path).map_err(|e| e.to_string())?;
        let t0 = crate::mpeg::read(&mut f)?.programs.first().map_or(0, |p| p.t0);
        let mut r = dvd::open_reader(path)?;
        let v = (t0, r.cell_starts(t0));
        cache.insert(path.to_path_buf(), v.clone());
        Ok(v)
    }

    /// The Start a part plays from: its path (the title's when it is a title), where in it to start, its sound track.
    fn start_of(d: &Arc<Dvd>, disc: &Path, cache: &mut HashMap<PathBuf, (i64, Vec<f64>)>, part: &Part, flags: u32, nav: &mut Nav) -> Result<Start, String> {
        let path = match part.title {
            Some(n) => dvd::title_path(disc, n),
            None => dvd::part_path(disc, &dvd::PartSpec { dom: part.dom, pgcn: part.pgcn, first: part.first, last: part.last }),
        };
        // a title from a cell after its first: that cell's start in the title's stream
        let at = match (part.at, part.title) {
            (Some(a), _) => a,
            (None, Some(_)) if part.first > 1 => {
                let (_, starts) = Self::starts_of(d, cache, &path)?;
                let t = dvd::open_reader(&path)?;
                t.title.cells.iter().position(|c| c.cell as u16 + 1 >= part.first).and_then(|i| starts.get(i).copied()).unwrap_or(0.0)
            }
            _ => 0.0,
        };
        // the sound stream the registers chose: its track in the stream
        let sound = part.audio.and_then(|n| {
            let r = dvd::open_reader(&path).ok()?;
            let (_, audio, _) = r.dvd.attrs(&r.title);
            let pgc = r.dvd.first_pgc(&r.title);
            let sub = pgc.audio.get(n as usize).copied().flatten()?;
            let (sid, sb) = audio.get(n as usize)?.stream_id(sub);
            Some(dvd::track_id(sid, sb))
        });
        nav.wide = {
            let r = dvd::open_reader(&path)?;
            r.dvd.attrs(&r.title).0.wide
        };
        Ok(Start { path, flags: flags & !(flags::START_PAUSED | flags::TEST_PANIC), at, video: None, sound, controls: Default::default(), device: None, credentials: None, nav: true })
    }

    /// Carries out what the machine decided (the nav lock held by the caller, who passes the machine in).
    fn apply(&self, s: &Session, nav: &mut Nav, next: Result<Next, String>) -> i32 {
        match next {
            Ok(Next::Play(part)) => {
                let start = {
                    let mut cache = self.starts.lock().unwrap_or_else(|e| e.into_inner());
                    Self::start_of(&self.dvd, &self.disc, &mut cache, &part, s.flags, nav)
                };
                let start = match start {
                    Ok(st) => st,
                    Err(e) => return self.fail(s, nav, &e),
                };
                {
                    let mut c = self.lock_cur();
                    *c = Cur { part: Some(part), path: start.path.clone(), empty: c.empty, from: start.at, ..Default::default() };
                }
                s.load_inner(start)
            }
            Ok(Next::Still(secs)) => {
                self.lock_cur().still = Some(secs.map(|v| Instant::now() + Duration::from_secs_f64(v)));
                RP_OK
            }
            Ok(Next::Same) => {
                self.draw(nav, true);
                RP_OK
            }
            Ok(Next::Stop) => {
                // the part on screen ends the playback
                s.win.nav_hold.store(false, Ordering::Release);
                if let Some(p) = s.shared() {
                    publish(&p);
                }
                RP_OK
            }
            Err(e) => self.fail(s, nav, &e),
        }
    }

    /// The navigation can't go on: the reason goes to the host as an error, the playback stops there.
    fn fail(&self, s: &Session, nav: &mut Nav, e: &str) -> i32 {
        nav.stopped = true;
        nav.error = Some(e.to_string());
        s.win.nav_hold.store(false, Ordering::Release);
        if let Some(p) = s.shared() {
            if let Ok(mut err) = p.error.lock() {
                *err = Some(e.to_string());
            }
            publish(&p);
        }
        fail(RP_E_IO, e)
    }

    /// The thread: follows the part playing until the session ends or the navigation is replaced.
    fn watch(self: Arc<DvdNav>) {
        while !self.stop.load(Ordering::Acquire) {
            std::thread::sleep(TICK);
            let Some(s) = self.session.upgrade() else { return };
            if s.closed.load(Ordering::Acquire) {
                return;
            }
            let mut nav = self.lock_nav();
            if nav.stopped || self.stop.load(Ordering::Acquire) {
                continue;
            }
            nav.regs.clock = self.epoch.elapsed().as_secs_f64();
            if let Ok(Some(next)) = nav.timer() {
                self.apply(&s, &mut nav, Ok(next));
                continue;
            }
            let Some(p) = s.shared() else { continue };
            // a part loaded: seen once it plays (its stream's cells, NAV packs and menu subpicture worked out)
            let adopt = {
                let c = self.lock_cur();
                c.shared.is_none() && p.nav && p.path == c.path
            };
            if adopt {
                self.adopt(&p, &mut nav);
            }
            let ours = self.lock_cur().shared.as_ref().and_then(|w| w.upgrade()).is_some_and(|q| Arc::ptr_eq(&q, &p));
            if !ours {
                continue;
            }
            if p.error.lock().map(|e| e.is_some()).unwrap_or(false) {
                nav.stopped = true;
                s.win.nav_hold.store(false, Ordering::Release);
                continue;
            }
            let presented = p.presented();
            if presented {
                s.win.nav_shown.store(true, Ordering::Release);
            }
            let (pos, ended) = p.stats.lock().map(|st| (st.position, st.ended)).unwrap_or((0.0, false));
            // the position means the part's own only once its first picture is shown and the position has reached
            // the part's start (before that it may still read 0 for a part that starts inside its stream, which would
            // put the cell and chapter back to the first)
            let settled = presented && {
                let mut c = self.lock_cur();
                c.settled |= pos >= c.from - 0.5;
                c.settled
            };
            if settled {
                nav.pos = pos;
                if let Some(n) = self.follow(&p, &mut nav, pos) {
                    self.apply(&s, &mut nav, n);
                    continue;
                }
            }
            // the part's end: once
            let still = {
                let mut c = self.lock_cur();
                if ended && !c.ended {
                    c.ended = true;
                    c.empty = if p.presented() { 0 } else { c.empty + 1 };
                    if c.empty > EMPTY_PARTS {
                        Some(Err(format!("the disc's commands played {EMPTY_PARTS} parts in a row with no picture (a loop)")))
                    } else {
                        Some(Ok(()))
                    }
                } else {
                    None
                }
            };
            match still {
                Some(Ok(())) => {
                    let n = nav.ended();
                    self.apply(&s, &mut nav, n);
                    continue;
                }
                Some(Err(e)) => {
                    self.fail(&s, &mut nav, &e);
                    continue;
                }
                None => {}
            }
            let over = self.lock_cur().still.is_some_and(|u| u.is_some_and(|t| Instant::now() >= t));
            if over {
                self.lock_cur().still = None;
                let n = nav.still_over();
                self.apply(&s, &mut nav, n);
            }
        }
    }

    /// Works out a part that started playing: its stream's cells, its NAV packs' highlight information, a menu's
    /// subpicture.
    fn adopt(&self, p: &Arc<Shared>, nav: &mut Nav) {
        let path = p.path.clone();
        let mut c = Cur::default();
        {
            let old = self.lock_cur();
            c.part = old.part.clone();
            c.path = old.path.clone();
            c.empty = old.empty;
            c.still = old.still;
            c.from = old.from;
        }
        c.shared = Some(Arc::downgrade(p));
        let starts = {
            let mut cache = self.starts.lock().unwrap_or_else(|e| e.into_inner());
            Self::starts_of(&self.dvd, &mut cache, &path)
        };
        if let (Ok((t0, starts)), Ok(r)) = (starts, dvd::open_reader(&path)) {
            c.cells = r.title.cells.iter().zip(&starts).map(|(pc, &s)| (s, pc.cell as u16 + 1)).collect();
            let packs = self.dvd.nav_packs(&r.title, MAX_PACKS).unwrap_or_default();
            c.packs = effective(&packs, t0);
            // a menu's subpicture (the PGC's first stream, shown whatever the registers say)
            if c.part.as_ref().is_some_and(|x| x.dom.is_menu()) {
                let (video, _, _) = r.dvd.attrs(&r.title);
                let pgc = r.dvd.first_pgc(&r.title);
                let id = pgc.subs.iter().flatten().next().map(|ids| ids[if video.wide { 1 } else { 0 }]);
                if let Some(id) = id {
                    if let Ok(pk) = crate::subs::picture::read_track(&path, dvd::track_id(0xBD, Some(0x20 + id))) {
                        let size = pk.video_size.unwrap_or((video.width, video.height));
                        c.spu = Some((pk, r.palette(), size));
                    }
                }
            }
        }
        // the registers' subpicture stream in a title
        let sub = c.part.as_ref().and_then(|x| x.subpicture);
        *self.lock_cur() = c;
        if let Some(n) = sub {
            self.show_title_subpicture(p, n);
        }
        let _ = nav;
    }

    /// A title's subpicture stream `n` shown, read on a thread of its own as rp_select_track does.
    fn show_title_subpicture(&self, p: &Arc<Shared>, n: u8) {
        let Ok(r) = dvd::open_reader(&p.path) else { return };
        let (video, _, _) = r.dvd.attrs(&r.title);
        let pgc = r.dvd.first_pgc(&r.title);
        let Some(ids) = pgc.subs.get(n as usize).copied().flatten() else { return };
        let track = dvd::track_id(0xBD, Some(0x20 + ids[if video.wide { 1 } else { 0 }]));
        let (path, shared) = (p.path.clone(), p.clone());
        spawn(
            "reelport-subs-read",
            Box::new(move || {
                if let Ok(Ok(pk)) = std::panic::catch_unwind(|| crate::subs::picture::read_track(&path, track)) {
                    if !shared.closing() {
                        shared.subs.set(Some(crate::subs::live::Source::Pictures(crate::subs::picture::decode(&pk))), track as i64);
                        shared.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
                    }
                }
            }),
        );
    }

    /// The cell and buttons where the position is; an outcome when the NAV pack's forced action acts.
    fn follow(&self, p: &Arc<Shared>, nav: &mut Nav, pos: f64) -> Option<Result<Next, String>> {
        let (cell, hli) = {
            let c = self.lock_cur();
            let cell = c.cells.iter().rev().find(|(s, _)| *s <= pos + 1e-3).map_or(0, |x| x.1);
            // the NAV pack of the picture shown (the last whose VOBU starts at or before it)
            let hli = c.packs.iter().rev().find(|(s, _)| *s <= pos + 1e-3).or(c.packs.first()).and_then(|x| x.1.clone());
            (cell, hli)
        };
        nav.at_cell(cell);
        let out = nav.set_hli(hli);
        self.draw_on(p, nav, false);
        match out {
            Ok(Some(n)) => Some(Ok(n)),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// Draws the menu's subpicture with the selected button's highlight when it changed (`force`: even when not).
    fn draw(&self, nav: &Nav, force: bool) {
        let Some(s) = self.session.upgrade() else { return };
        let Some(p) = s.shared() else { return };
        self.draw_on(&p, nav, force);
    }

    fn draw_on(&self, p: &Arc<Shared>, nav: &Nav, force: bool) {
        let mut c = self.lock_cur();
        if !c.shared.as_ref().and_then(|w| w.upgrade()).is_some_and(|q| Arc::ptr_eq(&q, p)) {
            return;
        }
        let lit = nav.highlight();
        if !force && c.drawn == Some(lit) {
            return;
        }
        c.drawn = Some(lit);
        let Some((pk, palette, size)) = &c.spu else { return };
        let lit = lit.map(|h| crate::subs::spu::Lit { rect: h.rect, colour: h.colour, alpha: h.alpha });
        let mut shown: Vec<crate::subs::picture::Shown> = pk.packets.iter().filter_map(|k| crate::subs::spu::decode_lit(&k.data, k.ms, palette, lit)).collect();
        for i in 1..shown.len() {
            let next = shown[i].start_ms;
            if shown[i - 1].end_ms > next {
                shown[i - 1].end_ms = next;
            }
        }
        p.subs.set(Some(crate::subs::live::Source::Pictures(Pictures { size: *size, shown })), -1);
        p.command(Command::Redraw);
    }

    /// A key from the host. RP_E_NOT_FOUND: nothing for it to act on here.
    pub(super) fn key(&self, s: &Session, k: Key) -> i32 {
        let mut nav = self.lock_nav();
        nav.pos = s.shared().map_or(0.0, |p| times(Some(&p)).0);
        match nav.key(k) {
            Ok(Some(next)) => {
                self.draw(&nav, false);
                self.apply(s, &mut nav, Ok(next))
            }
            Ok(None) => fail(RP_E_NOT_FOUND, "nothing for that key here (no button, menu or place to go back to)"),
            Err(e) => self.fail(s, &mut nav, &e),
        }
    }

    /// The button at (x, y) of the picture's stored pixels selected (and activated); 0 when there is none there.
    pub(super) fn point(&self, s: &Session, x: i32, y: i32, activate: bool) -> i32 {
        let mut nav = self.lock_nav();
        let Some(b) = nav.button_at(x, y) else { return 0 };
        let r = nav.select(b);
        let r = match r {
            Ok(Some(Next::Same)) if activate => nav.activate().map(Some),
            other => other,
        };
        self.draw(&nav, false);
        match r {
            Ok(Some(next)) => {
                let code = self.apply(s, &mut nav, Ok(next));
                if code < 0 { code } else { b as i32 }
            }
            Ok(None) => b as i32,
            Err(e) => self.fail(s, &mut nav, &e),
        }
    }

    /// Menu `id` (2 title, 3 root, 4 subpicture, 5 audio, 6 angle, 7 chapter).
    pub(super) fn menu(&self, s: &Session, id: u8) -> i32 {
        let mut nav = self.lock_nav();
        nav.pos = s.shared().map_or(0.0, |p| times(Some(&p)).0);
        match nav.menu(id) {
            Ok(Some(next)) => self.apply(s, &mut nav, Ok(next)),
            Ok(None) => fail(RP_E_NOT_FOUND, &format!("the disc has no menu of type {id} here")),
            Err(e) => self.fail(s, &mut nav, &e),
        }
    }

    /// Title `n` from its start, the navigation going on from there.
    pub(super) fn title(&self, s: &Session, n: u32) -> i32 {
        let mut nav = self.lock_nav();
        s.win.nav_hold.store(true, Ordering::Release);
        let next = nav.play_title(n);
        self.apply(s, &mut nav, next)
    }

    /// The machine's state for rp_stats: (its JSON, the title register, the chapter register).
    pub(super) fn stats(&self) -> (String, u32, u32) {
        let nav = self.lock_nav();
        (nav.json(), nav.regs.sprm[4] as u32, nav.regs.sprm[7] as u32)
    }
}

/// The highlight information as it applies at each NAV pack (status 2 keeps the previous one, 3 the previous one
/// with this pack's commands), keyed by the stream's seconds; past its end time, none.
fn effective(packs: &[(u64, Pci)], t0: i64) -> Vec<(f64, Option<Hli>)> {
    let mut out = Vec::with_capacity(packs.len());
    let mut last: Option<Hli> = None;
    for (_, pci) in packs {
        let secs = ((pci.start as i64 - t0) as f64 / 90_000.0).max(0.0);
        let h = match &pci.hli {
            Some(h) if h.status == 1 => Some(h.clone()),
            Some(h) if h.status == 3 => last.clone().map(|mut l| {
                for (b, n) in l.buttons.iter_mut().zip(&h.buttons) {
                    b.command = n.command;
                }
                l
            }),
            Some(_) => last.clone(),
            None => None,
        };
        let h = h.filter(|h| h.end == u32::MAX || pci.start < h.end);
        last = h.clone();
        out.push((secs, h));
    }
    out
}
