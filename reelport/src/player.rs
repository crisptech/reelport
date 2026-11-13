//! Playback on the render thread: demuxed samples go through the H.264 bookkeeping (h264) to the graphics
//! card's decoder (dxva); decoded pictures wait in display order in a short queue and are presented on the
//! vertical blank once the clock (the sound device's) reaches them. Pictures never leave the graphics card.
//! When the graphics card cannot decode the stream (or software decoding is asked for), reelport's own
//! decoder (soft) decodes on the processor and each picture shown is copied to a texture.

use crate::clock::{Clock, Sound};
use crate::{dxva, flags, h264, mp4, render, soft, Command, Shared};
use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Decoded pictures kept ready ahead of the clock.
const AHEAD: usize = 3;
/// Decode surfaces beyond the decoded picture buffer: the current picture, the queue, the one on screen and
/// a seek's first picture.
const EXTRA_SURFACES: u32 = 1 + AHEAD as u32 + 1 + 1 + 1;

/// An opened file: the H.264 track, its parameter sets and the first sample, read on the loader thread.
pub struct Source {
    pub file: File,
    pub track: mp4::Track,
    pub params: h264::Params,
    pub sps: h264::Sps,
    pub first: Vec<u8>,
}

pub fn open(path: &Path, mark: &dyn Fn(&str)) -> Result<Source, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut file = File::open(path).map_err(|e| format!("can't open {name}: {e}"))?;
    mark("file opened");
    let movie = mp4::read(&mut file).map_err(|e| format!("{name}: {e}"))?;
    mark("movie read");
    let track = movie.h264_track().cloned().ok_or_else(|| format!("{name} has no H.264 video track"))?;
    let avc = track.avc.clone().ok_or("no avcC")?;
    let mut params = h264::Params::default();
    for nal in avc.sps.iter().chain(&avc.pps) {
        params.add(nal)?;
    }
    let sps = h264::parse_sps(&avc.sps[0])?;
    let mut first = Vec::new();
    mp4::read_sample(&mut file, &track.samples[0], &mut first)?;
    mark("first sample demuxed");
    Ok(Source { file, track, params, sps, first })
}

/// The decoder in use: the graphics card's, or reelport's own on the processor (with the texture its
/// pictures are copied into for drawing).
pub enum Dec {
    Hw(dxva::Decoder),
    Sw(Box<soft::Decoder>, render::Upload),
}

