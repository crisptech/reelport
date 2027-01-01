//! The video editor's picture: any number of layers (decoded video at a time of its own, stills, plain colours) laid over
//! each other on the graphics card, shown in a window or read back, always the same way for both.
//!
//! A stage holds one Direct3D device. Every clip decodes on it (player::Stream), so a picture goes from the decoder to the
//! stage without leaving the card. The stage itself is 16-bit floating point, its colours multiplied by their alpha.
use crate::dxva::check;
use crate::flags;
use crate::player::{self, Pic, Rhythm, Stream};
use crate::render::{self, Colour};
use crate::session::{fail, next_id, RP_E_ARG, RP_E_HANDLE, RP_E_IO, RP_E_STATE, RP_OK};
use crate::sys::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, OnceLock};

static VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/compose_vs.cso"));
static PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/compose_ps.cso"));
static PLANES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/planes_ps.cso"));

/// The largest side of a stage or a still.
const MOST: u32 = 16384;
/// Layers in one picture at most.
const MOST_LAYERS: usize = 4096;
/// What a layer's `what` says for the stage's own picture (when drawing into a still).
const ITSELF: u32 = u32::MAX;
/// Ways one picture changes into another.
const CHANGES: u32 = 10;
/// Blend modes, as in the photo editor (compose.hlsl's numbers).
const MODES: u32 = 27;
/// Farther ahead than this (seconds) a clip starts again at a keyframe instead of decoding its way there.
const LEAP: f64 = 1.5;
/// Pictures decoded ahead of the one shown.
const AHEAD: usize = 2;

const FLOATS: u32 = 10; // DXGI_FORMAT_R16G16B16A16_FLOAT
const WIDE: u32 = 2; // DXGI_FORMAT_R32G32B32A32_FLOAT
pub(crate) const CREATE_TEXTURE3D: usize = 6;

type Hr = Result<(), String>;

/// One layer (`rp_layer` in reelport.h).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Layer {
    /// A clip's or a still's number; 0: a plain colour.
    pub what: u32,
    pub blend: u32,
    /// The time in the clip, in seconds.
    pub time: f64,
    /// From the stage's pixels (x, y, 1) to the picture's 0 to 1, by rows.
    pub place: [f32; 9],
    pub mask_place: [f32; 9],
    pub crop: [f32; 4],
    pub colour: [f32; 4],
    pub opacity: f32,
    /// How far the edges are softened, in the stage's pixels.
    pub soft: f32,
    /// What is taken out: Cb, Cr, nearer than this is clear, farther than this stays; `key[3]` 0: nothing is.
    pub key: [f32; 4],
    pub spill: f32,
    /// A colour table's number, or 0.
    pub table: u32,
    /// A still whose alpha says where the layer shows, or 0; `mask_turned`: where it doesn't.
    pub mask: u32,
    pub mask_turned: u32,
    /// A second still of the same size, and how the first changes into it: kind (0: it doesn't), how far (0 to 1),
    /// softness, angle in radians.
    pub second: u32,
    pub change_kind: u32,
    pub change: [f32; 3],
    /// How much noise is taken out: its spread, of 0 to 1 (0: none is).
    pub clean: f32,
    /// The brightness (Y, 0 to 1) of the colour that is taken out: with it, what is half clear loses the colour's share too.
    pub key_light: f32,
}

/// compose.hlsl's constants.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Constants {
    place: [[f32; 4]; 3],
    mask_place: [[f32; 4]; 3],
    crop: [f32; 4],
    colour: [f32; 4],
    rows: [[f32; 4]; 3],
    uv_map: [f32; 4],
    how: [f32; 4],
    size: [f32; 4],
    key: [f32; 4],
    more: [f32; 4],
    change: [f32; 4],
}

#[repr(C)]
struct Texture3dDesc {
    width: u32,
    height: u32,
    depth: u32,
    mips: u32,
    format: u32,
    usage: u32,
    bind: u32,
    cpu: u32,
    misc: u32,
}

fn rows3(m: &[f32; 9]) -> [[f32; 4]; 3] {
    [[m[0], m[1], m[2], 0.0], [m[3], m[4], m[5], 0.0], [m[6], m[7], m[8], 0.0]]
}

struct Texture {
    tex: Com,
    view: Com,
    target: Com,
    size: (u32, u32),
    format: u32,
}

fn texture(device: &Com, size: (u32, u32), format: u32, bind: u32) -> Result<Texture, String> {
    // nothing binds a texture the processor reads
    let staging = bind == 0;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
        BindFlags: bind,
        CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ } else { 0 },
        MiscFlags: 0,
    };
    let mut t = Texture { tex: Com::null(), view: Com::null(), target: Com::null(), size, format };
    // SAFETY: ID3D11Device methods with a valid description; the views are of the texture just made
    unsafe {
        let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 = device.method(slot::DEV_CREATE_TEXTURE2D);
        check(make(device.0, &desc, null(), &mut t.tex.0), "CreateTexture2D (stage)")?;
        if bind & D3D11_BIND_SHADER_RESOURCE != 0 {
            let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 = device.method(slot::DEV_CREATE_SHADER_RESOURCE_VIEW);
            check(view(device.0, t.tex.0, null(), &mut t.view.0), "CreateShaderResourceView (stage)")?;
        }
        if bind & D3D11_BIND_RENDER_TARGET != 0 {
            let target: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 = device.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
            check(target(device.0, t.tex.0, null(), &mut t.target.0), "CreateRenderTargetView (stage)")?;
        }
    }
    Ok(t)
}

