//! A graphics device that draws on the processor: the few methods of Direct3D 11 that reelport calls, behind the same
//! numbered method tables, so everything above it (render.rs, compose.rs) is the same code on every system. Mac and Linux
//! always use it; Windows does with flags::ON_PROCESSOR, and its tests hold its pictures against the graphics card's.
//!
//! It knows reelport's own shaders only (cpu3d/shade.rs is what each does), one triangle over the viewport, and no window:
//! its pictures are read back or handed to the host.

pub mod shade;

use crate::sys::*;
use shade::{Kind, Pic, Shader};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};

/// The adapter's name in reports.
pub const NAME: &str = "the processor";

const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const FLOATS: u32 = 10; // DXGI_FORMAT_R16G16B16A16_FLOAT
const WIDE: u32 = 2; // DXGI_FORMAT_R32G32B32A32_FLOAT
const MOST: u32 = 16384;
const SLOTS: usize = 128;

#[repr(C)]
struct Object {
    table: *const [usize; SLOTS],
    owners: AtomicU32,
    what: What,
}

enum What {
    Device,
    Context(Box<UnsafeCell<State>>),
    Texture(Texture),
    View { of: Com, format: u32, slice: u32 },
    Buffer(UnsafeCell<Vec<f32>>),
    Shader(Option<Shader>),
    /// Laid over what is there, both multiplied by their alpha.
    Over,
    Sampler,
}

struct Texture {
    width: usize,
    height: usize,
    /// Slices of an array, or the depth.
    slices: usize,
    format: u32,
    pitch: usize,
    /// Octets of a slice.
    size: usize,
    data: UnsafeCell<Vec<u64>>,
}

/// What the context was last told to use.
struct State {
    target: Com,
    viewport: [f32; 4],
    turn: Com,
    shader: Com,
    views: [Com; 8],
    constants: Com,
    blend: Com,
}

impl State {
    fn new() -> State {
        State { target: Com::null(), viewport: [0.0; 4], turn: Com::null(), shader: Com::null(), views: [(); 8].map(|_| Com::null()), constants: Com::null(), blend: Com::null() }
    }
}

fn object(table: &'static [usize; SLOTS], what: What) -> *mut c_void {
    Box::into_raw(Box::new(Object { table, owners: AtomicU32::new(1), what })).cast()
}

/// The object a method was called on, or one it was given (never null here).
unsafe fn what<'a>(this: *mut c_void) -> &'a What {
    &(*(this as *const Object)).what
}

unsafe fn state<'a>(this: *mut c_void) -> Option<&'a mut State> {
    match what(this) {
        // SAFETY: only the thread that draws uses a context (see Com), one call at a time
        What::Context(s) => Some(&mut *s.get()),
        _ => None,
    }
}

/// Another owner of an object handed over by pointer.
unsafe fn share(p: *mut c_void) -> Com {
    let c = std::mem::ManuallyDrop::new(Com(p));
    c.share()
}

// ---- what every object has --------------------------------------------------------------------------------------------

unsafe extern "system" fn query(_: *mut c_void, _: *const GUID, out: *mut *mut c_void) -> i32 {
    *out = null_mut();
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    (*(this as *const Object)).owners.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    let left = (*(this as *const Object)).owners.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        drop(Box::from_raw(this as *mut Object));
    }
    left
}

/// A method reelport doesn't call.
unsafe extern "system" fn missing(_: *mut c_void) -> i32 {
    E_NOTIMPL
}

/// A method that does nothing here and gives nothing back.
unsafe extern "system" fn nothing(_: *mut c_void) -> i32 {
    0
}

// ---- the device -------------------------------------------------------------------------------------------------------

fn bytes_of(format: u32) -> Option<usize> {
    Some(match format {
        DXGI_FORMAT_NV12 | DXGI_FORMAT_R8_UNORM => 1,
        DXGI_FORMAT_P010 | DXGI_FORMAT_R16_UNORM | DXGI_FORMAT_R8G8_UNORM => 2,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R16G16_UNORM => 4,
        FLOATS => 8,
        WIDE => 16,
        _ => return None,
    })
}

