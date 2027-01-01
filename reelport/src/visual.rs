//! The visualizer: what a sound file shows when it has no picture. Drawn on the graphics card into a window the
//! host gives (rp_visual_attach), by a thread of its own, from the samples the sound thread sends to the device
//! (the tap in clock.rs, kept before the volume), read where the device's position says they are heard:
//! each frame is drawn for the moment it reaches the screen, which the swap chain's frame statistics measure
//! (DXGI's own time of the vertical blank that showed it), so a picture matches what is heard then: a frame shows
//! the stretch of sound around the moment it reaches the screen (half its period before and after).
//!
//! Two styles: bars, a spectrum of 1/6-octave bands (1/3 in a narrow window) from 50 Hz to 16 kHz, centred on
//! 1 kHz; and levels, a meter per channel with its peak held. Colours come from the host, light and dark.
//! Without a window (HOST; off Windows the only way) the host says how large it is, asks for the frames one by one
//! (rp_visual_snapshot, at most 60 a second) and shows them itself: they are drawn on the processor, the same picture.
//! It draws only while the file plays and the window is visible: paused, ended, hidden or minimised, it waits
//! without touching the graphics card (a change of style, colours or size while paused is drawn once).

use crate::clock::Sound;
use crate::render;
use crate::session::Win;
use crate::sound::fft::RealFft;
use crate::sys::*;
use crate::{flags, Shared};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

static VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/visual_vs.cso"));
static PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/visual_ps.cso"));

pub const OFF: i32 = 0;
pub const BARS: i32 = 1;
pub const LEVELS: i32 = 2;
pub const THEME_SYSTEM: i32 = 0;
pub const THEME_LIGHT: i32 = 1;
pub const THEME_DARK: i32 = 2;
/// rp_visual_attach: keep a log of the frames drawn (rp_visual_log), for measuring.
pub const LOG: u32 = 1;
/// rp_visual_attach: no window; the host takes the frames.
pub const HOST: u32 = 2;

/// Samples a spectrum is taken over (85 ms at 48 kHz), Hann windowed.
pub const FFT_N: usize = 4096;
/// The bars' scale: a full-scale sine reads 0 dB; the top of the bars is TOP_DB and the floor FLOOR_DB.
pub const TOP_DB: f64 = -6.0;
pub const FLOOR_DB: f64 = -66.0;
/// The meters' scale: -60 dBFS to 0 dBFS; hot from HOT_DB.
pub const METER_FLOOR_DB: f64 = -60.0;
pub const HOT_DB: f64 = -6.0;
const LOW_HZ: f64 = 50.0;
const HIGH_HZ: f64 = 16000.0;
const MAX_VALUES: usize = 64;
/// Frames logged at most (the oldest go first).
const LOG_MAX: usize = 20_000;
/// Never more often than this (a 144 Hz monitor is drawn for every other blank).
const MIN_PERIOD: f64 = 0.0125;

/// A palette (0xRRGGBB each): `rp_visual_colours` in reelport.h.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colours {
    /// Around the card (the host's window background).
    pub background: u32,
    /// The card.
    pub surface: u32,
    pub border: u32,
    /// The bars and the meters' fill.
    pub bar: u32,
    /// The bars' foot and the meters' track.
    pub bar_low: u32,
    /// The peak marks.
    pub peak: u32,
    /// A meter near full scale.
    pub hot: u32,
}

impl Colours {
    /// Latheport's light theme.
    pub const LIGHT: Colours = Colours { background: 0xf7f7f8, surface: 0xffffff, border: 0xd4d4d8, bar: 0xc2410c, bar_low: 0xfff1e8, peak: 0x18181b, hot: 0xdc2626 };
    /// Latheport's dark theme.
    pub const DARK: Colours = Colours { background: 0x18181b, surface: 0x232326, border: 0x3f3f46, bar: 0xf0915a, bar_low: 0x3d2b23, peak: 0xf4f4f5, hot: 0xf87171 };

    fn rgb(c: u32) -> [f32; 4] {
        [((c >> 16) & 255) as f32 / 255.0, ((c >> 8) & 255) as f32 / 255.0, (c & 255) as f32 / 255.0, 1.0]
    }
}

// ---- the analysis ------------------------------------------------------------------------------------------------
/// Band centres: 1 kHz times 2^(k / per_octave), from the first at or above 50 Hz to the last at or below 16 kHz.
pub fn centres(per_octave: u32) -> Vec<f64> {
    let b = per_octave as f64;
    let lo = (b * (LOW_HZ / 1000.0).log2()).ceil() as i32;
    let hi = (b * (HIGH_HZ / 1000.0).log2() + 1e-9).floor() as i32;
    (lo..=hi).map(|k| 1000.0 * 2f64.powf(k as f64 / b)).collect()
}

/// How a band's level is found: the loudest FFT bin inside it, or (a band narrower than two bins, below about
/// 200 Hz) the spectrum evaluated at its centre (Goertzel), so neighbouring narrow bands don't share a bin.
#[derive(Clone, Copy, Debug)]
enum Band {
    Bins(usize, usize),
    Tone(f64),
}

pub struct Analyser {
    pub rate: f64,
    pub per_octave: u32,
    pub centres: Vec<f64>,
    plan: Vec<Band>,
    fft: RealFft,
    window: Vec<f32>,
    wsum: f64,
    x: Vec<f32>,
    re: Vec<f32>,
    im: Vec<f32>,
}