struct Clip {
    st: Stream,
    shown: Option<Pic>,
    slice: u32,
    /// The time of the file's first picture, once it was asked for something earlier.
    first: Option<f64>,
    /// The decoder's texture the views are of, and the picture's size the colours were worked out for.
    made_for: (usize, (u32, u32)),
    views: Vec<(Com, Com)>,
    colour: Colour,
    /// Times it started again at a keyframe.
    leaps: u64,
    /// The time asked for last, and how far it was from the one before.
    asked: f64,
    step: f64,
    /// Its pictures don't come a frame's length apart: none is left out.
    uneven: bool,
    /// Where `cue` is bringing it.
    cued: Option<f64>,
}

impl Clip {
    fn open(dev: &render::Device, path: &Path, f: u32) -> Result<Clip, String> {
        let src = player::open_or_ffmpeg(path, None, 0.0, &|_| {})?;
        let st = player::stream_or_ffmpeg(dev, src, path, None, 0.0, f, &|_| {})?;
        let colour = render::colour_bits(2, false, (0, 0, 2, 2), (2, 2), 8);
        Ok(Clip { st, shown: None, slice: 0, first: None, made_for: (0, (0, 0)), views: Vec::new(), colour, leaps: 0, asked: 0.0, step: 0.0, uneven: false, cued: None })
    }

    /// Starts again at the keyframe before `t`.
    fn leap(&mut self, t: f64) -> Hr {
        if let Some(p) = self.shown.take() {
            self.st.dec.release(p.surface);
        }
        self.leaps += 1;
        self.cued = None;
        self.st.skip_before = f64::NEG_INFINITY;
        self.st.restart_at(t)?;
        Ok(())
    }

    /// The time asked for, a little later: Matroska rounds its times to a thousandth.
    fn exact(&self, t: f64) -> f64 {
        t.max(0.0) + (self.st.frame * 0.01).clamp(6e-4, 1e-3)
    }

    /// Gets nearer to the picture on show at `t`, by so many pictures: whether it is there. `go` carries on from here.
    fn cue(&mut self, t: f64, most: u32) -> Result<bool, String> {
        let t = self.exact(t);
        if self.cued != Some(t) {
            self.st.rhythm = None;
            self.leap(t)?;
            self.cued = Some(t);
            if self.st.frame > 0.0 && !self.uneven {
                self.st.skip_before = t - self.st.frame - 1.1e-3;
            }
        }
        for _ in 0..most {
            // the queue is never filled to where the decoder has no surface left: one picture past the first is enough
            if self.st.eos || self.st.queue.len() > 1 || self.st.queue.front().is_some_and(|p| p.pts > t) {
                break;
            }
            self.st.decode_next()?;
            let over = self.st.queue.get(1).is_some_and(|p| p.pts <= t);
            if let Some(p) = over.then(|| self.st.queue.pop_front()).flatten() {
                self.st.dec.release(p.surface);
            }
        }
        Ok(self.st.eos || !self.st.queue.is_empty())
    }

    /// Makes the picture on show at `t` the one drawn: the last that starts at or before it, or the first of all.
    fn go(&mut self, dev: &render::Device, t: f64) -> Hr {
        let frame = self.st.frame;
        let t = self.exact(t);
        let step = t - std::mem::replace(&mut self.asked, t);
        let steady = (step - std::mem::replace(&mut self.step, step)).abs() < 1e-6;
        let off = self.st.rhythm.is_some_and(|r| {
            let k = (t - r.at) / r.step;
            (k - k.round()).abs() * r.step > 1e-5
        });
        if off {
            self.st.rhythm = None; // what was left out may be wanted now
        }
        let leap = off
            || match self.shown {
                None => self.cued.take() != Some(t),
                Some(p) if t < p.pts => self.first != Some(p.pts),
                Some(p) => !self.st.eos && t > self.st.last_seen.max(p.pts) + LEAP,
            };
        if leap {
            self.leap(t)?;
        }
        if steady && step > 1.5 * frame && frame > 0.0 && !self.uneven && self.st.rhythm.is_none() {
            self.st.rhythm = Some(Rhythm { at: t, step, span: frame + 5e-4 });
        }
        self.walk(t)?;
        // a picture on show for longer than it should be: one after it may have been left out
        let late = t - frame - 1.1e-3;
        let odd = |p: &Pic| p.pts < late && !self.st.eos && !self.uneven || p.pts > t && self.first != Some(p.pts);
        if self.shown.as_ref().is_none_or(odd) {
            let was = std::mem::replace(&mut self.uneven, true);
            self.st.rhythm = None;
            self.leap(t)?;
            self.walk(t)?;
            self.uneven = was || !self.st.eos && self.shown.is_some_and(|p| p.pts < late);
            self.first = self.shown.map(|p| p.pts).filter(|&p| p > t).or(self.first);
        }
        let Some(p) = self.shown else { return Err("this file gave no picture".into()) };
        let future = self.st.after(p.surface);
        self.slice = self.st.dec.present(&dev.context, p.surface, p.field, future)?;
        self.look(dev, p.size)
    }

    fn walk(&mut self, t: f64) -> Hr {
        // on the way there, pictures that will be over by then and that no other needs aren't decoded
        if self.st.frame > 0.0 && !self.uneven {
            self.st.skip_before = self.st.skip_before.max(t - self.st.frame - 1.1e-3);
        }
        loop {
            while let Some(&p) = self.st.queue.front() {
                if p.pts > t && self.shown.is_some() {
                    return Ok(());
                }
                self.st.queue.pop_front();
                if let Some(old) = self.shown.replace(p) {
                    self.st.dec.release(old.surface);
                }
            }
            if self.st.eos {
                return Ok(());
            }
            self.st.decode_next()?;
        }
    }

    /// Has the card decode what comes next while something else is done.
    fn ahead(&mut self) -> Hr {
        if !self.st.eos && self.st.queue.len() < AHEAD {
            self.st.decode_next()?;
        }
        Ok(())
    }