fn texture(width: u32, height: u32, slices: u32, format: u32) -> Option<Texture> {
    let sides = [width, height, slices];
    let bytes = bytes_of(format).filter(|_| sides.iter().all(|s| (1..=MOST).contains(s)))?;
    let halved = matches!(format, DXGI_FORMAT_NV12 | DXGI_FORMAT_P010);
    if halved && (width | height) & 1 != 0 {
        return None;
    }
    let pitch = (width as usize * bytes).next_multiple_of(64);
    let size = pitch * height as usize * if halved { 3 } else { 2 } / 2;
    let words = size.checked_mul(slices as usize)?.div_ceil(8);
    let mut data = Vec::new();
    data.try_reserve_exact(words).ok()?;
    data.resize(words, 0u64);
    Some(Texture { width: width as usize, height: height as usize, slices: slices as usize, format, pitch, size, data: data.into() })
}

unsafe extern "system" fn create_texture2d(_: *mut c_void, desc: *const D3D11_TEXTURE2D_DESC, _: *const c_void, out: *mut *mut c_void) -> i32 {
    let d = &*desc;
    let Some(t) = texture(d.Width, d.Height, d.ArraySize, d.Format) else { return E_INVALIDARG };
    *out = object(&tables().plain, What::Texture(t));
    0
}

/// `desc`: width, height, depth, mips, format, and more that doesn't matter here (compose.rs).
unsafe extern "system" fn create_texture3d(_: *mut c_void, desc: *const [u32; 9], _: *const c_void, out: *mut *mut c_void) -> i32 {
    let d = &*desc;
    let Some(t) = texture(d[0], d[1], d[2], d[4]) else { return E_INVALIDARG };
    *out = object(&tables().plain, What::Texture(t));
    0
}

unsafe extern "system" fn create_view(_: *mut c_void, of: *mut c_void, desc: *const D3D11_SHADER_RESOURCE_VIEW_DESC, out: *mut *mut c_void) -> i32 {
    let What::Texture(t) = what(of) else { return E_INVALIDARG };
    let (format, slice) = desc.as_ref().map_or((t.format, 0), |d| (d.Format, if d.ViewDimension == D3D11_SRV_DIMENSION_TEXTURE2DARRAY { d._union_rest[0] } else { 0 }));
    let fits = match t.format {
        DXGI_FORMAT_NV12 => matches!(format, DXGI_FORMAT_R8_UNORM | DXGI_FORMAT_R8G8_UNORM),
        DXGI_FORMAT_P010 => matches!(format, DXGI_FORMAT_R16_UNORM | DXGI_FORMAT_R16G16_UNORM),
        f => f == format,
    };
    if !fits || slice as usize >= t.slices {
        return E_INVALIDARG;
    }
    *out = object(&tables().plain, What::View { of: share(of), format, slice });
    0
}

unsafe extern "system" fn create_buffer(_: *mut c_void, desc: *const D3D11_BUFFER_DESC, data: *const D3D11_SUBRESOURCE_DATA, out: *mut *mut c_void) -> i32 {
    let n = (*desc).ByteWidth as usize / 4;
    if n > 4096 {
        return E_INVALIDARG;
    }
    let mut v = vec![0f32; n];
    if let Some(d) = data.as_ref() {
        std::ptr::copy_nonoverlapping(d.pSysMem as *const u8, v.as_mut_ptr().cast(), n * 4);
    }
    *out = object(&tables().plain, What::Buffer(v.into()));
    0
}

unsafe extern "system" fn create_shader(_: *mut c_void, code: *const u8, len: usize, _: *mut c_void, out: *mut *mut c_void) -> i32 {
    *out = object(&tables().plain, What::Shader(Shader::of(std::slice::from_raw_parts(code, len))));
    0
}

unsafe extern "system" fn create_blend(_: *mut c_void, _: *const D3D11_BLEND_DESC, out: *mut *mut c_void) -> i32 {
    *out = object(&tables().plain, What::Over); // the one kind reelport makes
    0
}

unsafe extern "system" fn create_sampler(_: *mut c_void, _: *const D3D11_SAMPLER_DESC, out: *mut *mut c_void) -> i32 {
    *out = object(&tables().plain, What::Sampler); // the same: linear, clamped
    0
}

// ---- the context ------------------------------------------------------------------------------------------------------

unsafe extern "system" fn set_targets(this: *mut c_void, n: u32, targets: *const *mut c_void, _: *mut c_void) {
    if let Some(s) = state(this) {
        s.target = if n == 0 || targets.is_null() { Com::null() } else { share(*targets) };
    }
}