impl Analyser {
    pub fn new(rate: u32, per_octave: u32) -> Analyser {
        let rate = rate.max(8000) as f64;
        let n = FFT_N;
        let window: Vec<f32> = (0..n).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()) as f32).collect();
        let wsum = window.iter().map(|&w| w as f64).sum();
        let df = rate / n as f64;
        let centres: Vec<f64> = centres(per_octave).into_iter().filter(|&c| c < rate * 0.45).collect();
        let half = 2f64.powf(0.5 / per_octave as f64);
        let plan = centres
            .iter()
            .map(|&c| {
                let (lo, hi) = (c / half, c * half);
                if hi - lo < 2.0 * df {
                    Band::Tone(2.0 * (2.0 * std::f64::consts::PI * c / rate).cos())
                } else {
                    let first = (lo / df).ceil() as usize;
                    let last = ((hi / df).ceil() as usize).saturating_sub(1).max(first).min(n / 2);
                    Band::Bins(first, last)
                }
            })
            .collect();
        Analyser { rate, per_octave, centres, plan, fft: RealFft::new(n), window, wsum, x: vec![0.0; n], re: vec![0.0; n / 2 + 1], im: vec![0.0; n / 2 + 1] }
    }

    /// A band's edges (Hz): a 1/per_octave octave around its centre.
    pub fn edges(&self, i: usize) -> (f64, f64) {
        let half = 2f64.powf(0.5 / self.per_octave as f64);
        (self.centres[i] / half, self.centres[i] * half)
    }

    /// The level of every band (dB; 0 is a full-scale sine) over the last FFT_N samples of `mono`.
    pub fn bands(&mut self, mono: &[f32], out: &mut Vec<f64>) {
        let n = FFT_N;
        let src = &mono[mono.len().saturating_sub(n)..];
        let pad = n - src.len();
        for (i, x) in self.x.iter_mut().enumerate() {
            *x = if i < pad { 0.0 } else { src[i - pad] * self.window[i] };
        }
        let scale = 2.0 / self.wsum;
        out.clear();
        let mut bins_done = false;
        for b in &self.plan {
            let mag = match *b {
                Band::Tone(coeff) => {
                    let (mut s1, mut s2) = (0.0f64, 0.0f64);
                    for &v in &self.x {
                        let s = v as f64 + coeff * s1 - s2;
                        s2 = s1;
                        s1 = s;
                    }
                    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt()
                }
                Band::Bins(lo, hi) => {
                    if !bins_done {
                        self.fft.forward(&self.x, &mut self.re, &mut self.im);
                        bins_done = true;
                    }
                    (lo..=hi).map(|k| (self.re[k] as f64).hypot(self.im[k] as f64)).fold(0.0, f64::max)
                }
            };
            out.push(db(mag * scale));
        }
    }
}

fn db(v: f64) -> f64 {
    if v > 1e-10 {
        20.0 * v.log10()
    } else {
        -200.0
    }
}

/// The peak of each channel over the last `frames` frames of `data` (interleaved), in dBFS.
pub fn peaks(data: &[f32], channels: usize, frames: usize, out: &mut Vec<f64>) {
    let ch = channels.max(1);
    let total = data.len() / ch;
    let from = total.saturating_sub(frames);
    out.clear();
    for c in 0..ch {
        let p = (from..total).map(|i| data[i * ch + c].abs()).fold(0.0f32, f32::max);
        out.push(db(p as f64));
    }
}

/// What is on screen: each value rises at once and falls at a steady rate; the peaks wait, then fall.
#[derive(Default)]
pub struct Display {
    pub level: Vec<f32>,
    pub peak: Vec<f32>,
    held: Vec<f64>,
}

impl Display {
    /// `fall`: share of the height per second; `hold`: seconds a peak stays; `peak_fall`: its rate after.
    pub fn step(&mut self, target: &[f32], dt: f64, fall: f32, hold: f64, peak_fall: f32) {
        if self.level.len() != target.len() {
            self.level = vec![0.0; target.len()];
            self.peak = vec![0.0; target.len()];
            self.held = vec![0.0; target.len()];
        }
        let dt = dt.clamp(0.0, 0.25);
        for (i, &t) in target.iter().enumerate() {
            let t = t.clamp(0.0, 1.0);
            self.level[i] = t.max(self.level[i] - fall * dt as f32);
            if t >= self.peak[i] {
                self.peak[i] = t;
                self.held[i] = 0.0;
            } else {
                self.held[i] += dt;
                if self.held[i] > hold {
                    self.peak[i] = (self.peak[i] - peak_fall * dt as f32).max(self.level[i]);
                }
            }
        }
    }
}

// ---- control from the C interface ---------------------------------------------------------------------------------
/// One frame drawn, for rp_visual_log.
#[derive(Clone, Copy, Debug, Default)]
pub struct Frame {
    pub n: u64,
    /// The swap chain's present count for it.
    pub present: u32,
    /// Performance-counter seconds when it was drawn, and the sound clock's media time then.
    pub draw_qpc: f64,
    pub media: f64,
    /// The media time the drawn sound ends at: the device position, plus the time to the screen and half a period.
    pub content: f64,
    /// The look-ahead used (seconds).
    pub ahead: f64,
    /// The loudest channel's peak over the frame's own stretch of sound (dBFS), and the loudest band (dB).
    pub peak_db: f64,
    pub band_db: f64,
    /// When DXGI says it reached the screen (performance-counter seconds; 0 until known).
    pub shown_qpc: f64,
    pub playing: bool,
}

#[derive(Default)]
pub struct Stats {
    pub frames: u64,
    /// Frames drawn while not playing (a style, colour or size change while paused).
    pub redraws: u64,
    pub adapter: String,
    pub size: (u32, u32),
    /// Where the bars or meters are drawn (left, top, right, bottom; pixels).
    pub inner: [f32; 4],
    pub rate: u32,
    pub channels: u32,
    pub per_octave: u32,
    pub centres: Vec<f64>,
    pub bands_db: Vec<f64>,
    pub levels_db: Vec<f64>,
    pub ahead: f64,
    pub shown_known: u64,
    pub drawing: bool,
    pub error: String,
}

/// A session's visualizer: what the host set, read by the drawing thread.
pub struct Ctl {
    pub hwnd: AtomicIsize,
    /// With HOST: the size (pixels) and the scale (1 at 96 DPI).
    pub size: Mutex<(u32, u32, f32)>,
    pub style: AtomicI32,
    /// Light, dark, and which (THEME_SYSTEM follows Windows' app theme).
    pub colours: Mutex<(Colours, Colours, i32)>,
    /// Bumped by every change from the host (a paused visualizer draws once for it).
    pub gen: AtomicU64,
    pub stop: AtomicBool,
    pub kick: Event,
    pub flags: u32,
    pub stats: Mutex<Stats>,
    pub log: Mutex<VecDeque<Frame>>,
    snap: Mutex<Option<mpsc::Sender<Snapshot>>>,
}

/// A frame read back for rp_visual_snapshot: width, height and BGRA pixels, or why not.
type Snapshot = Result<(u32, u32, Vec<u8>), String>;