    fn look(&mut self, dev: &render::Device, size: (u32, u32)) -> Hr {
        let (texture, slices) = self.st.dec.source();
        let key = (texture.0 as usize, size);
        if self.made_for == key {
            return Ok(());
        }
        let p010 = self.st.dec.format() == DXGI_FORMAT_P010;
        let (matrix, full_range, bits) = self.st.look();
        let visible = self.st.dec.visible();
        let part = if size == (visible.2, visible.3) { visible } else { (0, 0, size.0, size.1) };
        let colour = render::colour_bits(matrix, full_range, part, self.st.dec.coded(), if p010 { bits.max(10) } else { 8 }).lit(self.st.light()).sited(self.st.siting(), self.st.dec.coded());
        let planes = if p010 { [DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM] } else { [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM] };
        let mut views = Vec::new();
        // SAFETY: views of slices the texture has
        unsafe {
            let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const D3D11_SHADER_RESOURCE_VIEW_DESC, *mut *mut c_void) -> i32 =
                dev.device.method(slot::DEV_CREATE_SHADER_RESOURCE_VIEW);
            for i in 0..slices {
                let mut pair = (Com::null(), Com::null());
                for (format, out) in [(planes[0], &mut pair.0), (planes[1], &mut pair.1)] {
                    let d = D3D11_SHADER_RESOURCE_VIEW_DESC { Format: format, ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY, MostDetailedMip: 0, MipLevels: 1, _union_rest: [i, 1] };
                    check(view(dev.device.0, texture.0, &d, &mut out.0), "CreateShaderResourceView (clip)")?;
                }
                views.push(pair);
            }
        }
        self.colour = colour;
        self.views = views;
        self.made_for = key;
        Ok(())
    }
}

struct Table {
    view: Com,
    side: u32,
}

struct Window {
    swap: Com,
    size: (u32, u32),
}

pub struct Stage {
    vs: Com,
    ps: Com,
    /// Makes an encoder's planes.
    planes: Com,
    sampler: Com,
    over: Com,
    constants: Com,
    stage: Texture,
    under: HashMap<(u32, u32), Texture>,
    small: Option<(Texture, Texture)>,
    staging: Option<Texture>,
    /// An encoder's planes (brightness, the colours), each with the one it is read from; 16 bits a number or 8.
    yuv: Option<(bool, [(Texture, Texture); 2])>,
    clips: HashMap<u32, Clip>,
    stills: HashMap<u32, Texture>,
    tables: HashMap<u32, Table>,
    window: Option<Window>,
    f: u32,
    /// The picture is HDR (flags::STAGE_HDR).
    hdr: bool,
    last: u32,
    broken: bool,
    /// Last: everything else is made with it.
    dev: render::Device,
}