impl Dec {
    pub fn acquire(&mut self) -> Option<u32> {
        match self {
            Dec::Hw(d) => d.acquire(),
            Dec::Sw(d, _) => d.acquire(),
        }
    }
    pub fn retain(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.retain(id),
            Dec::Sw(d, _) => d.retain(id),
        }
    }
    pub fn release(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.release(id),
            Dec::Sw(d, _) => d.release(id),
        }
    }
    pub fn free_surfaces(&self) -> usize {
        match self {
            Dec::Hw(d) => d.free_surfaces(),
            Dec::Sw(d, _) => d.free_surfaces(),
        }
    }
    pub fn decode(&mut self, pic: &h264::Picture, cur: &h264::Current, id: u32) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode(pic, cur, id),
            Dec::Sw(d, _) => d.decode(pic, cur, id),
        }
    }
    pub fn made_for(&self) -> (u32, u32, u32) {
        match self {
            Dec::Hw(d) => d.made_for,
            Dec::Sw(d, _) => d.made_for,
        }
    }
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        match self {
            Dec::Hw(d) => d.visible,
            Dec::Sw(d, _) => d.visible,
        }
    }
    pub fn coded(&self) -> (u32, u32) {
        match self {
            Dec::Hw(d) => d.coded,
            Dec::Sw(d, _) => d.coded,
        }
    }
    pub fn label(&self) -> String {
        match self {
            Dec::Hw(d) => d.label.clone(),
            Dec::Sw(d, _) => format!("{}, {} thread{}", d.label, d.threads(), if d.threads() == 1 { "" } else { "s" }),
        }
    }
    /// The texture the renderer samples and how many slices of it hold pictures.
    pub fn source(&self) -> (&crate::sys::Com, u32) {
        match self {
            Dec::Hw(d) => (&d.texture, d.surfaces()),
            Dec::Sw(_, t) => (&t.texture, 1),
        }
    }
    /// Gets picture `id` ready for drawing and returns the texture slice that holds it (the software
    /// decoder's picture is copied to the texture here, waiting for it if it is still being decoded).
    pub fn present(&mut self, context: &crate::sys::Com, id: u32) -> Result<u32, String> {
        match self {
            Dec::Hw(_) => Ok(id),
            Dec::Sw(d, t) => {
                let frame = d.frame(id).ok_or("the picture to show is missing")?;
                let f = frame.get().ok_or("the picture to show is missing")?;
                t.write(context, |y| &f.y[f.yo(0, y)..][..f.width], |y| (&f.u[f.co(0, y)..][..f.width / 2], &f.v[f.co(0, y)..][..f.width / 2]))?;
                Ok(0)
            }
        }
    }
    /// The slice a picture already made ready is in.
    pub fn slice(&self, id: u32) -> u32 {
        match self {
            Dec::Hw(_) => id,
            Dec::Sw(..) => 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pic {
    pub surface: u32,
    pub pts: f64,
}

/// Decoding state: the next sample, the decoded picture buffer, the decoder and the display queue.
pub struct Stream {
    pub src: Source,
    pub dpb: h264::Dpb,
    pub dec: Dec,
    next: usize,
    buf: Vec<u8>,
    /// Decoded pictures in display order, each holding its surface once.
    pub queue: VecDeque<Pic>,
    /// Pictures that come out earlier than this are not shown (a seek's way to the exact frame).
    pub skip_before: f64,
    pub eos: bool,
    last_out: f64,
    pub order_errors: u64,
    pub decoded: u64,
    /// Non-reference pictures before a seek's target, not decoded.
    pub skipped: u64,
    pub frame: f64,
}

impl Stream {
    pub fn new(mut src: Source, dec: Dec) -> Stream {
        let frame = src.track.frame_seconds().max(1e-3);
        let buf = std::mem::take(&mut src.first);
        Stream {
            src,
            dpb: h264::Dpb::new(),
            dec,
            next: 0,
            buf,
            queue: VecDeque::new(),
            skip_before: f64::NEG_INFINITY,
            eos: false,
            last_out: f64::NEG_INFINITY,
            order_errors: 0,
            decoded: 0,
            skipped: 0,
            frame,
        }
    }

    /// Starts decoding again at the keyframe at or before `t`; returns that keyframe's presentation time.
    pub fn restart_at(&mut self, t: f64) -> f64 {
        for id in self.dpb.clear() {
            self.dec.release(id);
        }
        while let Some(p) = self.queue.pop_front() {
            self.dec.release(p.surface);
        }
        let key = self.src.track.keyframe_at_or_before(t).unwrap_or(0);
        if key != 0 || self.next != 0 {
            self.buf.clear();
        }
        self.next = key;
        self.eos = false;
        self.last_out = f64::NEG_INFINITY;
        self.src.track.seconds(self.src.track.samples[key].pts)
    }

    fn take(&mut self, done: h264::Done) {
        for f in done.output {
            let pts = self.src.track.seconds(f.tag);
            if pts < self.skip_before {
                continue;
            }
            if pts <= self.last_out {
                self.order_errors += 1;
            }
            self.last_out = pts;
            self.dec.retain(f.id);
            self.queue.push_back(Pic { surface: f.id, pts });
        }
        for id in done.released {
            self.dec.release(id);
        }
    }

    /// Decodes the next sample; returns the surface it went to (None at the end, where the remaining
    /// pictures are output).
    pub fn decode_next(&mut self) -> Result<Option<Pic>, String> {
        loop {
            let Some(&sample) = self.src.track.samples.get(self.next) else {
                if !self.eos {
                    let d = self.dpb.flush();
                    self.take(d);
                    self.eos = true;
                }
                return Ok(None);
            };
            self.next += 1;
            let mut buf = std::mem::take(&mut self.buf);
            if buf.is_empty() || self.next != 1 {
                mp4::read_sample(&mut self.src.file, &sample, &mut buf)?;
            }
            let r = self.decode_sample(&buf, sample.pts);
            buf.clear();
            self.buf = buf;
            if let Some(p) = r? {
                return Ok(Some(p));
            }
        }
    }

    fn decode_sample(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let avc = self.src.track.avc.as_ref().ok_or("no avcC")?;
        let nals = mp4::nal_units(data, avc.length_size)?;
        let Some(pic) = h264::access_unit(&mut self.src.params, &nals)? else { return Ok(None) };
        if pic.nal.ref_idc == 0 && self.src.track.seconds(tag) < self.skip_before {
            // on the way to a seek's target: nothing refers to this picture and it is not shown
            self.skipped += 1;
            return Ok(None);
        }
        if dxva::shape(&pic.sps) != self.dec.made_for() {
            return Err("the picture size changes inside the stream (not supported yet)".into());
        }
        let mut done = h264::Done::default();
        let cur = self.dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done)?;
        self.take(done);
        let id = self.dec.acquire().ok_or("no free decode surface")?;
        if let Err(e) = self.dec.decode(&pic, &cur, id) {
            self.dec.release(id);
            return Err(e);
        }
        self.decoded += 1;
        let done = self.dpb.finish(&cur, id, tag);
        self.take(done);
        Ok(Some(Pic { surface: id, pts: self.src.track.seconds(tag) }))
    }
}

/// Makes the decoder and the stream for an opened source on a device.
pub fn stream_for(dev: &render::Device, src: Source, f: u32) -> Result<Stream, String> {
    let mut why = String::new();
    if f & flags::SOFTWARE == 0 {
        match dxva::Decoder::new(&dev.device, &dev.context, &src.sps, EXTRA_SURFACES, &dev.adapter) {
            Ok(dec) => return Ok(Stream::new(src, Dec::Hw(dec))),
            Err(e) => why = e,
        }
    }
    // reelport's own decoder: asked for, or the graphics card cannot decode this stream
    let mut dec = soft::Decoder::new(&src.sps, src.sps.dpb_frames() + EXTRA_SURFACES).map_err(|e| if why.is_empty() { e } else { format!("{why}; {e}") })?;
    // enough threads to keep up with the picture rate, no more (each one costs a little)
    let rate = (src.sps.width_mbs * src.sps.height_mbs()) as f64 / src.track.frame_seconds().max(1e-3);
    dec.set_threads(if rate > 1.0e6 {
        4
    } else if rate > 4.0e5 {
        2
    } else {
        1
    });
    let upload = render::Upload::new(&dev.device, dec.coded)?;
    Ok(Stream::new(src, Dec::Sw(Box::new(dec), upload)))
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// The render thread: device, decoder, first picture, then playback until the window closes.
pub fn run(shared: &Shared) -> Result<(), String> {
    let f = shared.flags;
    if f & flags::SEQUENTIAL != 0 {
        drop(shared.wait_for(|s| s.shown));
    }
    // SAFETY: joins this thread to the multithreaded apartment (the sound clock is called from here)
    unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
    shared.mark("device start");
    let dev = render::create_device(f, &|m| shared.mark(m));
    shared.update(|s| s.device_ready = true);
    let mut r = render::Renderer::new(dev?)?;
    shared.mark("device ready");
    let (hwnd, src) = {
        let mut s = shared.wait_for(|s| s.window_done && s.source.is_some());
        if s.closing {
            return Ok(());
        }
        (s.hwnd, s.source.take())
    };
    let src = src.ok_or("no source")?.map_err(|e| format!("open failed: {e}"))?;
    let sps = src.sps.clone();
    let mut st = stream_for(r.device(), src, f)?;
    shared.mark("decoder ready");
    let visible = st.dec.visible();
    let colour = render::colour(sps.vui.matrix, sps.vui.full_range, visible, st.dec.coded());
    {
        let (texture, slices) = st.dec.source();
        r.set_source(texture, slices, &colour, (visible.2, visible.3))?;
    }
    let black = f & flags::BLACK != 0;
    if let Ok(mut s) = shared.stats.lock() {
        s.decoder = st.dec.label();
        s.duration = st.src.track.duration_seconds();
        s.size = (visible.2, visible.3);
    }
    // the first picture: the first keyframe, shown as soon as it is decoded
    let start = st.restart_at(0.0);
    let first = loop {
        match st.decode_next()? {
            Some(p) => break p,
            None if st.eos => return Err("the video track has no picture".into()),
            None => {}
        }
    };
    st.skip_before = first.pts + st.frame / 2.0;
    st.dec.retain(first.surface);
    shared.mark("first frame decoded");
    let (w, h) = render::client_size(hwnd);
    r.attach(hwnd, w, h)?;
    shared.mark("swap chain ready");
    let slice = st.dec.present(&r.device().context, first.surface)?;
    r.draw(if black { None } else { Some(slice) }, 0)?;
    shared.trace.mark("first present returned");
    shared.presented.store(true, Ordering::Release);
    shared.write_trace();
    if f & flags::SHOW_AFTER_PRESENT != 0 {
        // SAFETY: posting to a window this library made; a closed window just drops the message
        unsafe { crate::sys::PostMessageW(hwnd, render::MSG_SHOW, 0, 0) };
    }
    let mut p = Playback { st, clock: Clock::new(), shown: first, black, vsync: 1.0 / 60.0, last_wait: None, timer: crate::sys::Timer::new() };
    p.calibrate(&mut r);
    shared.mark(&format!("vertical blank every {:.2} ms", p.vsync * 1000.0));
    if let Ok(mut s) = shared.stats.lock() {
        s.shown += 1;
    }
    p.clock.play_from(start.max(first.pts));
    p.run(shared, &mut r)
}

struct Playback {
    st: Stream,
    clock: Clock,
    shown: Pic,
    black: bool,
    /// Estimated time between vertical blanks.
    vsync: f64,
    last_wait: Option<Instant>,
    timer: crate::sys::Timer,
}

impl Playback {
    fn show(&mut self, r: &mut render::Renderer, pic: Pic, sync: u32) -> Result<(), String> {
        let slice = self.st.dec.present(&r.device().context, pic.surface)?;
        r.draw(if self.black { None } else { Some(slice) }, sync)?;
        let old = std::mem::replace(&mut self.shown, pic);
        self.st.dec.release(old.surface);
        Ok(())
    }

    fn run(&mut self, shared: &Shared, r: &mut render::Renderer) -> Result<(), String> {
        let mut sound_pending = true;
        loop {
            let (commands, resize, closing, sound) = {
                let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let sound = if sound_pending { s.sound.clone() } else { None };
                (std::mem::take(&mut s.commands), s.resize.take(), s.closing, sound)
            };
            if closing {
                return Ok(());
            }
            if let Some(found) = sound {
                sound_pending = false;
                if let Some(snd) = found {
                    self.clock.use_sound(snd);
                }
                if let Ok(mut s) = shared.stats.lock() {
                    s.clock = self.clock.source();
                }
            }
            for c in commands {
                match c {
                    Command::Pause => self.clock.pause(),
                    Command::Play => self.clock.resume(),
                    Command::Toggle if self.clock.running() => self.clock.pause(),
                    Command::Toggle => self.clock.resume(),
                    Command::Seek(t, at) => self.seek(shared, r, t, at)?,
                }
            }
            if let Some((w, h)) = resize {
                if w > 0 && h > 0 && r.resize(w, h)? {
                    let slice = self.st.dec.slice(self.shown.surface);
                    r.draw(if self.black { None } else { Some(slice) }, 0)?;
                    shared.mark(&format!("redrawn {w}x{h}"));
                }
            }
            // decode ahead
            while self.st.queue.len() < AHEAD && !self.st.eos && self.st.dec.free_surfaces() > 1 {
                self.st.decode_next()?;
            }
            let now = self.clock.now();
            let mut presented = false;
            if self.clock.running() {
                let due = now + self.vsync * 0.5;
                let mut pick: Option<Pic> = None;
                let mut dropped = 0;
                while self.st.queue.front().is_some_and(|p| p.pts <= due) {
                    let next = self.st.queue.pop_front().unwrap();
                    if let Some(old) = pick.replace(next) {
                        self.st.dec.release(old.surface);
                        dropped += 1;
                    }
                }
                if let Some(pic) = pick {
                    self.show(r, pic, 0)?;
                    presented = true;
                    let late = now - pic.pts > self.st.frame;
                    if let Ok(mut s) = shared.stats.lock() {
                        s.shown += 1;
                        s.dropped += dropped;
                        s.late += late as u64;
                    }
                }
            }
            let ended = self.st.eos && self.st.queue.is_empty();
            if let Ok(mut s) = shared.stats.lock() {
                s.position = now.clamp(0.0, s.duration.max(0.0));
                s.decoded = self.st.decoded;
                s.skipped = self.st.skipped;
                s.order_errors = self.st.order_errors;
                s.paused = !self.clock.running();
                s.ended = ended && now >= s.duration;
                s.shown_pts = self.shown.pts;
            }
            // seconds until the next picture is due
            let until_due = self.st.queue.front().map(|p| p.pts - (now + self.vsync * 0.5));
            if presented {
                self.last_wait = None;
            } else if !self.clock.running() || ended {
                self.timer.wait_or(0.25, &shared.kick);
            } else if until_due.is_some_and(|w| w > 1.5 * self.vsync) {
                // far from due: sleep (a command wakes it at once), then meet the vertical blank before it
                self.timer.wait_or((until_due.unwrap_or(0.0) - self.vsync).min(0.25), &shared.kick);
                self.last_wait = None;
            } else {
                if r.wait_vblank() {
                    let t = Instant::now();
                    if let Some(prev) = self.last_wait {
                        let d = (t - prev).as_secs_f64();
                        if (0.004..0.05).contains(&d) {
                            self.vsync = self.vsync * 0.9 + d * 0.1;
                        }
                    }
                    self.last_wait = Some(t);
                } else {
                    self.timer.wait_or(0.004, &shared.kick);
                }
            }
        }
    }

    /// The time between vertical blanks, from a few waits in a row (playback paces itself with it).
    fn calibrate(&mut self, r: &mut render::Renderer) {
        let mut times = Vec::new();
        for _ in 0..4 {
            if !r.wait_vblank() {
                return;
            }
            times.push(Instant::now());
        }
        let mut d: Vec<f64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).collect();
        d.sort_by(f64::total_cmp);
        if (0.004..0.05).contains(&d[1]) {
            self.vsync = d[1];
        }
    }

    /// Shows the keyframe at or before `t` at once, then decodes on to the frame for `t` and shows that.
    fn seek(&mut self, shared: &Shared, r: &mut render::Renderer, t: f64, at: Instant) -> Result<(), String> {
        let t = t.clamp(0.0, (self.st.src.track.duration_seconds() - self.st.frame).max(0.0));
        let key = self.st.restart_at(t);
        self.st.skip_before = t - self.st.frame / 2.0;
        let preview = loop {
            match self.st.decode_next()? {
                Some(p) => break p,
                None if self.st.eos => return Err("seek found no picture".into()),
                None => {}
            }
        };
        self.st.dec.retain(preview.surface);
        self.show(r, Pic { surface: preview.surface, pts: key }, 0)?;
        let first_ms = ms_since(at);
        // on to the exact frame: earlier pictures are decoded but not shown
        while self.st.queue.is_empty() && !(self.st.eos) {
            self.st.decode_next()?;
        }
        let exact = self.st.queue.pop_front();
        let exact_ms = match exact {
            Some(p) if p.surface == preview.surface && p.pts == key => {
                self.st.dec.release(p.surface);
                first_ms
            }
            Some(p) => {
                self.show(r, p, 0)?;
                ms_since(at)
            }
            None => first_ms,
        };
        // a few pictures ready before the clock runs on, so playback does not start by dropping
        while self.st.queue.len() < AHEAD && !self.st.eos && self.st.dec.free_surfaces() > 1 {
            self.st.decode_next()?;
        }
        self.clock.set(self.shown.pts);
        shared.mark(&format!("seek {t:.3}: first picture {first_ms:.1} ms ({key:.3} s), exact {exact_ms:.1} ms ({:.3} s)", self.shown.pts));
        if let Ok(mut s) = shared.stats.lock() {
            s.seeks += 1;
            s.seek_first_ms = first_ms;
            s.seek_exact_ms = exact_ms;
            s.seek_landed = self.shown.pts;
            s.shown += 1 + (exact_ms != first_ms) as u64;
        }
        Ok(())
    }
}

/// Decodes `count` frames from time `start` (in display order, the first at or after `start`) without a
/// window and hands each to `each` as tightly packed NV12 (tests: compare with a reference decoder).
pub fn decode_frames(path: &Path, start: f64, count: u32, f: u32, mut each: impl FnMut(u32, f64, &[u8], u32, u32) -> bool) -> Result<u32, String> {
    // SAFETY: joins this thread to the multithreaded apartment
    unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
    let dev = render::create_device(f, &|_| {})?;
    let src = open(path, &|_| {})?;
    let mut st = stream_for(&dev, src, f)?;
    st.restart_at(start);
    st.skip_before = start - 1e-6;
    let vis = st.dec.visible();
    let (w, h) = (vis.2, vis.3);
    let mut n = 0;
    let mut data = Vec::new();
    while n < count {
        if let Some(p) = st.queue.pop_front() {
            match &st.dec {
                Dec::Hw(d) => data = dxva::read_back(&dev.device, &dev.context, d, p.surface)?,
                Dec::Sw(d, _) => {
                    let frame = d.frame(p.surface).ok_or("a decoded picture is missing")?;
                    frame.get().ok_or("a decoded picture is missing")?.write_nv12(vis, &mut data);
                }
            }
            st.dec.release(p.surface);
            if !each(n, p.pts, &data, w, h) {
                break;
            }
            n += 1;
        } else if st.eos {
            break;
        } else {
            st.decode_next()?;
        }
    }
    Ok(n)
}

/// The sound thread: opens the device, hands it to the clock and keeps it fed with silence.
pub fn sound_thread(shared: Arc<Shared>) {
    match Sound::open() {
        Ok(s) => {
            let s = Arc::new(s);
            shared.mark("sound device ready");
            shared.update(|st| st.sound = Some(Some(s.clone())));
            loop {
                if shared.wait_closing(Duration::from_millis(50)) {
                    break;
                }
                if s.feed().is_err() {
                    break;
                }
            }
        }
        Err(e) => {
            shared.mark(&format!("no sound device, using the performance counter ({})", e.replace("failed", "gave")));
            shared.update(|st| st.sound = Some(None));
        }
    }
}