impl Ctl {
    pub fn new(hwnd: HWND, flags: u32) -> Ctl {
        Ctl {
            hwnd: AtomicIsize::new(hwnd),
            size: Mutex::new((0, 0, 1.0)),
            style: AtomicI32::new(BARS),
            colours: Mutex::new((Colours::LIGHT, Colours::DARK, THEME_SYSTEM)),
            gen: AtomicU64::new(1),
            stop: AtomicBool::new(false),
            kick: Event::new(),
            flags,
            stats: Mutex::new(Stats::default()),
            log: Mutex::new(VecDeque::new()),
            snap: Mutex::new(None),
        }
    }

    pub fn changed(&self) {
        self.gen.fetch_add(1, Ordering::AcqRel);
        self.kick.set();
    }

    /// The next frame drawn, as BGRA (width, height, pixels): one frame is drawn for it even while paused.
    pub fn snapshot(&self, timeout: std::time::Duration) -> Result<(u32, u32, Vec<u8>), String> {
        let (tx, rx) = mpsc::channel();
        *self.snap.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        self.changed();
        rx.recv_timeout(timeout).map_err(|_| "no frame was drawn (the window is hidden, or the style is off)".to_string())?
    }

    pub fn stats_json(&self) -> String {
        let s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let list = |v: &[f64], d: usize| v.iter().map(|x| format!("{x:.d$}")).collect::<Vec<_>>().join(",");
        format!(
            "{{\"style\":{},\"frames\":{},\"redraws\":{},\"drawing\":{},\"adapter\":{},\"width\":{},\"height\":{},\"inner\":[{:.1},{:.1},{:.1},{:.1}],\"rate\":{},\"channels\":{},\
             \"per_octave\":{},\"centres\":[{}],\"bands_db\":[{}],\"levels_db\":[{}],\"ahead_ms\":{:.2},\"shown_known\":{},\"error\":{}}}",
            self.style.load(Ordering::Acquire),
            s.frames,
            s.redraws,
            s.drawing,
            crate::json_str(&s.adapter),
            s.size.0,
            s.size.1,
            s.inner[0],
            s.inner[1],
            s.inner[2],
            s.inner[3],
            s.rate,
            s.channels,
            s.per_octave,
            list(&s.centres, 2),
            list(&s.bands_db.iter().map(|v| v.max(-200.0)).collect::<Vec<_>>(), 2),
            list(&s.levels_db.iter().map(|v| v.max(-200.0)).collect::<Vec<_>>(), 2),
            s.ahead * 1000.0,
            s.shown_known,
            crate::json_str(&s.error),
        )
    }

    /// The frames logged (with LOG), one JSON object a line, oldest first; the log is emptied.
    pub fn take_log(&self) -> String {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        // the newest frames may still learn when they were shown: they stay
        let keep = log.iter().rev().take_while(|f| f.shown_qpc == 0.0 && f.present != 0).count().min(8);
        let n = log.len() - keep;
        for f in log.drain(..n) {
            out.push_str(&format!(
                "{{\"n\":{},\"present\":{},\"draw_qpc\":{:.6},\"media\":{:.6},\"content\":{:.6},\"ahead\":{:.6},\"peak_db\":{:.2},\"band_db\":{:.2},\"shown_qpc\":{:.6},\"playing\":{}}}\n",
                f.n,
                f.present,
                f.draw_qpc,
                f.media,
                f.content,
                f.ahead,
                f.peak_db.max(-200.0),
                f.band_db.max(-200.0),
                f.shown_qpc,
                f.playing
            ));
        }
        out
    }
}

// ---- the drawing -------------------------------------------------------------------------------------------------
/// The pixel shader's constant buffer (`Visual` in shaders/visual.hlsl).
#[repr(C)]
#[derive(Clone, Copy)]
struct Cb {
    size: [f32; 4],
    card: [f32; 4],
    inner: [f32; 4],
    misc: [f32; 4],
    colours: [[f32; 4]; 7],
    values: [[f32; 4]; MAX_VALUES],
}

struct Painter {
    vs: Com,
    ps: Com,
    cb: Com,
    staging: Com,
    staging_size: (u32, u32),
    swap: Com,
    output: Com,
    size: (u32, u32),
    hwnd: HWND,
    qpc_freq: f64,
    /// Last, so it is dropped after everything made on it (it goes back to the pool).
    dev: render::Device,
}

type Hr = Result<(), String>;

fn check(hr: i32, what: &str) -> Hr {
    if hr < 0 {
        Err(format!("{what} failed ({:#x})", hr as u32))
    } else {
        Ok(())
    }
}

/// Where the frames go: a window, or (HOST) memory.
enum Canvas {
    Window(Painter),
    Memory(u32, u32),
}

impl Canvas {
    fn new(hwnd: HWND, host: bool) -> Result<Canvas, String> {
        if host {
            return Ok(Canvas::Memory(0, 0));
        }
        Painter::new(hwnd).map(Canvas::Window)
    }

    fn adapter(&self) -> String {
        match self {
            Canvas::Window(p) => p.dev.adapter.clone(),
            Canvas::Memory(..) => "the processor".into(),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Canvas::Window(p) => p.size,
            Canvas::Memory(w, h) => (*w, *h),
        }
    }

    fn hwnd(&self) -> HWND {
        match self {
            Canvas::Window(p) => p.hwnd,
            Canvas::Memory(..) => 0,
        }
    }

    fn resize(&mut self, w: u32, h: u32) -> Hr {
        match self {
            Canvas::Window(p) => return p.resize(w, h),
            Canvas::Memory(pw, ph) => (*pw, *ph) = (w, h),
        }
        Ok(())
    }

    fn wait_vblank(&mut self) -> bool {
        match self {
            Canvas::Window(p) => p.wait_vblank(),
            Canvas::Memory(..) => false,
        }
    }

    fn draw(&mut self, cb: &Cb, read: bool) -> Result<(u32, Option<Vec<u8>>), String> {
        match self {
            Canvas::Window(p) => p.draw(cb, read),
            Canvas::Memory(w, h) => Ok((0, read.then(|| crate::cpu3d::shade::visual(cb.numbers(), *w as usize, *h as usize)))),
        }
    }

    fn shown(&self) -> Option<(u32, f64)> {
        match self {
            Canvas::Window(p) => p.shown(),
            Canvas::Memory(..) => None,
        }
    }
}

impl Cb {
    fn numbers(&self) -> &[f32] {
        // SAFETY: the structure is floats only, without gaps
        unsafe { std::slice::from_raw_parts((self as *const Cb).cast(), std::mem::size_of::<Cb>() / 4) }
    }
}