impl Stage {
    pub fn new(size: (u32, u32), f: u32) -> Result<Stage, String> {
        // SAFETY: joins this thread to the multithreaded apartment
        unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED) };
        let dev = render::create_device(f, &|_| {})?;
        let d = &dev.device;
        let (mut vs, mut ps, mut planes) = (Com::null(), Com::null(), Com::null());
        let (mut sampler, mut over, mut constants) = (Com::null(), Com::null(), Com::null());
        // SAFETY: ID3D11Device methods with valid bytecode and descriptions
        unsafe {
            let make: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_VERTEX_SHADER);
            check(make(d.0, VS.as_ptr(), VS.len(), null_mut(), &mut vs.0), "CreateVertexShader (stage)")?;
            let make: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_PIXEL_SHADER);
            check(make(d.0, PS.as_ptr(), PS.len(), null_mut(), &mut ps.0), "CreatePixelShader (stage)")?;
            check(make(d.0, PLANES.as_ptr(), PLANES.len(), null_mut(), &mut planes.0), "CreatePixelShader (planes)")?;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_SAMPLER_DESC, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_SAMPLER_STATE);
            check(make(d.0, &desc, &mut sampler.0), "CreateSamplerState (stage)")?;
            let rt = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: 1,
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL,
            };
            let desc = D3D11_BLEND_DESC { AlphaToCoverageEnable: 0, IndependentBlendEnable: 0, RenderTarget: [rt; 8] };
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_BLEND_DESC, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_BLEND_STATE);
            check(make(d.0, &desc, &mut over.0), "CreateBlendState (stage)")?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Constants>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_BUFFER_DESC, *const D3D11_SUBRESOURCE_DATA, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_BUFFER);
            check(make(d.0, &desc, null(), &mut constants.0), "CreateBuffer (stage)")?;
        }
        let stage = texture(d, size, FLOATS, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
        Ok(Stage {
            hdr: f & flags::STAGE_HDR != 0,
            vs,
            ps,
            planes,
            sampler,
            over,
            constants,
            stage,
            under: HashMap::new(),
            small: None,
            staging: None,
            yuv: None,
            clips: HashMap::new(),
            stills: HashMap::new(),
            tables: HashMap::new(),
            window: None,
            f,
            last: 0,
            broken: false,
            dev,
        })
    }

    pub fn resize(&mut self, size: (u32, u32)) -> Hr {
        if size != self.stage.size {
            self.stage = texture(&self.dev.device, size, FLOATS, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
            self.under.clear();
            (self.small, self.staging, self.yuv) = (None, None, None);
        }
        Ok(())
    }

    fn number(&mut self, n: u32) -> u32 {
        if n == 0 {
            self.last += 1;
            return self.last;
        }
        n
    }

    pub fn add_clip(&mut self, path: &Path) -> Result<u32, String> {
        let c = Clip::open(&self.dev, path, self.f)?;
        let n = self.number(0);
        self.clips.insert(n, c);
        Ok(n)
    }

    fn update(&self, to: &Com, data: *const c_void, row: usize, slice: usize) {
        let ctx = &self.dev.context;
        // SAFETY: the caller's memory holds the rows (checked where it comes in), the texture is this device's
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const c_void, *const c_void, u32, u32) = ctx.method(slot::CTX_UPDATE_SUBRESOURCE);
            f(ctx.0, to.0, 0, null(), data, row as u32, slice as u32);
        }
    }

    /// A still, or (with `n`) other pixels for one: `pixels` are its rows, colours multiplied by the alpha.
    pub fn put_still(&mut self, n: u32, size: (u32, u32), floats: bool, pixels: *const c_void, pitch: usize) -> Result<u32, String> {
        let format = if floats { WIDE } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        if self.stills.get(&n).is_none_or(|t| t.size != size || t.format != format) {
            let t = texture(&self.dev.device, size, format, D3D11_BIND_SHADER_RESOURCE)?;
            self.update(&t.tex, pixels, pitch, 0);
            let n = self.number(n);
            self.stills.insert(n, t);
            return Ok(n);
        }
        self.update(&self.stills[&n].tex, pixels, pitch, 0);
        Ok(n)
    }

    /// A table of colours: side x side x side entries of four floats, red the fastest.
    pub fn put_table(&mut self, n: u32, side: u32, data: &[f32]) -> Result<u32, String> {
        let d = &self.dev.device;
        let desc = Texture3dDesc { width: side, height: side, depth: side, mips: 1, format: WIDE, usage: D3D11_USAGE_DEFAULT, bind: D3D11_BIND_SHADER_RESOURCE, cpu: 0, misc: 0 };
        let (mut tex, mut view) = (Com::null(), Com::null());
        // SAFETY: ID3D11Device methods with a valid description; the view is of the texture just made
        unsafe {
            let make: unsafe extern "system" fn(*mut c_void, *const Texture3dDesc, *const c_void, *mut *mut c_void) -> i32 = d.method(CREATE_TEXTURE3D);
            check(make(d.0, &desc, null(), &mut tex.0), "CreateTexture3D (colours)")?;
            let make: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_SHADER_RESOURCE_VIEW);
            check(make(d.0, tex.0, null(), &mut view.0), "CreateShaderResourceView (colours)")?;
        }
        self.update(&tex, data.as_ptr().cast(), side as usize * 16, (side * side) as usize * 16);
        let n = self.number(n);
        self.tables.insert(n, Table { view, side });
        Ok(n)
    }

    pub fn drop_thing(&mut self, n: u32) -> bool {
        self.clips.remove(&n).is_some() | self.stills.remove(&n).is_some() | self.tables.remove(&n).is_some()
    }

    fn set_target(&self, target: &Com, size: (u32, u32), clear: Option<[f32; 4]>) {
        let ctx = &self.dev.context;
        // SAFETY: device context methods on objects of this device
        unsafe {
            let set: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set(ctx.0, 1, &target.0, null_mut());
            if let Some(c) = clear {
                let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]) = ctx.method(slot::CTX_CLEAR_RENDER_TARGET_VIEW);
                f(ctx.0, target.0, &c);
            }
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: size.0 as f32, Height: size.1 as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            let f: unsafe extern "system" fn(*mut c_void, u32, *const D3D11_VIEWPORT) = ctx.method(slot::CTX_RS_SET_VIEWPORTS);
            f(ctx.0, 1, &vp);
            let f: unsafe extern "system" fn(*mut c_void, u32) = ctx.method(slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY);
            f(ctx.0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let f: unsafe extern "system" fn(*mut c_void, *mut c_void) = ctx.method(slot::CTX_IA_SET_INPUT_LAYOUT);
            f(ctx.0, null_mut());
            let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_VS_SET_SHADER);
            f(ctx.0, self.vs.0, null(), 0);
            let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_PS_SET_SHADER);
            f(ctx.0, self.ps.0, null(), 0);
            let f: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_SAMPLERS);
            f(ctx.0, 0, 1, &self.sampler.0);
            let f: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_CONSTANT_BUFFERS);
            f(ctx.0, 0, 1, &self.constants.0);
        }
    }

    /// One triangle over the target, with the shader's constants and pictures.
    fn pass(&self, k: &Constants, views: [*mut c_void; 7], laid_over: bool) {
        self.update(&self.constants, (k as *const Constants).cast(), 0, 0);
        let ctx = &self.dev.context;
        // SAFETY: device context methods on objects of this device
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4], u32) = ctx.method(slot::CTX_OM_SET_BLEND_STATE);
            f(ctx.0, if laid_over { self.over.0 } else { null_mut() }, null(), 0xFFFF_FFFF);
            let srv: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_SHADER_RESOURCES);
            srv(ctx.0, 0, 7, views.as_ptr());
            let draw: unsafe extern "system" fn(*mut c_void, u32, u32) = ctx.method(slot::CTX_DRAW);
            draw(ctx.0, 3, 0);
            let none = [null_mut::<c_void>(); 7];
            srv(ctx.0, 0, 7, none.as_ptr()); // the decoder and the next layer write into these
        }
    }

    fn copy(&self, to: &Texture, from: &Texture) {
        let ctx = &self.dev.context;
        // SAFETY: both textures are this device's, of one size and format
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) = ctx.method(slot::CTX_COPY_RESOURCE);
            f(ctx.0, to.tex.0, from.tex.0);
        }
    }

    /// A still that layers can be drawn into, empty at first (n 0: a new one).
    pub fn put_canvas(&mut self, n: u32, size: (u32, u32)) -> Result<u32, String> {
        let t = texture(&self.dev.device, size, FLOATS, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
        self.set_target(&t.target, size, Some([0.0; 4]));
        let n = self.number(n);
        self.stills.insert(n, t);
        Ok(n)
    }

    /// Draws the layers, the first at the bottom, over `back`, on the stage or into the still `into`. A clip shows one time
    /// in a picture. No `back`: over what is there already.
    pub fn draw(&mut self, into: u32, layers: &[Layer], back: Option<[f32; 4]>) -> Hr {
        // every clip is brought to its picture first, so that the card decodes them side by side
        for l in layers {
            if let Some(c) = self.clips.get_mut(&l.what) {
                c.go(&self.dev, l.time)?;
            }
        }
        let out = if into == 0 { &self.stage } else { self.stills.get(&into).ok_or("no such still")? };
        if layers.iter().any(|l| l.blend > 1) && !self.under.contains_key(&out.size) {
            let t = texture(&self.dev.device, out.size, FLOATS, D3D11_BIND_SHADER_RESOURCE)?;
            self.under.insert(out.size, t);
        }
        self.set_target(&out.target, out.size, back.map(|b| [b[0] * b[3], b[1] * b[3], b[2] * b[3], b[3]]));
        for l in layers.iter().filter(|l| l.opacity > 0.0) {
            let mut views = [null_mut::<c_void>(); 7];
            let mut k = Constants {
                place: rows3(&l.place),
                mask_place: rows3(&l.mask_place),
                crop: l.crop,
                colour: l.colour,
                rows: [[0.0; 4]; 3],
                uv_map: [0.0; 4],
                how: [2.0, l.blend as f32, l.opacity, 0.0],
                size: [1.0, 1.0, l.soft, 0.0],
                key: l.key,
                more: [(l.key[3] > 0.0) as u8 as f32, l.spill, 0.0, l.clean.clamp(0.0, 0.5)],
                change: [0.0, l.change[0], l.change[1], l.change[2]],
            };
            k.place[0][3] = self.hdr as u8 as f32;
            k.mask_place[0][3] = l.key_light;
            if let Some(c) = self.clips.get(&l.what) {
                let (Some((y, uv)), Some(p)) = (c.views.get(c.slice as usize), c.shown) else { return Err("a picture is missing".into()) };
                (views[0], views[1]) = (y.0, uv.0);
                // x: light, y and z: where the colour samples lie
                (k.rows, k.uv_map, k.colour, k.how[0]) = (c.colour.rows, c.colour.uv, c.colour.light, 0.0);
                (k.size[0], k.size[1]) = (p.size.0 as f32, p.size.1 as f32);
            } else if let Some(t) = if l.what == ITSELF { Some(&self.stage) } else { self.stills.get(&l.what) } {
                if l.change_kind != 0 {
                    let b = self.stills.get(&l.second).filter(|b| b.size == t.size).ok_or("no second still of this size")?;
                    (views[6], k.change[0]) = (b.view.0, l.change_kind as f32);
                }
                (views[2], k.how[0]) = (t.view.0, 1.0);
                k.place[1][3] = (l.what == ITSELF || !t.target.0.is_null()) as u8 as f32;
                (k.size[0], k.size[1]) = (t.size.0 as f32, t.size.1 as f32);
            } else if l.what != 0 {
                return Err(format!("no clip or still {}", l.what));
            }
            if l.table != 0 {
                let t = self.tables.get(&l.table).ok_or_else(|| format!("no colour table {}", l.table))?;
                (views[3], k.how[3]) = (t.view.0, t.side as f32);
            }
            if l.mask != 0 {
                let t = self.stills.get(&l.mask).ok_or_else(|| format!("no still {} to mask with", l.mask))?;
                (views[5], k.more[2]) = (t.view.0, if l.mask_turned != 0 { 2.0 } else { 1.0 });
            }
            if let Some(under) = self.under.get(&out.size).filter(|_| l.blend > 1) {
                self.copy(under, out);
                views[4] = under.view.0;
            }
            self.pass(&k, views, l.blend < 2);
        }
        for l in layers {
            if let Some(c) = self.clips.get_mut(&l.what) {
                c.ahead()?;
            }
        }
        Ok(())
    }

    /// The stage itself laid into (x, y, w, h) of the target, a picture of 8 bits (dithered).
    fn lay(&self, at: (f32, f32, f32, f32), laid_over: bool) {
        let (x, y, w, h) = at;
        let mut k = Constants {
            place: [[1.0 / w, 0.0, -x / w, 0.0], [0.0, 1.0 / h, -y / h, 0.0], [0.0, 0.0, 1.0, 0.0]],
            mask_place: [[0.0; 4]; 3],
            crop: [0.0, 0.0, 1.0, 1.0],
            colour: [0.0; 4],
            rows: [[0.0; 4]; 3],
            uv_map: [0.0; 4],
            how: [1.0, 0.0, 1.0, 0.0],
            size: [self.stage.size.0 as f32, self.stage.size.1 as f32, 0.0, 1.0 / 255.0],
            key: [0.0; 4],
            more: [0.0; 4],
            change: [0.0; 4],
        };
        if self.hdr {
            k.place[0][3] = 2.0;
        }
        self.pass(&k, [null_mut(), null_mut(), self.stage.view.0, null_mut(), null_mut(), null_mut(), null_mut()], laid_over);
    }

    /// Reads the stage back: 8-bit BGRA (dithered), or the floats it holds (halves, red first).
    pub fn read(&mut self, floats: bool, out: &mut [u8]) -> Hr {
        let (size, d) = (self.stage.size, &self.dev.device);
        if floats && self.staging.is_none() {
            self.staging = Some(texture(d, size, FLOATS, 0)?);
        }
        if !floats && self.small.is_none() {
            let shown = texture(d, size, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET)?;
            self.small = Some((shown, texture(d, size, DXGI_FORMAT_B8G8R8A8_UNORM, 0)?));
        }
        let from = match (&self.staging, &self.small) {
            (Some(t), _) if floats => {
                self.copy(t, &self.stage);
                t
            }
            (_, Some((a, b))) if !floats => {
                self.set_target(&a.target, size, None);
                self.lay((0.0, 0.0, size.0 as f32, size.1 as f32), false);
                self.copy(b, a);
                b
            }
            _ => return Err("nothing to read into".into()),
        };
        let row = size.0 as usize * if floats { 8 } else { 4 };
        // SAFETY: a staging texture of this device, mapped once; every row holds `row` octets
        unsafe {
            let (p, pitch) = render::map_read(&self.dev.context, &from.tex)?;
            for (y, line) in out.chunks_exact_mut(row).take(size.1 as usize).enumerate() {
                std::ptr::copy_nonoverlapping(p.add(y * pitch), line.as_mut_ptr(), row);
            }
            render::unmap(&self.dev.context, &from.tex);
        }
        Ok(())
    }

    /// Reads the stage back as an encoder takes it: NV12, or P010 with `deep`. An ordinary picture's colours are BT.709's,
    /// an HDR one's BT.2020's. The stage's width and height are even.
    pub fn read_planes(&mut self, deep: bool, out: &mut [u8]) -> Hr {
        let (w, h) = self.stage.size;
        if self.yuv.as_ref().is_none_or(|y| y.0 != deep) {
            let d = &self.dev.device;
            let plane = |size, format| -> Result<(Texture, Texture), String> { Ok((texture(d, size, format, D3D11_BIND_RENDER_TARGET)?, texture(d, size, format, 0)?)) };
            let (one, two) = if deep { (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM) } else { (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM) };
            self.yuv = Some((deep, [plane((w, h), one)?, plane((w / 2, h / 2), two)?]));
        }
        let Some((_, planes)) = &self.yuv else { return Err("nothing to read into".into()) };
        // P010's ten bits are the upper ones of sixteen
        let (scale, step) = if deep { (4.0f32, 64.0 / 65535.0) } else { (1.0, 1.0 / 255.0) };
        let (kr, kb) = if self.hdr { (0.2627f32, 0.0593f32) } else { (0.2126, 0.0722) };
        let kg = 1.0 - kr - kb;
        let mut k = Constants::default();
        k.place[1] = [16.0 * scale, 219.0 * scale, 128.0 * scale, 224.0 * scale];
        k.place[2] = [step, 255.0 * scale - scale, scale, 0.0]; // the outermost numbers are kept for marks
        k.mask_place[0] = [kr, kg, kb, 0.0];
        k.mask_place[1] = [-kr / (2.0 - 2.0 * kb), -kg / (2.0 - 2.0 * kb), 0.5, 0.0];
        k.mask_place[2] = [0.5, -kg / (2.0 - 2.0 * kr), -kb / (2.0 - 2.0 * kr), 0.0];
        let none = null_mut();
        for (n, (target, to)) in planes.iter().enumerate() {
            k.place[0] = [w as f32, h as f32, n as f32, if deep { 0.0 } else { 1.0 }];
            self.set_target(&target.target, target.size, None);
            let ctx = &self.dev.context;
            // SAFETY: a device context method with this device's shader
            unsafe {
                let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_PS_SET_SHADER);
                f(ctx.0, self.planes.0, null(), 0);
            }
            self.pass(&k, [none, none, self.stage.view.0, none, none, none, none], false);
            self.copy(to, target);
        }
        let row = w as usize * if deep { 2 } else { 1 }; // of either plane: half the colours, two numbers each
        let (bright, colours) = out.split_at_mut(row * h as usize);
        for ((_, from), part) in planes.iter().zip([bright, colours]) {
            // SAFETY: a staging texture of this device, mapped once; every row holds `row` octets
            unsafe {
                let (p, pitch) = render::map_read(&self.dev.context, &from.tex)?;
                for (y, line) in part.chunks_exact_mut(row).take(from.size.1 as usize).enumerate() {
                    std::ptr::copy_nonoverlapping(p.add(y * pitch), line.as_mut_ptr(), row);
                }
                render::unmap(&self.dev.context, &from.tex);
            }
        }
        Ok(())
    }

    /// Shows the stage in a window from now on (0: in none).
    pub fn attach(&mut self, hwnd: HWND) -> Hr {
        self.window = None;
        if hwnd != 0 {
            let size = (1, 1); // `show` says how large it is
            self.window = Some(Window { swap: render::swap_chain(&self.dev, hwnd, size)?, size });
        }
        Ok(())
    }

    /// Puts the stage in the window, as large as fits, at the next refresh of the screen when `wait` is 1.
    pub fn show(&mut self, size: (u32, u32), back: [f32; 4], wait: u32) -> Hr {
        let Some(win) = &mut self.window else { return Err("no window to show in".into()) };
        let size = (size.0.max(1), size.1.max(1));
        let (mut buffer, mut target) = (Com::null(), Com::null());
        // SAFETY: the swap chain's methods; no view of its buffers is kept between calls
        unsafe {
            if size != win.size {
                let f: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> i32 = win.swap.method(slot::SC_RESIZE_BUFFERS);
                check(f(win.swap.0, 0, size.0, size.1, 0, 0), "ResizeBuffers (stage)")?;
                win.size = size;
            }
            let get: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> i32 = win.swap.method(slot::SC_GET_BUFFER);
            check(get(win.swap.0, 0, &IID_ID3D11TEXTURE2D, &mut buffer.0), "GetBuffer (stage)")?;
            let d = &self.dev.device;
            let make: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 = d.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
            check(make(d.0, buffer.0, null(), &mut target.0), "CreateRenderTargetView (stage window)")?;
        }
        let swap = win.swap.share();
        self.set_target(&target, size, Some(back));
        self.lay(render::fit(self.stage.size.0 as f64, self.stage.size.1 as f64, size.0, size.1), true);
        let ctx = &self.dev.context;
        // SAFETY: the target is unbound and let go before it is shown
        unsafe {
            let unset: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            unset(ctx.0, 0, null(), null_mut());
            drop((target, buffer));
            let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = swap.method(slot::SC_PRESENT);
            check(present(swap.0, wait.min(4), 0), "Present (stage)")
        }
    }
}