unsafe extern "system" fn set_viewports(this: *mut c_void, _: u32, v: *const D3D11_VIEWPORT) {
    if let Some(s) = state(this) {
        s.viewport = [(*v).TopLeftX, (*v).TopLeftY, (*v).Width, (*v).Height];
    }
}

unsafe extern "system" fn set_vertex_constants(this: *mut c_void, at: u32, _: u32, b: *const *mut c_void) {
    if let Some(s) = state(this).filter(|_| at == 1) {
        s.turn = share(*b);
    }
}

unsafe extern "system" fn set_constants(this: *mut c_void, at: u32, _: u32, b: *const *mut c_void) {
    if let Some(s) = state(this).filter(|_| at == 0) {
        s.constants = share(*b);
    }
}

unsafe extern "system" fn set_shader(this: *mut c_void, shader: *mut c_void, _: *const *mut c_void, _: u32) {
    if let Some(s) = state(this) {
        s.shader = share(shader);
    }
}

unsafe extern "system" fn set_views(this: *mut c_void, at: u32, n: u32, views: *const *mut c_void) {
    if let Some(s) = state(this) {
        for i in 0..n as usize {
            if let Some(v) = s.views.get_mut(at as usize + i) {
                *v = share(*views.add(i));
            }
        }
    }
}

unsafe extern "system" fn set_blend(this: *mut c_void, blend: *mut c_void, _: *const [f32; 4], _: u32) {
    if let Some(s) = state(this) {
        s.blend = share(blend);
    }
}

unsafe extern "system" fn clear_state(this: *mut c_void) {
    if let Some(s) = state(this) {
        *s = State::new();
    }
}

/// Every slice of a texture is one piece; what is mapped is the memory itself (nothing draws later than it is told to).
unsafe extern "system" fn map(_: *mut c_void, resource: *mut c_void, slice: u32, _: u32, _: u32, out: *mut D3D11_MAPPED_SUBRESOURCE) -> i32 {
    let What::Texture(t) = what(resource) else { return E_INVALIDARG };
    if slice as usize >= t.slices {
        return E_INVALIDARG;
    }
    *out = D3D11_MAPPED_SUBRESOURCE { pData: t.at(slice as usize).cast(), RowPitch: t.pitch as u32, DepthPitch: t.size.min(u32::MAX as usize) as u32 };
    0
}

unsafe extern "system" fn unmap(_: *mut c_void, _: *mut c_void, _: u32) {}

unsafe extern "system" fn copy_resource(_: *mut c_void, to: *mut c_void, from: *mut c_void) {
    if let (What::Texture(a), What::Texture(b)) = (what(to), what(from)) {
        if (a.width, a.height, a.slices, a.format) == (b.width, b.height, b.slices, b.format) {
            std::ptr::copy(b.at(0), a.at(0), a.size * a.slices);
        }
    }
}

/// A whole slice (what reelport copies on this device).
#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn copy_region(_: *mut c_void, to: *mut c_void, i: u32, _: u32, _: u32, _: u32, from: *mut c_void, j: u32, part: *const c_void) {
    if let (What::Texture(a), What::Texture(b)) = (what(to), what(from)) {
        let same = (a.width, a.height, a.format) == (b.width, b.height, b.format) && (i as usize) < a.slices && (j as usize) < b.slices;
        debug_assert!(same && part.is_null());
        if same {
            std::ptr::copy(b.at(j as usize), a.at(i as usize), a.size);
        }
    }
}