impl Painter {
    fn new(hwnd: HWND) -> Result<Painter, String> {
        let mut p = Painter::bare(hwnd)?;
        let (w, h) = render::client_size(hwnd);
        p.attach(w, h)?;
        Ok(p)
    }

    /// What it draws with, and nothing to draw into yet.
    fn bare(hwnd: HWND) -> Result<Painter, String> {
        // a device of its own kind (no video decoding: the pool keeps it apart from the video's)
        let dev = render::create_device(flags::NO_VIDEO_SUPPORT, &|_| {})?;
        let (mut vs, mut ps, mut cb) = (Com::null(), Com::null(), Com::null());
        // SAFETY: ID3D11Device methods with valid bytecode and descriptions
        unsafe {
            let make_vs: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 = dev.device.method(slot::DEV_CREATE_VERTEX_SHADER);
            check(make_vs(dev.device.0, VS.as_ptr(), VS.len(), null_mut(), &mut vs.0), "CreateVertexShader (visualizer)")?;
            let make_ps: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 = dev.device.method(slot::DEV_CREATE_PIXEL_SHADER);
            check(make_ps(dev.device.0, PS.as_ptr(), PS.len(), null_mut(), &mut ps.0), "CreatePixelShader (visualizer)")?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Cb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_BUFFER_DESC, *const D3D11_SUBRESOURCE_DATA, *mut *mut c_void) -> i32 = dev.device.method(slot::DEV_CREATE_BUFFER);
            check(make(dev.device.0, &desc, null(), &mut cb.0), "CreateBuffer (visualizer)")?;
        }
        let (mut c, mut f) = (0i64, 0i64);
        // SAFETY: two out-parameters
        unsafe {
            QueryPerformanceCounter(&mut c);
            QueryPerformanceFrequency(&mut f);
        }
        Ok(Painter { vs, ps, cb, staging: Com::null(), staging_size: (0, 0), swap: Com::null(), output: Com::null(), size: (0, 0), hwnd, qpc_freq: f.max(1) as f64, dev })
    }

    fn attach(&mut self, w: u32, h: u32) -> Hr {
        let (w, h) = (w.max(1), h.max(1));
        // SAFETY: DXGI methods on live objects with valid descriptions
        unsafe {
            let dxgi_device = self.dev.device.query(&IID_IDXGIDEVICE).map_err(|hr| format!("IDXGIDevice ({hr:#x})"))?;
            if let Ok(d1) = self.dev.device.query(&IID_IDXGIDEVICE1) {
                let latency: unsafe extern "system" fn(*mut c_void, u32) -> i32 = d1.method(slot::DXGIDEV1_SET_MAXIMUM_FRAME_LATENCY);
                latency(d1.0, 1);
            }
            let mut adapter = Com::null();
            let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = dxgi_device.method(slot::DXGIDEV_GET_ADAPTER);
            check(get_adapter(dxgi_device.0, &mut adapter.0), "GetAdapter")?;
            let mut factory = Com::null();
            let parent: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = adapter.method(slot::OBJ_GET_PARENT);
            check(parent(adapter.0, &IID_IDXGIFACTORY2, &mut factory.0), "IDXGIFactory2")?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: 0,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let make: unsafe extern "system" fn(*mut c_void, *mut c_void, HWND, *const DXGI_SWAP_CHAIN_DESC1, *const c_void, *mut c_void, *mut *mut c_void) -> i32 =
                factory.method(slot::FAC_CREATE_SWAP_CHAIN_FOR_HWND);
            check(make(factory.0, self.dev.device.0, self.hwnd, &desc, null(), null_mut(), &mut self.swap.0), "CreateSwapChainForHwnd (visualizer)")?;
            let assoc: unsafe extern "system" fn(*mut c_void, HWND, u32) -> i32 = factory.method(slot::FAC_MAKE_WINDOW_ASSOCIATION);
            assoc(factory.0, self.hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        self.size = (w, h);
        Ok(())
    }

    fn resize(&mut self, w: u32, h: u32) -> Hr {
        let (w, h) = (w.max(1), h.max(1));
        if (w, h) == self.size {
            return Ok(());
        }
        // SAFETY: no view of the back buffers is alive here (draw drops its view before returning)
        unsafe {
            let clear_state: unsafe extern "system" fn(*mut c_void) = self.dev.context.method(slot::CTX_CLEAR_STATE);
            clear_state(self.dev.context.0);
            let flush: unsafe extern "system" fn(*mut c_void) = self.dev.context.method(slot::CTX_FLUSH);
            flush(self.dev.context.0);
            let resize: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> i32 = self.swap.method(slot::SC_RESIZE_BUFFERS);
            check(resize(self.swap.0, 0, w, h, 0, 0), "ResizeBuffers (visualizer)")?;
        }
        self.output = Com::null();
        self.size = (w, h);
        Ok(())
    }

    fn wait_vblank(&mut self) -> bool {
        // SAFETY: IDXGISwapChain::GetContainingOutput and IDXGIOutput::WaitForVBlank on live objects
        unsafe {
            if self.output.is_null() {
                let get: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = self.swap.method(slot::SC_GET_CONTAINING_OUTPUT);
                let mut o = Com::null();
                if get(self.swap.0, &mut o.0) >= 0 {
                    self.output = o;
                }
            }
            if self.output.is_null() {
                return false;
            }
            let wait: unsafe extern "system" fn(*mut c_void) -> i32 = self.output.method(slot::OUTPUT_WAIT_FOR_VBLANK);
            wait(self.output.0) >= 0
        }
    }

    /// Draws one frame from `cb` and presents it on the next vertical blank; the frame as BGRA when `read`.
    /// Returns the present count DXGI gave it (0 when it can't say).
    fn draw(&mut self, cb: &Cb, read: bool) -> Result<(u32, Option<Vec<u8>>), String> {
        let mut pixels = None;
        // SAFETY: swap chain and device context methods on live objects
        unsafe {
            let mut buffer = Com::null();
            let get: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> i32 = self.swap.method(slot::SC_GET_BUFFER);
            check(get(self.swap.0, 0, &IID_ID3D11TEXTURE2D, &mut buffer.0), "GetBuffer (visualizer)")?;
            let rtv = self.paint(cb, &buffer)?;
            if read {
                pixels = Some(read_back(&self.dev, &mut self.staging, &mut self.staging_size, self.size, &buffer)?);
            }
            let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.swap.method(slot::SC_PRESENT);
            check(present(self.swap.0, 1, 0), "Present (visualizer)")?;
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = self.dev.context.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(self.dev.context.0, 0, null(), null_mut());
            drop(rtv);
            let last: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = self.swap.method(slot::SC_GET_LAST_PRESENT_COUNT);
            let mut count = 0u32;
            if last(self.swap.0, &mut count) < 0 {
                count = 0;
            }
            Ok((count, pixels))
        }
    }

    /// Draws the frame `cb` says into `buffer` (a texture of this size); its view, still set.
    fn paint(&self, cb: &Cb, buffer: &Com) -> Result<Com, String> {
        let (dev, ctx) = (&self.dev.device, &self.dev.context);
        // SAFETY: device context methods on objects made by this device; arrays live across each call; the
        // mapped constant buffer is written within its size
        unsafe {
            let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 = ctx.method(slot::CTX_MAP);
            let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = ctx.method(slot::CTX_UNMAP);
            let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
            check(map(ctx.0, self.cb.0, 0, D3D11_MAP_WRITE_DISCARD, 0, &mut m), "Map (visualizer)")?;
            if !m.pData.is_null() {
                std::ptr::copy_nonoverlapping(cb as *const Cb as *const u8, m.pData as *mut u8, std::mem::size_of::<Cb>());
            }
            unmap(ctx.0, self.cb.0, 0);
            let mut rtv = Com::null();
            let make_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 = dev.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
            check(make_rtv(dev.0, buffer.0, null(), &mut rtv.0), "CreateRenderTargetView (visualizer)")?;
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 1, &rtv.0, null_mut());
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: self.size.0 as f32, Height: self.size.1 as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            let viewports: unsafe extern "system" fn(*mut c_void, u32, *const D3D11_VIEWPORT) = ctx.method(slot::CTX_RS_SET_VIEWPORTS);
            viewports(ctx.0, 1, &vp);
            let topology: unsafe extern "system" fn(*mut c_void, u32) = ctx.method(slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY);
            topology(ctx.0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let layout: unsafe extern "system" fn(*mut c_void, *mut c_void) = ctx.method(slot::CTX_IA_SET_INPUT_LAYOUT);
            layout(ctx.0, null_mut());
            let vs: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_VS_SET_SHADER);
            vs(ctx.0, self.vs.0, null(), 0);
            let ps: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_PS_SET_SHADER);
            ps(ctx.0, self.ps.0, null(), 0);
            let cbs: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_CONSTANT_BUFFERS);
            cbs(ctx.0, 0, 1, &self.cb.0);
            let draw: unsafe extern "system" fn(*mut c_void, u32, u32) = ctx.method(slot::CTX_DRAW);
            draw(ctx.0, 3, 0);
            Ok(rtv)
        }
    }

    /// The latest present that reached the screen: (its present count, performance-counter seconds).
    fn shown(&self) -> Option<(u32, f64)> {
        let mut s = DXGI_FRAME_STATISTICS { PresentCount: 0, PresentRefreshCount: 0, SyncRefreshCount: 0, SyncQPCTime: 0, SyncGPUTime: 0 };
        // SAFETY: one out-parameter of the documented layout
        let r = unsafe {
            let get: unsafe extern "system" fn(*mut c_void, *mut DXGI_FRAME_STATISTICS) -> i32 = self.swap.method(slot::SC_GET_FRAME_STATISTICS);
            get(self.swap.0, &mut s)
        };
        (r >= 0 && s.SyncQPCTime > 0).then(|| (s.PresentCount, s.SyncQPCTime as f64 / self.qpc_freq))
    }
}