// ---- the C interface ---------------------------------------------------------------------------------------------------

type Stages = Mutex<HashMap<u64, Arc<Mutex<Stage>>>>;
type Said<T> = Result<T, (i32, String)>;

fn stages() -> &'static Stages {
    static S: OnceLock<Stages> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with(h: *mut c_void, f: impl FnOnce(&mut Stage) -> Said<i64>) -> i64 {
    let s = stages().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned();
    let Some(s) = s else { return fail(RP_E_HANDLE, "no such stage") as i64 };
    let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
    if g.broken {
        return fail(RP_E_STATE, "the stage failed earlier") as i64;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut g))) {
        Ok(Ok(v)) => v,
        Ok(Err((code, why))) => fail(code, &why) as i64,
        Err(_) => {
            g.broken = true;
            fail(RP_E_STATE, "internal error in the stage") as i64
        }
    }
}

fn done(r: Hr) -> Said<i64> {
    r.map(|_| RP_OK as i64).map_err(io)
}

fn io(e: String) -> (i32, String) {
    (crate::session::error_code(&e), e)
}

fn arg<T>(e: &str) -> Said<T> {
    Err((RP_E_ARG, e.to_string()))
}

fn sides(w: u32, h: u32) -> bool {
    (1..=MOST).contains(&w) && (1..=MOST).contains(&h)
}