/// All of a buffer or a texture, from rows `row` octets apart in slices `slice` octets apart.
unsafe extern "system" fn update(_: *mut c_void, to: *mut c_void, _: u32, _: *const c_void, data: *const c_void, row: u32, slice: u32) {
    let data = data as *const u8;
    match what(to) {
        What::Buffer(b) => {
            let b = &mut *b.get();
            std::ptr::copy_nonoverlapping(data, b.as_mut_ptr().cast(), b.len() * 4);
        }
        What::Texture(t) => {
            let n = t.width * bytes_of(t.format).unwrap_or(0);
            for z in 0..t.slices {
                for y in 0..t.height {
                    std::ptr::copy_nonoverlapping(data.add(z * slice as usize + y * row as usize), t.at(z).add(y * t.pitch), n);
                }
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn clear_target(_: *mut c_void, target: *mut c_void, colour: *const [f32; 4]) {
    if let Some(mut to) = picture(target) {
        shade::clear(&mut to, *colour);
    }
}

unsafe extern "system" fn draw(this: *mut c_void, _: u32, _: u32) {
    let Some(s) = state(this) else { return };
    let numbers = |c: &Com| match (!c.is_null()).then(|| what(c.0)) {
        Some(What::Buffer(b)) => (*b.get()).clone(),
        _ => Vec::new(),
    };
    let (Some(to), false) = (picture(s.target.0), s.shader.is_null()) else { return };
    let What::Shader(Some(shader)) = what(s.shader.0) else { return };
    let views: Vec<Option<Pic>> = s.views.iter().map(|v| picture(v.0)).collect();
    shade::draw(*shader, &to, s.viewport, &views, &numbers(&s.constants), &numbers(&s.turn), !s.blend.is_null());
}

impl Texture {
    /// The first octet of a slice.
    unsafe fn at(&self, slice: usize) -> *mut u8 {
        ((*self.data.get()).as_mut_ptr() as *mut u8).add(slice * self.size)
    }
}

/// What a view shows.
unsafe fn picture(view: *mut c_void) -> Option<Pic> {
    if view.is_null() {
        return None;
    }
    let What::View { of, format, slice } = what(view) else { return None };
    let What::Texture(t) = what(of.0) else { return None };
    let colours = t.format != *format && matches!(*format, DXGI_FORMAT_R8G8_UNORM | DXGI_FORMAT_R16G16_UNORM);
    let kind = match *format {
        DXGI_FORMAT_R8_UNORM => Kind::R8,
        DXGI_FORMAT_R8G8_UNORM => Kind::Rg8,
        DXGI_FORMAT_R16_UNORM => Kind::R16,
        DXGI_FORMAT_R16G16_UNORM => Kind::Rg16,
        DXGI_FORMAT_B8G8R8A8_UNORM => Kind::Bgra8,
        FLOATS => Kind::Half4,
        _ => Kind::Float4,
    };
    let (w, h, first) = if colours { (t.width / 2, t.height / 2, t.pitch * t.height) } else { (t.width, t.height, 0) };
    Some(Pic { base: t.at(*slice as usize).add(first), pitch: t.pitch, slice: t.size, w: w as i32, h: h as i32, d: t.slices as i32, kind })
}

// ---- the tables -------------------------------------------------------------------------------------------------------

/// The addresses, as the callers read them out of the table.
struct Tables {
    device: [usize; SLOTS],
    context: [usize; SLOTS],
    plain: [usize; SLOTS],
}

fn tables() -> &'static Tables {
    static T: std::sync::OnceLock<Tables> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut plain = [missing as *const () as usize; SLOTS];
        (plain[0], plain[1], plain[2]) = (query as *const () as usize, add_ref as *const () as usize, release as *const () as usize);
        let (mut device, mut context) = (plain, plain);
        for (at, f) in [
            (slot::DEV_CREATE_BUFFER, create_buffer as *const ()),
            (slot::DEV_CREATE_TEXTURE2D, create_texture2d as *const ()),
            (crate::compose::CREATE_TEXTURE3D, create_texture3d as *const ()),
            (slot::DEV_CREATE_SHADER_RESOURCE_VIEW, create_view as *const ()),
            // (reelport describes no target: the whole texture)
            (slot::DEV_CREATE_RENDER_TARGET_VIEW, create_view as *const ()),
            (slot::DEV_CREATE_VERTEX_SHADER, create_shader as *const ()),
            (slot::DEV_CREATE_PIXEL_SHADER, create_shader as *const ()),
            (slot::DEV_CREATE_BLEND_STATE, create_blend as *const ()),
            (slot::DEV_CREATE_SAMPLER_STATE, create_sampler as *const ()),
            (slot::DEV_GET_DEVICE_REMOVED_REASON, nothing as *const ()),
        ] {
            device[at] = f as usize;
        }
        for (at, f) in [
            (slot::CTX_VS_SET_CONSTANT_BUFFERS, set_vertex_constants as *const ()),
            (slot::CTX_PS_SET_SHADER_RESOURCES, set_views as *const ()),
            (slot::CTX_PS_SET_SHADER, set_shader as *const ()),
            (slot::CTX_PS_SET_SAMPLERS, nothing as *const ()),
            (slot::CTX_VS_SET_SHADER, nothing as *const ()),
            (slot::CTX_DRAW, draw as *const ()),
            (slot::CTX_MAP, map as *const ()),
            (slot::CTX_UNMAP, unmap as *const ()),
            (slot::CTX_PS_SET_CONSTANT_BUFFERS, set_constants as *const ()),
            (slot::CTX_IA_SET_INPUT_LAYOUT, nothing as *const ()),
            (slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY, nothing as *const ()),
            (slot::CTX_COPY_SUBRESOURCE_REGION, copy_region as *const ()),
            (slot::CTX_COPY_RESOURCE, copy_resource as *const ()),
            (slot::CTX_UPDATE_SUBRESOURCE, update as *const ()),
            (slot::CTX_OM_SET_RENDER_TARGETS, set_targets as *const ()),
            (slot::CTX_OM_SET_BLEND_STATE, set_blend as *const ()),
            (slot::CTX_RS_SET_VIEWPORTS, set_viewports as *const ()),
            (slot::CTX_CLEAR_RENDER_TARGET_VIEW, clear_target as *const ()),
            (slot::CTX_CLEAR_STATE, clear_state as *const ()),
            (slot::CTX_FLUSH, nothing as *const ()),
        ] {
            context[at] = f as usize;
        }
        Tables { device, context, plain }
    })
}

/// A device and its context.
pub fn create() -> (Com, Com) {
    let t = tables();
    (Com(object(&t.device, What::Device)), Com(object(&t.context, What::Context(Box::new(State::new().into())))))
}

/// Held against the graphics card.
#[cfg(all(test, windows))]
pub mod tests {
    use super::*;
    use crate::compose::{Layer, Stage};
    use crate::flags;
    use crate::render::{self, Renderer, Upload};

    /// Even noise over a slope, so that every kind of mistake shows: `deep` 10 bits.
    pub fn planar(w: usize, h: usize, deep: bool) -> Vec<u8> {
        let mut seed = 7u32;
        let mut next = |top: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize % top
        };
        let mut out = Vec::new();
        for (w, h) in [(w, h), (w / 2, h / 2), (w / 2, h / 2)] {
            for y in 0..h {
                for x in 0..w {
                    let v = 24 + (x * 150 / w) + (y * 20 / h) + next(40);
                    if deep { out.extend(((v * 4 + next(4)) as u16).to_le_bytes()) } else { out.push(v as u8) }
                }
            }
        }
        out
    }

    struct Case {
        deep: bool,
        coded: (u32, u32),
        part: (u32, u32, u32, u32),
        shown: (u32, u32),
        turn: i32,
        siting: u8,
        light: u8,
    }

    fn drawn(f: u32, c: &Case, picture: &[u8]) -> Vec<u8> {
        let mut r = Renderer::new(render::create_device(f | flags::NO_VIDEO_SUPPORT, &|_| {}).unwrap()).unwrap();
        let format = if c.deep { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 };
        let up = Upload::with_format(&r.device().device, c.coded, format).unwrap();
        up.write_planar(&r.device().context, picture, c.coded.0, c.coded.1).unwrap();
        let colour = render::colour_bits(1, false, c.part, c.coded, if c.deep { 10 } else { 8 }).lit(c.light).sited(c.siting, c.coded);
        r.set_source(&up.texture, 1, format, &colour, (c.part.2, c.part.3)).unwrap();
        r.set_turn(c.turn).unwrap();
        let staging = render::staging(&r.device().device, c.shown).unwrap();
        r.draw_off_screen(Some(0), c.shown, &staging, &mut (Com::null(), Com::null(), (0, 0)), None).unwrap();
        let row = c.shown.0 as usize * 4;
        // SAFETY: a staging texture of this size, mapped once
        unsafe {
            let (p, pitch) = render::map_read(&r.device().context, &staging).unwrap();
            let out = (0..c.shown.1 as usize).flat_map(|y| std::slice::from_raw_parts(p.add(y * pitch), row).to_vec()).collect();
            render::unmap(&r.device().context, &staging);
            out
        }
    }

    /// The farthest apart two pictures are, and how far on average.
    fn apart(a: &[u8], b: &[u8]) -> (u8, f64) {
        assert_eq!(a.len(), b.len());
        let far = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b));
        (far.clone().max().unwrap(), far.map(|v| v as f64).sum::<f64>() / a.len() as f64)
    }

    #[test]
    fn a_video_picture_is_drawn_as_the_graphics_card_draws_it() {
        let _held = render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let (mut worst, mut cases) = ([(0u8, 0.0f64); 2], 0);
        for deep in [false, true] {
            let coded = (96, 64);
            let picture = planar(96, 64, deep);
            for (part, shown) in [((0, 0, 96, 64), (96, 64)), ((0, 0, 96, 64), (250, 170)), ((2, 4, 90, 54), (41, 23)), ((0, 0, 90, 60), (90, 60))] {
                for turn in [0, 90, 180, -90] {
                    for (siting, light) in [(0, 0), (1, 0), (2, 1), (0, 2)] {
                        let shown = if render::sideways(turn) { (shown.1, shown.0) } else { shown };
                        let c = Case { deep, coded, part, shown, turn, siting, light };
                        let (card, ours) = (drawn(0, &c, &picture), drawn(flags::ON_PROCESSOR, &c, &picture));
                        let far = apart(&card, &ours);
                        // (HDR: a colour with next to none of red, green or blue is where the screen's curve is steepest, and
                        // the last bit of a mixed pixel becomes several levels)
                        let off = card.iter().zip(&ours).filter(|(a, b)| a.abs_diff(**b) > 2).count() as f64 / card.len() as f64;
                        assert!((light != 0 || far.0 <= 1) && off < 0.002 && far.1 < 0.2, "deep {deep} {part:?} to {shown:?} turn {turn} siting {siting} light {light}: {far:?} {off:.4}");
                        let w = &mut worst[(light != 0) as usize];
                        *w = (w.0.max(far.0), w.1.max(far.1));
                        cases += 1;
                        if light == 0 {
                            // the control: the colours a quarter of a pixel aside
                            let off = apart(&card, &drawn(flags::ON_PROCESSOR, &Case { siting: 3 - siting, ..c }, &picture));
                            assert!(off.0 > 3, "{off:?}");
                        }
                    }
                }
            }
        }
        println!("{cases} pictures: (at most, on average in the worst) {:?} of 255 apart, HDR {:?}", worst[0], worst[1]);
    }

    fn layer(what: u32) -> Layer {
        Layer {
            what,
            blend: 0,
            time: 0.0,
            place: [1.0 / 160.0, 0.0, 0.0, 0.0, 1.0 / 90.0, 0.0, 0.0, 0.0, 1.0],
            mask_place: [1.0 / 160.0, 0.0, 0.0, 0.0, 1.0 / 90.0, 0.0, 0.0, 0.0, 1.0],
            crop: [0.0, 0.0, 1.0, 1.0],
            colour: [0.2, 0.5, 0.8, 0.7],
            opacity: 1.0,
            soft: 0.0,
            key: [0.0; 4],
            spill: 0.0,
            table: 0,
            mask: 0,
            mask_turned: 0,
            second: 0,
            change_kind: 0,
            change: [0.0; 3],
            clean: 0.0,
            key_light: 0.0,
        }
    }

    /// Stages drawn on the card and on the processor, layer kinds one by one: how far apart each is.
    #[test]
    fn every_kind_of_layer_is_drawn_as_the_graphics_card_draws_it() {
        let _held = render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let film = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/h64.mp4");
        // two stills with every alpha, and a table of colours
        let still = |a: u32| -> Vec<u8> {
            (0..64 * 48u32)
                .flat_map(|i| {
                    let (x, y) = (i % 64, i / 64);
                    let alpha = (x * 255 / 63 + a) % 256;
                    let c = |v: u32| (v % 256 * alpha / 255) as u8;
                    [c(x * 4 + a), c(y * 5 + a), c((x ^ y) * 4), alpha as u8]
                })
                .collect()
        };
        let table: Vec<f32> = (0..17 * 17 * 17).flat_map(|i| { let c = [i % 17, i / 17 % 17, i / 289].map(|v| v as f32 / 16.0); [c[0] * c[0], 1.0 - c[1], c[2].sqrt(), 1.0] }).collect();
        for hdr in [0, flags::STAGE_HDR] {
            let mut both = [0, flags::ON_PROCESSOR].map(|f| {
                let mut s = Stage::new((160, 90), f | hdr | flags::SOFTWARE).unwrap();
                let clip = s.add_clip(&film).unwrap();
                let (a, b) = (still(0), still(90));
                let one = s.put_still(0, (64, 48), false, a.as_ptr().cast(), 256).unwrap();
                let two = s.put_still(0, (64, 48), false, b.as_ptr().cast(), 256).unwrap();
                let t = s.put_table(0, 17, &table).unwrap();
                (s, clip, one, two, t)
            });
            let (_, clip, one, two, t) = both[0];
            assert_eq!((both[1].1, both[1].2, both[1].3, both[1].4), (clip, one, two, t));
            let mut kinds: Vec<(String, Vec<Layer>)> = vec![("a colour".into(), vec![layer(0)]), ("a film".into(), vec![layer(clip)]), ("a still".into(), vec![layer(one)])];
            let turned = [0.008, 0.002, -0.1, -0.003, 0.012, 0.15, 0.0, 0.0, 1.0];
            let tilted = [0.008, 0.002, -0.1, -0.003, 0.012, 0.15, 0.001, 0.002, 1.0];
            for what in [clip, one] {
                let name = if what == clip { "film" } else { "still" };
                let mut add = |how: &str, l: Layer| kinds.push((format!("{name}: {how}"), vec![layer(0), l]));
                add("turned", Layer { place: turned, ..layer(what) });
                add("tilted", Layer { place: tilted, ..layer(what) });
                add("mirrored and cropped", Layer { place: [-0.009, 0.0, 1.1, 0.0, 0.013, -0.1, 0.0, 0.0, 1.0], crop: [0.1, 0.2, 0.8, 0.95], ..layer(what) });
                add("very small", Layer { place: [0.05, 0.0, -1.0, 0.0, 0.07, -0.5, 0.0, 0.0, 1.0], ..layer(what) });
                add("soft edges", Layer { crop: [0.1, 0.1, 0.9, 0.9], soft: 9.0, opacity: 0.6, ..layer(what) });
                add("a table", Layer { table: t, ..layer(what) });
                add("a key", Layer { key: [0.05, -0.1, 0.05, 0.3], spill: 0.5, key_light: 0.4, ..layer(what) });
                add("a mask", Layer { mask: two, mask_place: turned, ..layer(what) });
                add("the rest of a mask", Layer { mask: two, mask_turned: 1, ..layer(what) });
                add("noise taken out", Layer { clean: 0.05, ..layer(what) });
                for m in 1..27 {
                    add(&format!("blend {m}"), Layer { blend: m, opacity: 0.8, ..layer(what) });
                }
            }
            for kind in 1..10 {
                for k in [0.3, 0.8] {
                    kinds.push((format!("change {kind} at {k}"), vec![layer(0), Layer { second: two, change_kind: kind, change: [k, 0.2, 0.7], ..layer(one) }]));
                }
            }
            let mut said = Vec::new();
            for (name, layers) in &kinds {
                let mut out = Vec::new();
                for (s, ..) in &mut both {
                    s.draw(0, layers, Some([0.1, 0.1, 0.1, 1.0])).unwrap();
                    let mut floats = vec![0u8; 160 * 90 * 8];
                    s.read(true, &mut floats).unwrap();
                    let mut eight = vec![0u8; 160 * 90 * 4];
                    s.read(false, &mut eight).unwrap();
                    let mut planes = vec![0u8; 160 * 90 * 3 / 2];
                    s.read_planes(false, &mut planes).unwrap();
                    let deep = &mut vec![0u8; 160 * 90 * 3];
                    s.read_planes(true, deep).unwrap();
                    let f: Vec<f32> = floats.as_chunks::<2>().0.iter().map(|v| shade::of_half(u16::from_le_bytes(*v))).collect();
                    let ten: Vec<i32> = deep.as_chunks::<2>().0.iter().map(|v| (u16::from_le_bytes(*v) >> 6) as i32).collect();
                    out.push((f, eight, planes, ten));
                }
                let (a, b) = (&out[0], &out[1]);
                // pixels farther apart than a level and a half (an edge between two colours may fall either way)
                let far: Vec<f32> = a.0.as_chunks::<4>().0.iter().zip(b.0.as_chunks::<4>().0).map(|(a, b)| (0..4).map(|i| (a[i] - b[i]).abs()).fold(0.0, f32::max)).collect();
                let off = far.iter().filter(|&&v| v > 0.006).count();
                let mean = far.iter().sum::<f32>() / far.len() as f32;
                let (e, p) = (apart(&a.1, &b.1), apart(&a.2, &b.2));
                let ten = a.3.iter().zip(&b.3).filter(|(a, b)| (**a - **b).abs() > 6).count();
                said.push((off, mean, e.1, p.1, ten, name.clone()));
            }
            said.sort_by(|a, b| b.partial_cmp(a).unwrap());
            for (off, mean, e, p, ten, name) in said.iter().take(if std::env::var_os("ALL").is_some() { 200 } else { 12 }) {
                println!("hdr {} {name}: {off} of 14400 pixels off, {mean:.5} on average; 8 bits {e:.3}, planes {p:.3}, {ten} of ten bits off", hdr != 0);
            }
            for (off, mean, e, p, _, name) in &said {
                assert!(*off <= 150 && *mean < 0.002 && *e < if hdr == 0 { 0.3 } else { 1.0 } && *p < 0.3, "{name}: {off} {mean} {e} {p}");
            }
        }
    }
}

