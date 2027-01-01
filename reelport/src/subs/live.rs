//! Subtitles while a video plays (M11 stage 11f). The render thread must meet every vertical blank, so it never
//! rasterises: the subtitle thread (`run`) draws overlays ahead for the pictures waiting in the decode queue and
//! the render thread only lays the one for its picture's time over it. One overlay serves every picture in a span
//! where nothing changes (no event starts or ends, none on screen animates); an animated event gets one per picture.
//! When the overlay for a picture is not ready (after a seek), the render thread waits for it: a picture may be
//! late, never shown with the wrong subtitle. Past WAIT it is shown without, and drawn again once the overlay is there
//! (the first one also loads its font, which can take that long on a busy PC, and a paused picture stays).

use super::ass::Script;
use super::draw::{self, Canvas, Renderer};
use super::Track;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A drawn subtitle picture: premultiplied BGRA rows (`w` x `h`, 4 bytes a pixel), to be laid at (`x`, `y`) of
/// the picture as shown. `id` tells overlays apart (the graphics card keeps the last one uploaded).
pub struct Overlay {
    pub id: u64,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

/// What is drawn: an ASS or SSA script as written, plain cues in the modern look (made at the size shown), or
/// decoded picture subtitles (scaled from their own space to the size shown).
pub enum Source {
    Script(Script),
    Plain(Track),
    Pictures(super::picture::Pictures),
}

impl Source {
    /// ASS and SSA as written; every other format in the modern look.
    pub fn of(mut track: Track) -> Source {
        match track.script.take() {
            Some(s) => Source::Script(s),
            None => Source::Plain(track),
        }
    }
}

/// A prepared overlay and the times it serves: from <= t < to, or t = from alone when `exact`.
struct Ready {
    gen: u64,
    size: (u32, u32),
    from: f64,
    to: f64,
    exact: bool,
    pic: Option<Arc<Overlay>>,
}

impl Ready {
    fn serves(&self, gen: u64, size: (u32, u32), t: f64) -> bool {
        self.gen == gen && self.size == size && if self.exact { (t - self.from).abs() < 1e-6 } else { self.from <= t && t < self.to }
    }
}

#[derive(Default)]
struct State {
    source: Option<Arc<Source>>,
    /// Where it came from: a subtitle track's number in the file, -1 a file of its own, 0 none.
    track: i64,
    /// Bumped whenever the source or the delay changes: overlays of an older one are dropped.
    gen: u64,
    /// Bumped only when the source changes (what the modern look's script is made from).
    source_id: u64,
    /// How much later than their times the subtitles show (ms; negative: sooner).
    delay: f64,
    /// The bottom of the window the host's controls cover (pixels): subtitles there are moved up above it.
    lift: u32,
    /// The size pictures are shown at (the overlays are drawn at it).
    size: (u32, u32),
    /// Picture times (ms) coming up, to prepare; and the one the render thread waits on.
    wants: Vec<f64>,
    urgent: Option<f64>,
    /// The picture last asked for, when it had to be shown before its overlay was ready.
    missed: Option<f64>,
    ready: VecDeque<Ready>,
    closing: bool,
    /// Overlays drawn, and how often the render thread had to wait for one (and for how long in all).
    drawn: u64,
    waits: u64,
    waited: Duration,
}

/// The subtitles of one file's playback, shared by the render thread, the subtitle thread and the host's calls.
#[derive(Default)]
pub struct Live {
    state: Mutex<State>,
    wake: Condvar,
}

/// At most this many prepared overlays are kept (a few pictures ahead of the one on show).
const KEEP: usize = 12;
/// The longest the render thread waits for an overlay before showing the picture without one.
const WAIT: Duration = Duration::from_millis(500);

/// A picture's time (seconds) as the cue rule reads it: ms, with container rounding (1 us) taken as on the edge.
pub fn ms_of(pts: f64) -> f64 {
    pts * 1000.0 + 5e-4
}

impl Live {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Shows `source` from now on (None: no subtitles); `track` says where it came from (a track's number in the
    /// file, -1 a file of its own).
    pub fn set(&self, source: Option<Source>, track: i64) {
        let mut s = self.lock();
        s.track = if source.is_some() { track } else { 0 };
        s.source = source.map(Arc::new);
        s.gen += 1;
        s.source_id += 1;
        s.missed = None;
        s.ready.clear();
        drop(s);
        self.wake.notify_all();
    }

    /// Shows every subtitle `ms` later than its time from now on (negative: sooner), whatever is shown.
    pub fn set_delay(&self, ms: f64) {
        let mut s = self.lock();
        let ms = if ms.is_finite() { ms } else { 0.0 };
        if s.delay != ms {
            s.delay = ms;
            s.gen += 1;
            s.ready.clear();
            drop(s);
            self.wake.notify_all();
        }
    }

    pub fn delay(&self) -> f64 {
        self.lock().delay
    }

    /// Keeps subtitles above the bottom `px` pixels of the window (where the host's controls are); 0: where they
    /// are. Only where they are laid changes: nothing is drawn again.
    pub fn set_lift(&self, px: u32) {
        self.lock().lift = px;
    }

    pub fn lift(&self) -> u32 {
        self.lock().lift
    }

    pub fn active(&self) -> bool {
        self.lock().source.is_some()
    }

    /// The subtitle track shown (its number in the file), -1 for a file of its own, 0 for none.
    pub fn track(&self) -> i64 {
        self.lock().track
    }

    /// The pictures coming up (their times in ms): the subtitle thread prepares their overlays.
    pub fn want(&self, times: impl Iterator<Item = f64>) {
        let mut s = self.lock();
        if s.source.is_none() {
            return;
        }
        let times: Vec<f64> = times.take(KEEP / 2).collect();
        if times != s.wants {
            s.wants = times;
            drop(s);
            self.wake.notify_all();
        }
    }

    /// The overlay for the picture at `t` ms shown at `size` (None: no subtitle on it), waiting for it when it is
    /// not ready yet.
    pub fn overlay(&self, t: f64, size: (u32, u32)) -> Option<Arc<Overlay>> {
        let mut s = self.lock();
        s.source.as_ref()?;
        if s.size != size {
            s.size = size;
            s.ready.clear();
        }
        let started = Instant::now();
        let mut waited = false;
        loop {
            let gen = s.gen;
            if let Some(i) = s.ready.iter().position(|r| r.serves(gen, size, t)) {
                let pic = s.ready[i].pic.clone();
                // what came before this picture is not needed again (until a seek back draws it anew), nor drawn:
                // its times are no longer coming up
                s.ready.retain(|r| r.to > t || (r.exact && r.from >= t));
                s.wants.retain(|&w| w >= t);
                s.missed = None;
                if waited {
                    s.waits += 1;
                    s.waited += started.elapsed();
                }
                return pic;
            }
            if s.closing || s.source.is_none() || started.elapsed() >= WAIT {
                s.missed = s.source.is_some().then_some(t);
                return None;
            }
            waited = true;
            s.urgent = Some(t);
            self.wake.notify_all();
            let left = WAIT.saturating_sub(started.elapsed());
            s = self.wake.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// (overlays drawn, waits by the render thread, ms waited in all).
    pub fn counts(&self) -> (u64, u64, f64) {
        let s = self.lock();
        (s.drawn, s.waits, s.waited.as_secs_f64() * 1000.0)
    }

    /// Ends the subtitle thread.
    pub fn close(&self) {
        self.lock().closing = true;
        self.wake.notify_all();
    }

    /// The subtitle thread: draws the overlay asked for first, then those of the pictures coming up. `late` is called
    /// when an overlay is ready that the picture on show had to do without.
    pub fn run(&self, late: impl Fn()) {
        let mut renderer = Renderer::default();
        // the modern look's script for plain cues, made for the size shown (and the source it was made from)
        let mut modern: Option<(u64, (u32, u32), Script)> = None; // (source_id, size, script)
        let mut canvas: Vec<u8> = Vec::new();
        let mut last_box: Option<[i32; 4]> = None;
        let mut s = self.lock();
        loop {
            if s.closing {
                return;
            }
            let (gen, size, source_id, delay) = (s.gen, s.size, s.source_id, s.delay);
            let covered = |s: &State, t: f64| s.ready.iter().any(|r| r.serves(gen, size, t));
            let job = s.urgent.take().filter(|&t| !covered(&s, t))
                .or_else(|| s.wants.iter().copied().find(|&t| !covered(&s, t)));
            let (Some(t), Some(source), true) = (job, s.source.clone(), size.0 > 0 && size.1 > 0) else {
                s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            drop(s);
            let (w, h) = (size.0 as usize, size.1 as usize);
            if canvas.len() != w * h * 4 {
                canvas = vec![0; w * h * 4];
            } else if let Some(b) = last_box {
                clear(&mut canvas, w, b);
            }
            let mut c = Canvas::overlay(&mut canvas, w, h);
            // the subtitles' own time for picture time t; their spans come back in it
            let st = t - delay;
            let (from, to, exact) = match &*source {
                Source::Pictures(p) => {
                    super::picture::draw_at(p, st, &mut c);
                    let (from, to) = super::picture::span(p, st);
                    (from, to, false)
                }
                text => {
                    let script = match text {
                        Source::Plain(track) => {
                            if !modern.as_ref().is_some_and(|(id, z, _)| *id == source_id && *z == size) {
                                modern = Some((source_id, size, super::modern::script(track, size.0, size.1)));
                            }
                            &modern.as_ref().unwrap().2
                        }
                        Source::Script(script) => script,
                        Source::Pictures(_) => unreachable!(),
                    };
                    draw::draw_on(&mut renderer, script, st, &mut c);
                    span(script, st)
                }
            };
            let (from, to) = (from + delay, to + delay);
            let touched = c.touched;
            last_box = touched;
            s = self.lock();
            s.drawn += 1;
            let pic = touched.map(|b| Arc::new(crop(&canvas, w, b, s.drawn)));
            if s.gen == gen && s.size == size {
                s.ready.push_back(Ready { gen, size, from, to, exact, pic });
                while s.ready.len() > KEEP {
                    s.ready.pop_front();
                }
            }
            self.wake.notify_all();
            if s.missed.is_some_and(|t| s.ready.iter().any(|r| r.pic.is_some() && r.serves(s.gen, s.size, t))) {
                s.missed = None;
                drop(s);
                late();
                s = self.lock();
            }
        }
    }
}

/// Clears box `b` of a `w`-wide canvas.
fn clear(px: &mut [u8], w: usize, b: [i32; 4]) {
    for y in b[1] as usize..b[3] as usize {
        px[(y * w + b[0] as usize) * 4..(y * w + b[2] as usize) * 4].fill(0);
    }
}

/// Box `b` of a `w`-wide canvas as an overlay of its own.
fn crop(px: &[u8], w: usize, b: [i32; 4], id: u64) -> Overlay {
    let (bw, bh) = ((b[2] - b[0]) as usize, (b[3] - b[1]) as usize);
    let mut out = Vec::with_capacity(bw * bh * 4);
    for y in b[1] as usize..b[3] as usize {
        out.extend_from_slice(&px[(y * w + b[0] as usize) * 4..(y * w + b[2] as usize) * 4]);
    }
    Overlay { id, x: b[0], y: b[1], w: bw as u32, h: bh as u32, px: out }
}

/// Whether an event's text changes while it shows: transforms, moves, fades, karaoke.
fn animates(text: &str) -> bool {
    ["\\t(", "\\move", "\\fad", "\\k", "\\K"].iter().any(|tag| text.contains(tag))
}

/// The times the picture at `t` stays the same: the last event edge at or before it to the next after it, or `t`
/// alone (exact) when an event on screen animates.
pub fn span(script: &Script, t: f64) -> (f64, f64, bool) {
    let (mut from, mut to) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut moving = false;
    for e in &script.events {
        for edge in [e.start_ms, e.end_ms] {
            if edge <= t {
                from = from.max(edge);
            } else {
                to = to.min(edge);
            }
        }
        if e.start_ms <= t && t < e.end_ms && !moving {
            moving = animates(&e.text);
        }
    }
    if moving { (t, t, true) } else { (from, to, false) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 180\n\n[V4+ Styles]\n\
        Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Default,Arial,28,&H00FFFFFF,&H00FF8000,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

    fn script(events: &str) -> Script {
        super::super::ass::parse_script(&format!("{HEAD}{events}"))
    }

    #[test]
    fn a_still_line_is_one_span_and_a_moving_one_is_per_picture() {
        let s = script("Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Still\n\
                        Dialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,,{\\fad(200,0)}Fading\n");
        assert_eq!(span(&s, 500.0), (f64::NEG_INFINITY, 1000.0, false));
        assert_eq!(span(&s, 1500.0), (1000.0, 2000.0, false));
        assert_eq!(span(&s, 2500.0), (2500.0, 2500.0, true));
        assert_eq!(span(&s, 3500.0), (3500.0, 3500.0, true));
        assert_eq!(span(&s, 4000.0), (4000.0, f64::INFINITY, false));
        // a cue's edges: its first picture is in it, the one at its end is not
        assert_eq!(span(&s, 1000.0).0, 1000.0);
        assert!(ms_of(0.999_999_6) >= 1000.0 && ms_of(0.9999) < 1000.0);
    }

    #[test]
    fn a_picture_shown_before_its_overlay_was_ready_is_drawn_again() {
        if Renderer::default().fonts.get("Arial", false, false).is_none() {
            return; // no Arial on this machine
        }
        let live = Arc::new(Live::default());
        live.set(Some(Source::Script(script("Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Still\n"))), -1);
        // no subtitle thread yet: a thread that takes too long
        assert!(live.overlay(1500.0, (320, 180)).is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let l = live.clone();
            std::thread::spawn(move || l.run(|| tx.send(()).unwrap()))
        };
        rx.recv_timeout(Duration::from_secs(20)).expect("asked to draw the picture again");
        assert!(live.overlay(1500.0, (320, 180)).is_some());
        // asked for in time, or no subtitle on it: nothing to draw again
        assert!(live.overlay(5000.0, (320, 180)).is_none() && live.overlay(2000.0, (320, 180)).is_some());
        live.close();
        worker.join().unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn overlays_come_for_the_times_asked_and_none_without_subtitles() {
        if Renderer::default().fonts.get("Arial", false, false).is_none() {
            return; // no Arial on this machine
        }
        let live = Arc::new(Live::default());
        let worker = {
            let l = live.clone();
            std::thread::spawn(move || l.run(|| panic!("nothing was late")))
        };
        assert!(live.overlay(1500.0, (320, 180)).is_none(), "no source: no overlay, no wait");
        live.set(Some(Source::Script(script("Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Still\n"))), -1);
        assert_eq!(live.track(), -1);
        live.want([500.0, 1000.0, 1040.0, 2960.0, 3000.0].into_iter());
        assert!(live.overlay(500.0, (320, 180)).is_none());
        let a = live.overlay(1000.0, (320, 180)).expect("the cue's first picture");
        let b = live.overlay(2960.0, (320, 180)).expect("its last");
        assert_eq!(a.id, b.id, "one overlay for the whole still cue");
        assert!(a.w > 20 && a.h > 10 && a.y > 90, "{}x{} at {},{}", a.w, a.h, a.x, a.y);
        assert!(live.overlay(3000.0, (320, 180)).is_none(), "gone at its end");
        // another size draws anew; a seek back is drawn again on asking
        let big = live.overlay(1000.0, (640, 360)).expect("drawn at the new size");
        assert!(big.w > a.w * 3 / 2);
        assert!(live.overlay(1200.0, (640, 360)).is_some());
        let (drawn, _, _) = live.counts();
        assert!(drawn <= 5, "drawn {drawn} times");
        live.set(None, 3);
        assert!(live.track() == 0 && live.overlay(1000.0, (640, 360)).is_none(), "turned off");
        live.close();
        worker.join().unwrap();
    }
}