/// Opens a stage of width x height pixels. Null on failure (rp_last_error).
#[no_mangle]
pub extern "C" fn rp_stage_open(width: u32, height: u32, flags: u32) -> *mut c_void {
    if !sides(width, height) {
        fail(RP_E_ARG, "width, height: 1 to 16384");
        return null_mut();
    }
    match std::panic::catch_unwind(|| Stage::new((width, height), flags | flags::EXPLICIT_ADAPTER)) {
        Ok(Ok(s)) => {
            let h = next_id();
            stages().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(Mutex::new(s)));
            h as usize as *mut c_void
        }
        Ok(Err(e)) => {
            fail(RP_E_IO, &e);
            null_mut()
        }
        Err(_) => {
            fail(RP_E_STATE, "internal error in the stage");
            null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn rp_stage_close(h: *mut c_void) -> i32 {
    let gone = stages().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64));
    match gone {
        Some(_) => RP_OK,
        None => fail(RP_E_HANDLE, "no such stage"),
    }
}

#[no_mangle]
pub extern "C" fn rp_stage_size(h: *mut c_void, width: u32, height: u32) -> i32 {
    with(h, |s| if sides(width, height) { done(s.resize((width, height))) } else { arg("width, height: 1 to 16384") }) as i32
}

/// Opens a video on the stage: its number, above 0.
///
/// # Safety
/// `path` is a UTF-16 string that ends with a zero.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_clip(h: *mut c_void, path: *const u16) -> i64 {
    if path.is_null() {
        return fail(RP_E_ARG, "path: missing") as i64;
    }
    let n = (0..32768).take_while(|&i| *path.add(i) != 0).count();
    let path = crate::elsewhere::os_string(std::slice::from_raw_parts(path, n));
    with(h, |s| s.add_clip(Path::new(&path)).map(i64::from).map_err(io))
}