/// How long pictures take, on the processor and on the graphics card with the picture read back: `--ignored`, on a quiet PC.
#[cfg(all(test, windows))]
mod speed {
    use super::tests::planar;
    use super::*;
    use crate::flags;
    use crate::render::{self, Renderer, Upload};

    #[test]
    #[ignore = "a measurement"]
    fn pictures_a_second() {
        let _held = render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        #[allow(clippy::type_complexity)]
        let cases: [(&str, (u32, u32), (u32, u32), bool, u8, i32); 7] = [
            ("1080p at its size", (1920, 1080), (1920, 1080), false, 0, 0),
            ("1080p in 1280 x 720", (1920, 1080), (1280, 720), false, 0, 0),
            ("1080p on its side", (1920, 1080), (1080, 1920), false, 0, 90),
            ("4K at its size", (3840, 2160), (3840, 2160), false, 0, 0),
            ("4K in 1920 x 1080", (3840, 2160), (1920, 1080), false, 0, 0),
            ("4K ten bits in 1920 x 1080", (3840, 2160), (1920, 1080), true, 0, 0),
            ("4K HDR in 1920 x 1080", (3840, 2160), (1920, 1080), true, 1, 0),
        ];
        for (what, size, shown, deep, light, turn) in cases {
            let picture = planar(size.0 as usize, size.1 as usize, deep);
            let mut both = [0, flags::ON_PROCESSOR].map(|f| {
                let mut r = Renderer::new(render::create_device(f | flags::NO_VIDEO_SUPPORT, &|_| {}).unwrap()).unwrap();
                let format = if deep { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 };
                let up = Upload::with_format(&r.device().device, (size.0, size.1.next_multiple_of(2)), format).unwrap();
                let colour = render::colour_bits(1, false, (0, 0, size.0, size.1), size, if deep { 10 } else { 8 }).lit(light);
                r.set_source(&up.texture, 1, format, &colour, size).unwrap();
                r.set_turn(turn).unwrap();
                let staging = render::staging(&r.device().device, shown).unwrap();
                (r, up, staging, (Com::null(), Com::null(), (0, 0)), Vec::new())
            });
            // taking turns
            for _ in 0..25 {
                for (r, up, staging, target, took) in &mut both {
                    let begun = std::time::Instant::now();
                    up.write_planar(&r.device().context, &picture, size.0, size.1).unwrap();
                    r.draw_off_screen(Some(0), shown, staging, target, None).unwrap();
                    // SAFETY: mapped once
                    unsafe {
                        render::map_read(&r.device().context, staging).unwrap();
                        render::unmap(&r.device().context, staging);
                    }
                    took.push(begun.elapsed().as_secs_f64() * 1e3);
                }
            }
            let [card, ours] = both.map(|b| {
                let mut t = b.4;
                t.sort_by(f64::total_cmp);
                t[t.len() / 2]
            });
            println!("{what}: {ours:.2} ms on the processor, {card:.2} ms on the graphics card and back");
        }
    }
}