/// The back buffer's pixels (BGRA, rows top down, no padding), through a staging texture.
unsafe fn read_back(d: &render::Device, staging: &mut Com, staging_size: &mut (u32, u32), size: (u32, u32), buffer: &Com) -> Result<Vec<u8>, String> {
    let (w, h) = size;
    let (dev, ctx) = (&d.device, &d.context);
    if staging.is_null() || *staging_size != (w, h) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ,
            MiscFlags: 0,
        };
        let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 = dev.method(slot::DEV_CREATE_TEXTURE2D);
        let mut t = Com::null();
        check(make(dev.0, &desc, null(), &mut t.0), "CreateTexture2D (visualizer snapshot)")?;
        *staging = t;
        *staging_size = (w, h);
    }
    let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, *mut c_void, u32, *const c_void) = ctx.method(slot::CTX_COPY_SUBRESOURCE_REGION);
    copy(ctx.0, staging.0, 0, 0, 0, 0, buffer.0, 0, null());
    let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 = ctx.method(slot::CTX_MAP);
    let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = ctx.method(slot::CTX_UNMAP);
    let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
    check(map(ctx.0, staging.0, 0, D3D11_MAP_READ, 0, &mut m), "Map (visualizer snapshot)")?;
    let row = w as usize * 4;
    let mut out = vec![0u8; row * h as usize];
    if !m.pData.is_null() && m.RowPitch as usize >= row {
        for y in 0..h as usize {
            let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
            out[y * row..(y + 1) * row].copy_from_slice(src);
        }
    }
    unmap(ctx.0, staging.0, 0);
    Ok(out)
}

/// Whether the file is playing (not paused, stopped, ended or failed, and its first sound is out).
fn playing(s: &Shared) -> bool {
    if !s.presented() || s.error.lock().map(|e| e.is_some()).unwrap_or(true) {
        return false;
    }
    s.stats.lock().map(|st| !st.paused && !st.ended && !st.stopped).unwrap_or(false)
}

/// Whether `hwnd` is a window on screen: it and its parents shown, its top-level window not minimised.
fn visible(hwnd: HWND) -> bool {
    // SAFETY: plain queries on a window handle (a stale one gives 0)
    unsafe { hwnd != 0 && IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 && IsIconic(GetAncestor(hwnd, GA_ROOT)) == 0 }
}

/// Where things go in a window of `w` x `h` at DPI scale `s`: (card, inner) as left, top, right, bottom.
fn layout(w: f32, h: f32, s: f32) -> ([f32; 4], [f32; 4]) {
    let card = [0.5, 0.5, w - 0.5, h - 0.5];
    let pad = (20.0 * s).min(w * 0.08).min(h * 0.12);
    ([card[0], card[1], card[2], card[3]], [pad, pad * 1.2, w - pad, h - pad])
}