/// Gets a clip that isn't on show nearer to its picture at `time`, decoding at most `most` pictures: 1 when it is there, 0
/// when there is more to do. Drawing it at that time then takes no longer than any other picture.
#[no_mangle]
pub extern "C" fn rp_stage_cue(h: *mut c_void, clip: u32, time: f64, most: u32) -> i32 {
    with(h, |s| {
        let Some(c) = s.clips.get_mut(&clip) else { return arg("no such clip") };
        if !time.is_finite() {
            return arg("time: not a number");
        }
        c.cue(time, most).map(i64::from).map_err(io)
    }) as i32
}

/// What a clip is, 10 doubles: width, height, degrees it is turned for showing (counter-clockwise), the shape of its pixels
/// (width by height), seconds, seconds a frame, whether the graphics card decodes it, times it started again at a keyframe,
/// the time of the picture drawn last (-1: none yet), pictures decoded.
///
/// # Safety
/// `out` has room for 10 doubles.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_clip_info(h: *mut c_void, clip: u32, out: *mut f64) -> i32 {
    if out.is_null() {
        return fail(RP_E_ARG, "out: missing");
    }
    with(h, |s| {
        let f = s.f;
        let Some(c) = s.clips.get(&clip) else { return arg("no such clip") };
        let (_, _, w, h) = c.st.dec.visible();
        let sar = c.st.src.sar(f);
        let v = [
            w as f64,
            h as f64,
            c.st.src.video.rotation as f64,
            sar.0 as f64 / sar.1 as f64,
            c.st.duration(),
            c.st.frame,
            matches!(c.st.dec, player::Dec::Hw(_)) as u8 as f64,
            c.leaps as f64,
            c.shown.map_or(-1.0, |p| p.pts),
            c.st.decoded as f64,
        ];
        std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
        Ok(0)
    }) as i32
}

/// Puts a picture on the stage (n 0: a new one, else in place of still n): its number. format 0: 8-bit BGRA, 1: four floats,
/// red first; the colours multiplied by the alpha.
///
/// # Safety
/// `pixels` holds `height` rows of `pitch` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_still(h: *mut c_void, n: u32, width: u32, height: u32, format: u32, pixels: *const c_void, pitch: usize) -> i64 {
    with(h, |s| {
        let pixel = if format == 1 { 16 } else { 4 };
        if !sides(width, height) || format > 1 || pixels.is_null() || pitch < width as usize * pixel || pitch > 1 << 24 {
            return arg("a still: 1 to 16384 a side, format 0 or 1, and as many octets a row as its pixels take");
        }
        if n != 0 && !s.stills.contains_key(&n) {
            return arg("no such still");
        }
        s.put_still(n, (width, height), format == 1, pixels, pitch).map(i64::from).map_err(io)
    })
}

/// Makes a still that rp_stage_draw can draw into (n as for stills), empty at first.
#[no_mangle]
pub extern "C" fn rp_stage_canvas(h: *mut c_void, n: u32, width: u32, height: u32) -> i64 {
    with(h, |s| {
        if !sides(width, height) {
            return arg("width, height: 1 to 16384");
        }
        if n != 0 && !s.stills.contains_key(&n) {
            return arg("no such still");
        }
        s.put_canvas(n, (width, height)).map(i64::from).map_err(io)
    })
}

/// Puts a colour table on the stage (n as for stills): side x side x side entries of red, green, blue and a fourth float
/// that isn't used, red changing fastest.
///
/// # Safety
/// `data` holds 4 x side^3 floats.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_table(h: *mut c_void, n: u32, side: u32, data: *const f32) -> i64 {
    with(h, |s| {
        if !(2..=129).contains(&side) || data.is_null() || !(data as usize).is_multiple_of(4) {
            return arg("a table: 2 to 129 entries a side");
        }
        if n != 0 && !s.tables.contains_key(&n) {
            return arg("no such table");
        }
        let d = std::slice::from_raw_parts(data, 4 * (side as usize).pow(3));
        s.put_table(n, side, d).map(i64::from).map_err(io)
    })
}

/// Takes a clip, still or table off the stage.
#[no_mangle]
pub extern "C" fn rp_stage_drop(h: *mut c_void, n: u32) -> i32 {
    with(h, |s| if s.drop_thing(n) { Ok(0) } else { arg("nothing with this number") }) as i32
}

/// Draws `count` layers, the first at the bottom, over the colour `back` (four floats, or null: over what is
/// there already), on the stage (`into` 0) or into a
/// still made by rp_stage_canvas.
///
/// # Safety
/// `layers` holds `count` layers, `back` four floats or is null.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_draw(h: *mut c_void, into: u32, layers: *const Layer, count: u32, back: *const f32) -> i32 {
    with(h, |s| {
        if count > 0 && (layers.is_null() || !(layers as usize).is_multiple_of(8)) || count as usize > MOST_LAYERS {
            return arg("layers: missing, misaligned or too many");
        }
        let l: &[Layer] = if count == 0 { &[] } else { std::slice::from_raw_parts(layers, count as usize) };
        let back = (!back.is_null()).then(|| [*back, *back.add(1), *back.add(2), *back.add(3)]);
        if into != 0 && s.stills.get(&into).is_none_or(|t| t.target.is_null()) {
            return arg("into: no still that can be drawn into");
        }
        let sane = |v: &[f32]| v.iter().all(|x| x.is_finite());
        for (i, a) in l.iter().enumerate() {
            let good = a.time.is_finite() && sane(&a.place) && sane(&a.mask_place) && sane(&a.crop) && sane(&a.colour) && sane(&a.key) && sane(&a.change) && sane(&[a.soft, a.spill, a.clean, a.key_light]);
            if into != 0 && [a.what, a.second, a.mask].contains(&into) || into == 0 && a.what == ITSELF {
                return arg(&format!("layer {i}: a picture can't be drawn into itself"));
            }
            if !good || a.blend >= MODES || a.change_kind >= CHANGES || !(0.0..=1.0).contains(&a.opacity) {
                return arg(&format!("layer {i}: a number is out of range"));
            }
            if s.clips.contains_key(&a.what) && l[..i].iter().any(|b| b.what == a.what && b.time != a.time) {
                return arg(&format!("layer {i}: a clip shows one time in a picture; open the file again for another"));
            }
        }
        done(s.draw(into, l, back))
    }) as i32
}

/// Reads the picture back: format 0: 8-bit BGRA, 1: four 16-bit floats, red first; rows without gaps.
///
/// # Safety
/// `buf` has room for `cap` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_read(h: *mut c_void, format: u32, buf: *mut u8, cap: usize) -> i32 {
    with(h, |s| {
        let (w, h) = (s.stage.size.0 as usize, s.stage.size.1 as usize);
        let need = match format {
            0 => w * h * 4,
            1 => w * h * 8,
            2 => w * h * 3 / 2,
            _ => w * h * 3,
        };
        if format > 3 || buf.is_null() || cap < need {
            return arg(&format!("buf: {need} octets are needed, format 0 to 3"));
        }
        if format > 1 && (w % 2 != 0 || h % 2 != 0) {
            return arg("format: an encoder's planes need an even width and height");
        }
        if format == 2 && s.hdr {
            return arg("format: an HDR picture needs ten bits (format 3)");
        }
        let out = std::slice::from_raw_parts_mut(buf, need);
        done(if format > 1 { s.read_planes(format == 3, out) } else { s.read(format == 1, out) })
    }) as i32
}

/// Shows the stage in this window from now on (0: in none).
#[no_mangle]
pub extern "C" fn rp_stage_attach(h: *mut c_void, hwnd: isize) -> i32 {
    with(h, |s| done(s.attach(hwnd))) as i32
}

/// Puts the picture in the window, width x height now, over the colour `back`. wait 1: at the screen's next refresh.
///
/// # Safety
/// `back` holds four floats.
#[no_mangle]
pub unsafe extern "C" fn rp_stage_show(h: *mut c_void, width: u32, height: u32, back: *const f32, wait: u32) -> i32 {
    with(h, |s| {
        if back.is_null() || !sides(width.max(1), height.max(1)) {
            return arg("back, width, height: missing or out of range");
        }
        if s.window.is_none() {
            return Err((RP_E_STATE, "no window to show in".into()));
        }
        done(s.show((width, height), [*back, *back.add(1), *back.add(2), *back.add(3)], wait))
    }) as i32
}