/// Bands per octave for a window of inner width `w` at scale `s`: 1/6 octave when every bar gets 8 pixels or
/// more (at 96 DPI), else 1/3.
fn per_octave_for(w: f32, s: f32) -> u32 {
    if w >= centres(6).len() as f32 * 8.0 * s {
        6
    } else {
        3
    }
}

/// The drawing thread (one a visualizer; ends when `ctl.stop` is set).
pub fn run(ctl: Arc<Ctl>, win: Arc<Win>) {
    // SAFETY: joins this thread to the multithreaded apartment (the sound clock is called from here)
    unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED) };
    let timer = Timer::new();
    let mut painter: Option<Canvas> = None;
    let host = ctl.flags & HOST != 0;
    let mut seen_gen = 0u64;
    let mut tapped: Option<Arc<Sound>> = None;
    let mut an: Option<Analyser> = None;
    let mut disp = Display::default();
    let mut buf: Vec<f32> = Vec::new();
    let mut mono: Vec<f32> = Vec::new();
    let mut bands: Vec<f64> = Vec::new();
    let mut levels: Vec<f64> = Vec::new();
    let mut target: Vec<f32> = Vec::new();
    let mut last_draw: Option<f64> = None;
    let mut last_style = OFF;
    let mut ahead = 1.0 / 60.0;
    let mut n = 0u64;
    let mut failed_at: Option<f64> = None;
    while !ctl.stop.load(Ordering::Acquire) {
        let hwnd = ctl.hwnd.load(Ordering::Acquire);
        let style = ctl.style.load(Ordering::Acquire);
        let gen = ctl.gen.load(Ordering::Acquire);
        let shared = win.shared();
        let snd = if style == OFF { None } else { shared.as_ref().and_then(|s| s.tap()) };
        // the writer keeps the sound for the tap only while it is read
        if tapped.as_ref().map(Arc::as_ptr) != snd.as_ref().map(Arc::as_ptr) {
            if let Some(old) = tapped.take() {
                old.tapping.store(false, Ordering::Release);
            }
            if let Some(new) = &snd {
                new.tapping.store(true, Ordering::Release);
            }
            tapped = snd.clone();
        }
        let is_playing = snd.is_some() && shared.as_deref().is_some_and(playing);
        let given = *ctl.size.lock().unwrap_or_else(|e| e.into_inner());
        let shown = (host || visible(hwnd)) && style != OFF;
        let size = match shown {
            true if host => (given.0, given.1),
            true => render::client_size(hwnd),
            false => (0, 0),
        };
        let snap_wanted = ctl.snap.lock().map(|s| s.is_some()).unwrap_or(false);
        let changed = gen != seen_gen || style != last_style || painter.as_ref().is_some_and(|p| p.size() != (size.0.max(1), size.1.max(1)) || p.hwnd() != hwnd);
        if let Ok(mut s) = ctl.stats.lock() {
            s.drawing = shown && is_playing && (!host || last_draw.is_some_and(|t| qpc_seconds() - t < 0.5));
        }
        if !shown || size.0 == 0 || size.1 == 0 || (!snap_wanted && (host || !is_playing && !changed)) {
            // nothing to draw: no work for the graphics card until something changes (checked 20 times a second)
            if !(host && is_playing) {
                last_draw = None;
            }
            timer.wait_or(0.05, &ctl.kick);
            continue;
        }
        if failed_at.is_some_and(|t| qpc_seconds() - t < 1.0) {
            timer.wait_or(0.05, &ctl.kick);
            continue;
        }
        if painter.as_ref().is_some_and(|p| p.hwnd() != hwnd) {
            painter = None;
        }
        if painter.is_none() {
            match Canvas::new(hwnd, host) {
                Ok(p) => {
                    if let Ok(mut s) = ctl.stats.lock() {
                        s.adapter = p.adapter();
                        s.error.clear();
                    }
                    painter = Some(p);
                }
                Err(e) => {
                    if let Ok(mut s) = ctl.stats.lock() {
                        s.error = e;
                    }
                    failed_at = Some(qpc_seconds());
                    continue;
                }
            }
        }
        let Some(p) = painter.as_mut() else { continue };
        if let Err(e) = p.resize(size.0, size.1) {
            if let Ok(mut s) = ctl.stats.lock() {
                s.error = e;
            }
            painter = None;
            failed_at = Some(qpc_seconds());
            continue;
        }
        seen_gen = gen;
        if host {
            // at most 60 a second, however soon the next one is asked for
            while let Some(wait) = last_draw.map(|t| t + 1.0 / 60.0 - qpc_seconds()).filter(|&w| w > 0.0005 && is_playing && !ctl.stop.load(Ordering::Acquire)) {
                std::thread::sleep(std::time::Duration::from_secs_f64(wait.min(0.02)));
            }
        } else if is_playing {
            // on the vertical blank (a fast monitor is drawn for every other one)
            let mut waited = p.wait_vblank();
            while waited && last_draw.is_some_and(|t| qpc_seconds() - t < MIN_PERIOD) {
                waited = p.wait_vblank();
            }
            if !waited {
                timer.wait_or(1.0 / 60.0, &ctl.kick);
            }
        }
        let now = qpc_seconds();
        let dt = last_draw.map_or(1.0 / 60.0, |t| now - t);
        // the sound: the frame stays on screen for about a period from the moment it gets there (`ahead` from now);
        // it shows the stretch of sound around that moment, so the window ends half a period after it
        let period = dt.clamp(1.0 / 240.0, 0.05);
        let lead = ahead + period / 2.0;
        let (rate, ch) = snd.as_ref().map_or((48000, 2), |s| (s.rate, s.format.channels.max(1)));
        let ch = ch as usize;
        buf.resize(FFT_N * ch, 0.0);
        let read = match &snd {
            Some(s) => s.tap_read(lead, &mut buf),
            None => {
                buf.iter_mut().for_each(|v| *v = 0.0);
                Default::default()
            }
        };
        peaks(&buf, ch, ((period * rate as f64).round() as usize).max(1), &mut levels);
        let (w, h) = (p.size().0 as f32, p.size().1 as f32);
        // SAFETY: a plain query on a live window
        let scale = if host { given.2 } else { (unsafe { GetDpiForWindow(hwnd) }.max(96) as f32) / 96.0 };
        let (card, inner) = layout(w, h, scale);
        let mut band_max = -200.0f64;
        let count = if style == BARS {
            let po = per_octave_for(inner[2] - inner[0], scale);
            if an.as_ref().is_none_or(|a| a.rate != rate.max(8000) as f64 || a.per_octave != po) {
                an = Some(Analyser::new(rate, po));
            }
            let a = an.as_mut().expect("made just above");
            mono.clear();
            mono.extend(buf.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
            a.bands(&mono, &mut bands);
            band_max = bands.iter().copied().fold(-200.0, f64::max);
            target.clear();
            target.extend(bands.iter().map(|&d| ((d - FLOOR_DB) / (TOP_DB - FLOOR_DB)).clamp(0.0, 1.0) as f32));
            target.len().min(MAX_VALUES)
        } else {
            target.clear();
            target.extend(levels.iter().take(8).map(|&d| ((d - METER_FLOOR_DB) / -METER_FLOOR_DB).clamp(0.0, 1.0) as f32));
            target.len()
        };
        if style != last_style || !is_playing {
            // a new style, or a redraw while paused: the values as they are, no falling
            disp = Display::default();
            disp.step(&target, 0.0, 0.0, 0.0, 0.0);
        } else if style == BARS {
            disp.step(&target, dt, 1.6, 0.5, 0.9);
        } else {
            disp.step(&target, dt, 0.6, 1.5, 0.5);
        }
        last_style = style;
        let (light, dark, theme) = *ctl.colours.lock().unwrap_or_else(|e| e.into_inner());
        let dark_on = match theme {
            THEME_LIGHT => false,
            THEME_DARK => true,
            _ => crate::session::apps_dark(),
        };
        let c = if dark_on { dark } else { light };
        let mut cb = Cb {
            size: [w, h, style as f32, count as f32],
            card,
            inner,
            misc: [(16.0 * scale).min(h * 0.25), scale, if count > 40 { 0.28 } else { 0.22 }, ((HOT_DB - METER_FLOOR_DB) / -METER_FLOOR_DB) as f32],
            colours: [Colours::rgb(c.background), Colours::rgb(c.surface), Colours::rgb(c.border), Colours::rgb(c.bar), Colours::rgb(c.bar_low), Colours::rgb(c.peak), Colours::rgb(c.hot)],
            values: [[0.0; 4]; MAX_VALUES],
        };
        for i in 0..count {
            cb.values[i] = [disp.level[i], disp.peak[i], 0.0, 0.0];
        }
        let snap = if snap_wanted { ctl.snap.lock().ok().and_then(|mut s| s.take()) } else { None };
        let result = p.draw(&cb, snap.is_some());
        let (present, pixels) = match result {
            Ok(r) => r,
            Err(e) => {
                if let Some(tx) = snap {
                    let _ = tx.send(Err(e.clone()));
                }
                if let Ok(mut s) = ctl.stats.lock() {
                    s.error = e;
                }
                painter = None;
                failed_at = Some(qpc_seconds());
                continue;
            }
        };
        if let Some(tx) = snap {
            let _ = tx.send(Ok((p.size().0, p.size().1, pixels.unwrap_or_default())));
        }
        last_draw = Some(now);
        n += 1;
        // when the frames reached the screen: the look-ahead follows what is measured
        let shown_at = p.shown();
        let speed = shared.as_ref().map_or(1.0, |s| s.get_controls().speed);
        let peak_db = levels.iter().copied().fold(-200.0, f64::max);
        let mut known = 0;
        if let Ok(mut log) = ctl.log.lock() {
            if let Some((count_shown, qpc)) = shown_at {
                if let Some(f) = log.iter_mut().rev().find(|f| f.present == count_shown && f.shown_qpc == 0.0) {
                    f.shown_qpc = qpc;
                    known = 1;
                    if f.playing && qpc > f.draw_qpc {
                        ahead = (0.9 * ahead + 0.1 * (qpc - f.draw_qpc)).clamp(0.0, 0.1);
                    }
                }
            }
            log.push_back(Frame { n, present, draw_qpc: now, media: read.media, content: read.media + lead * speed, ahead, peak_db, band_db: band_max, shown_qpc: 0.0, playing: is_playing });
            let max = if ctl.flags & LOG != 0 { LOG_MAX } else { 16 };
            while log.len() > max {
                log.pop_front();
            }
        }
        if let Ok(mut s) = ctl.stats.lock() {
            s.frames += 1;
            if !is_playing {
                s.redraws += 1;
            }
            s.shown_known += known;
            s.size = p.size();
            s.inner = inner;
            s.rate = rate;
            s.channels = ch as u32;
            if style == BARS {
                if let Some(a) = &an {
                    s.per_octave = a.per_octave;
                    s.centres = a.centres.clone();
                }
                s.bands_db = bands.clone();
            }
            s.levels_db = levels.clone();
            s.ahead = ahead;
        }
    }
    if let Some(old) = tapped.take() {
        old.tapping.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: f64, amp: f64, n: usize) -> Vec<f32> {
        (0..n).map(|i| (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate).sin()) as f32).collect()
    }

    fn band_of(a: &Analyser, f: f64) -> usize {
        (0..a.centres.len()).find(|&i| {
            let (lo, hi) = a.edges(i);
            f >= lo && f < hi
        }).expect("a band holds it")
    }

    #[test]
    fn the_bands_are_sixth_octaves_centred_on_1_khz() {
        let c = centres(6);
        assert_eq!(c.len(), 50);
        assert!((c[0] - 55.68).abs() < 0.01 && (c[c.len() - 1] - 16000.0).abs() < 1e-6, "{} {}", c[0], c[c.len() - 1]);
        assert!(c.iter().any(|&f| (f - 1000.0).abs() < 1e-9));
        assert_eq!(centres(3).len(), 25);
    }

    #[test]
    fn a_sine_lights_its_own_band_and_its_neighbours_stay_low() {
        for rate in [44100u32, 48000] {
            let mut a = Analyser::new(rate, 6);
            let mut out = Vec::new();
            for (f, margin) in [(1000.0, 30.0), (100.0, 4.0), (5000.0, 30.0)] {
                a.bands(&sine(f, rate as f64, 0.5, FFT_N), &mut out);
                let k = band_of(&a, f);
                let best = (0..out.len()).max_by(|&i, &j| out[i].total_cmp(&out[j])).unwrap();
                assert_eq!(best, k, "{f} Hz at {rate}: loudest band {best} ({} Hz), expected {k}", a.centres[best]);
                // a sine of amplitude 0.5 reads -6 dB
                assert!((out[k] + 6.02).abs() < 1.5, "{f} Hz: {} dB", out[k]);
                for nb in [k - 1, k + 1] {
                    assert!(out[k] - out[nb] >= margin, "{f} Hz at {rate}: neighbour {nb} only {:.1} dB under", out[k] - out[nb]);
                }
            }
        }
    }

    #[test]
    fn the_control_a_neighbouring_band_is_not_the_loudest() {
        // graded against the wrong band, the same reading must fail
        let mut a = Analyser::new(48000, 6);
        let mut out = Vec::new();
        a.bands(&sine(1000.0, 48000.0, 0.5, FFT_N), &mut out);
        let best = (0..out.len()).max_by(|&i, &j| out[i].total_cmp(&out[j])).unwrap();
        assert_ne!(best, band_of(&a, 100.0));
        assert_ne!(best, band_of(&a, 1000.0) + 1);
    }

    #[test]
    fn peaks_read_each_channel() {
        let mut data = vec![0.0f32; 2 * 1000];
        data[2 * 990] = 0.5; // left, inside the last 20 frames
        data[2 * 10 + 1] = 1.0; // right, outside them
        let mut out = Vec::new();
        peaks(&data, 2, 20, &mut out);
        assert!((out[0] + 6.02).abs() < 0.01 && out[1] < -100.0, "{out:?}");
        peaks(&data, 2, 1000, &mut out);
        assert!(out[1].abs() < 0.01);
    }

    #[test]
    fn the_display_rises_at_once_falls_steadily_and_holds_peaks() {
        let mut d = Display::default();
        d.step(&[1.0], 0.0, 1.0, 0.5, 1.0);
        assert_eq!((d.level[0], d.peak[0]), (1.0, 1.0));
        d.step(&[0.0], 0.25, 1.0, 0.5, 1.0);
        assert!((d.level[0] - 0.75).abs() < 1e-6 && d.peak[0] == 1.0);
        d.step(&[0.0], 0.25, 1.0, 0.5, 1.0);
        assert!((d.level[0] - 0.5).abs() < 1e-6 && d.peak[0] == 1.0, "held for 0.5 s");
        d.step(&[0.0], 0.25, 1.0, 0.5, 1.0); // held 0.75 s: now falling
        assert!((d.level[0] - 0.25).abs() < 1e-6 && (d.peak[0] - 0.75).abs() < 1e-6, "{:?} {:?}", d.level, d.peak);
    }

    #[test]
    fn the_constant_buffer_matches_the_shader() {
        // shaders/visual.hlsl: 4 float4, 7 colours, 64 values
        assert_eq!(std::mem::size_of::<Cb>(), 16 * (4 + 7 + 64));
    }

    /// Frames of both styles, at several sizes and scales, their values made from `seed`.
    fn frames() -> Vec<Cb> {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut value = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32
        };
        let mut out = Vec::new();
        for (w, h, scale) in [(720.0f32, 400.0f32, 1.0f32), (1080.0, 600.0, 1.5), (161.0, 90.0, 1.0), (433.0, 257.0, 1.25), (24.0, 18.0, 2.0)] {
            for (style, count) in [(BARS, 50), (BARS, 25), (LEVELS, 2), (LEVELS, 8), (LEVELS, 1), (BARS, 0)] {
                let (card, inner) = layout(w, h, scale);
                let c = if count == 25 { Colours::DARK } else { Colours::LIGHT };
                let mut cb = Cb {
                    size: [w, h, style as f32, count as f32],
                    card,
                    inner,
                    misc: [(16.0 * scale).min(h * 0.25), scale, if count > 40 { 0.28 } else { 0.22 }, 0.9],
                    colours: [c.background, c.surface, c.border, c.bar, c.bar_low, c.peak, c.hot].map(Colours::rgb),
                    values: [[0.0; 4]; MAX_VALUES],
                };
                for v in &mut cb.values[..count] {
                    let level = value();
                    *v = [level, level + (1.0 - level) * value(), 0.0, 0.0];
                }
                if count > 8 {
                    cb.values[..4].copy_from_slice(&[[0.0; 4], [0.0, 1.0, 0.0, 0.0], [1.0, 1.0, 0.0, 0.0], [0.5, 0.503, 0.0, 0.0]]);
                }
                out.push(cb);
            }
        }
        out
    }

    #[test]
    #[cfg_attr(not(windows), ignore = "holds the processor's drawing against a graphics card's")]
    fn the_processor_draws_the_shaders_picture() {
        let mut p = Painter::bare(0).unwrap();
        for cb in frames() {
            let (w, h) = (cb.size[0] as u32, cb.size[1] as u32);
            p.size = (w, h);
            // SAFETY: a texture of this device's, drawn into and read
            let card = unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: 0,
                    BindFlags: D3D11_BIND_RENDER_TARGET,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 = p.dev.device.method(slot::DEV_CREATE_TEXTURE2D);
                let mut t = Com::null();
                check(make(p.dev.device.0, &desc, null(), &mut t.0), "CreateTexture2D").unwrap();
                p.paint(&cb, &t).unwrap();
                read_back(&p.dev, &mut p.staging, &mut p.staging_size, (w, h), &t).unwrap()
            };
            let ours = crate::cpu3d::shade::visual(cb.numbers(), w as usize, h as usize);
            let far = card.iter().zip(&ours).filter(|(a, b)| a.abs_diff(**b) > 1).count();
            let worst = card.iter().zip(&ours).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            println!("{w}x{h} style {} of {}: worst {worst}, {far} of {} past 1", cb.size[2], cb.size[3], ours.len());
            assert!(far * 2000 <= ours.len() && worst <= 8, "{w}x{h} style {} of {}: worst {worst}, {far} past 1", cb.size[2], cb.size[3]);
        }
    }

    #[test]
    #[ignore = "a measurement"]
    fn how_long_a_frame_takes_on_the_processor() {
        for cb in frames().iter().take(4) {
            let t = std::time::Instant::now();
            for _ in 0..10 {
                std::hint::black_box(crate::cpu3d::shade::visual(cb.numbers(), 720, 400));
            }
            println!("style {} of {}: {:.2} ms a frame", cb.size[2], cb.size[3], t.elapsed().as_secs_f64() * 100.0);
        }
    }
}
