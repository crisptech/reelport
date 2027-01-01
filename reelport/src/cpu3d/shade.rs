//! What reelport's shaders do, on the processor: each function here is one of shaders/*.hlsl, whose comments say why. The
//! two are changed together (the tests hold one against the other).
// (the numbers and the sums are written as the shaders have them)
#![allow(clippy::excessive_precision, clippy::manual_clamp, clippy::needless_range_loop)]

use crate::light::Shown;
use std::sync::OnceLock;

type V2 = [f32; 2];
type V3 = [f32; 3];
type V4 = [f32; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shader {
    /// nv12.hlsl: a decoded picture.
    Video,
    /// overlay.hlsl: subtitles.
    Overlay,
    /// compose.hlsl: a layer of the editor's stage.
    Layer,
    /// planes.hlsl: the stage as an encoder takes it.
    Planes,
}

impl Shader {
    /// The shader compiled to this (off Windows the "bytecode" is its name: build.rs). None: one that isn't drawn here (the
    /// vertex shaders, which all make the same triangle, and the visualizer, which is drawn by `visual` below).
    pub fn of(code: &[u8]) -> Option<Shader> {
        macro_rules! is {
            ($name:literal) => {
                code == include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso"))
            };
        }
        match () {
            _ if is!("nv12_ps") => Some(Shader::Video),
            _ if is!("overlay_ps") => Some(Shader::Overlay),
            _ if is!("compose_ps") => Some(Shader::Layer),
            _ if is!("planes_ps") => Some(Shader::Planes),
            _ => None,
        }
    }
}

/// How the numbers of a picture are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    R8,
    Rg8,
    R16,
    Rg16,
    Bgra8,
    Half4,
    Float4,
}

/// A picture in memory (`d` of them, `slice` octets apart).
pub struct Pic {
    pub base: *mut u8,
    pub pitch: usize,
    pub slice: usize,
    pub w: i32,
    pub h: i32,
    pub d: i32,
    pub kind: Kind,
}

// SAFETY: the threads of one draw read the pictures and each write rows of their own; the device is one caller's
unsafe impl Sync for Pic {}

// ---- numbers ----------------------------------------------------------------------------------------------------------

pub fn of_half(h: u16) -> f32 {
    let (sign, rest) = (((h & 0x8000) as u32) << 16, (h & 0x7FFF) as u32);
    let v = match rest {
        0..0x400 => (rest as f32 * (1.0 / 16_777_216.0)).to_bits(),
        0x400..0x7C00 => (rest << 13) + (112 << 23),
        _ => 0x7F80_0000 | (rest & 0x3FF) << 13,
    };
    f32::from_bits(sign | v)
}

fn to_half(v: f32) -> u16 {
    let b = v.to_bits();
    let (sign, exponent, m) = ((b >> 16 & 0x8000) as u16, (b >> 23 & 0xFF) as i32 - 112, b & 0x7F_FFFF);
    let round = |v: u32, bits: u32| {
        let (whole, rest, middle) = (v >> bits, v & ((1 << bits) - 1), 1 << (bits - 1));
        whole + (rest > middle || rest == middle && whole & 1 == 1) as u32
    };
    sign | match exponent {
        143 => 0x7C00 | ((m != 0) as u16) << 9,
        31.. => 0x7C00,
        1.. => round((exponent as u32) << 23 | m, 13) as u16,
        -10..=0 => round(m | 0x80_0000, (14 - exponent) as u32) as u16,
        _ => 0,
    }
}

/// Halves to floats and back, a row at a time (eight at once where the processor can).
fn from_halves(src: &[u8], out: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("f16c") && is_x86_feature_detected!("avx") {
        #[target_feature(enable = "avx,f16c")]
        unsafe fn wide(src: &[u8], out: &mut [f32]) -> usize {
            use std::arch::x86_64::*;
            let n = out.len().min(src.len() / 2) / 8 * 8;
            for i in (0..n).step_by(8) {
                _mm256_storeu_ps(out.as_mut_ptr().add(i), _mm256_cvtph_ps(_mm_loadu_si128(src.as_ptr().add(2 * i).cast())));
            }
            n
        }
        // SAFETY: the processor has both
        let n = unsafe { wide(src, out) };
        return out[n..].iter_mut().zip(src[2 * n..].as_chunks::<2>().0).for_each(|(o, s)| *o = of_half(u16::from_le_bytes(*s)));
    }
    out.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(o, s)| *o = of_half(u16::from_le_bytes(*s)));
}

fn into_halves(src: &[f32], out: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("f16c") && is_x86_feature_detected!("avx") {
        #[target_feature(enable = "avx,f16c")]
        unsafe fn wide(src: &[f32], out: &mut [u8]) -> usize {
            use std::arch::x86_64::*;
            let n = src.len().min(out.len() / 2) / 8 * 8;
            for i in (0..n).step_by(8) {
                _mm_storeu_si128(out.as_mut_ptr().add(2 * i).cast(), _mm256_cvtps_ph::<_MM_FROUND_TO_NEAREST_INT>(_mm256_loadu_ps(src.as_ptr().add(i))));
            }
            n
        }
        // SAFETY: the processor has both
        let n = unsafe { wide(src, out) };
        return out[2 * n..].as_chunks_mut::<2>().0.iter_mut().zip(&src[n..]).for_each(|(o, s)| *o = to_half(*s).to_le_bytes());
    }
    out.as_chunks_mut::<2>().0.iter_mut().zip(src).for_each(|(o, s)| *o = to_half(*s).to_le_bytes());
}

fn saturate(v: f32) -> f32 {
    v.max(0.0).min(1.0) // (a NaN is 0, as on the card)
}

fn dot3(a: &[f32], b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn smoothstep(from: f32, to: f32, v: f32) -> f32 {
    let t = saturate((v - from) / (to - from));
    t * t * (3.0 - 2.0 * t)
}

fn lerp4(a: V4, b: V4, k: f32) -> V4 {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * k)
}

/// The two neighbours a linear lookup at `at` (in pixels, the first one's middle at 0) mixes, and how much of the second: in
/// 256ths, as graphics cards do.
#[inline]
fn neighbours(at: f32, n: i32) -> (i32, i32, f32) {
    let steps = (at.clamp(-1.0, n as f32) * 256.0 + 0.5).floor();
    let first = (steps / 256.0).floor();
    let i = first as i32;
    (i.clamp(0, n - 1), (i + 1).clamp(0, n - 1), steps / 256.0 - first)
}

impl Pic {
    fn row(&self, y: i32, z: i32) -> &[u8] {
        // SAFETY: a row of the picture (every caller keeps y and z inside)
        unsafe { std::slice::from_raw_parts(self.base.add(z as usize * self.slice + y as usize * self.pitch), self.w as usize * self.bytes()) }
    }

    #[allow(clippy::mut_from_ref)]
    /// # Safety
    /// One thread at a time has a row.
    unsafe fn row_mut(&self, y: i32) -> &mut [u8] {
        std::slice::from_raw_parts_mut(self.base.add(y as usize * self.pitch), self.w as usize * self.bytes())
    }

    fn bytes(&self) -> usize {
        match self.kind {
            Kind::R8 => 1,
            Kind::Rg8 | Kind::R16 => 2,
            Kind::Rg16 | Kind::Bgra8 => 4,
            Kind::Half4 => 8,
            Kind::Float4 => 16,
        }
    }

    /// A stored pixel (inside the picture).
    #[inline]
    fn load(&self, x: i32, y: i32, z: i32) -> V4 {
        let p = &self.row(y, z)[x as usize * self.bytes()..];
        let two = |i: usize| u16::from_le_bytes([p[2 * i], p[2 * i + 1]]);
        match self.kind {
            Kind::R8 => [p[0] as f32 / 255.0, 0.0, 0.0, 1.0],
            Kind::Rg8 => [p[0] as f32 / 255.0, p[1] as f32 / 255.0, 0.0, 1.0],
            Kind::R16 => [two(0) as f32 / 65535.0, 0.0, 0.0, 1.0],
            Kind::Rg16 => [two(0) as f32 / 65535.0, two(1) as f32 / 65535.0, 0.0, 1.0],
            Kind::Bgra8 => [p[2] as f32 / 255.0, p[1] as f32 / 255.0, p[0] as f32 / 255.0, p[3] as f32 / 255.0],
            Kind::Half4 => std::array::from_fn(|i| of_half(two(i))),
            Kind::Float4 => std::array::from_fn(|i| f32::from_le_bytes([p[4 * i], p[4 * i + 1], p[4 * i + 2], p[4 * i + 3]])),
        }
    }

    fn sample(&self, u: f32, v: f32) -> V4 {
        let (x0, x1, fx) = neighbours(u * self.w as f32 - 0.5, self.w);
        let (y0, y1, fy) = neighbours(v * self.h as f32 - 0.5, self.h);
        let top = lerp4(self.load(x0, y0, 0), self.load(x1, y0, 0), fx);
        lerp4(top, lerp4(self.load(x0, y1, 0), self.load(x1, y1, 0), fx), fy)
    }

    /// A colour in a table (red across, green down, blue through).
    fn sample3(&self, c: V3) -> V3 {
        let (z0, z1, fz) = neighbours(c[2] * self.d as f32 - 0.5, self.d);
        let (x0, x1, fx) = neighbours(c[0] * self.w as f32 - 0.5, self.w);
        let (y0, y1, fy) = neighbours(c[1] * self.h as f32 - 0.5, self.h);
        let at = |z| {
            let top = lerp4(self.load(x0, y0, z), self.load(x1, y0, z), fx);
            lerp4(top, lerp4(self.load(x0, y1, z), self.load(x1, y1, z), fx), fy)
        };
        let [r, g, b, _] = lerp4(at(z0), at(z1), fz);
        [r, g, b]
    }

    /// The numbers of a row as they are, `N` a pixel, of 0 to 1 where they are stored so.
    fn read<const N: usize>(&self, y: i32, out: &mut [[f32; N]]) {
        let row = self.row(y, 0);
        let flat = out.as_flattened_mut();
        match self.kind {
            Kind::R8 | Kind::Rg8 | Kind::Bgra8 => flat.iter_mut().zip(row).for_each(|(o, &v)| *o = v as f32 * (1.0 / 255.0)),
            Kind::R16 | Kind::Rg16 => flat.iter_mut().zip(row.as_chunks::<2>().0).for_each(|(o, v)| *o = u16::from_le_bytes(*v) as f32 * (1.0 / 65535.0)),
            Kind::Half4 => from_halves(row, flat),
            Kind::Float4 => flat.iter_mut().zip(row.as_chunks::<4>().0).for_each(|(o, v)| *o = f32::from_le_bytes(*v)),
        }
        if self.kind == Kind::Bgra8 {
            out.iter_mut().for_each(|p| p.swap(0, 2));
        }
    }
}

// ---- rows of a picture stretched along its axes -----------------------------------------------------------------------

/// Which two pixels each place along an axis mixes, and how much of the second.
struct Axis {
    at: Vec<(u32, u32, f32)>,
    /// Every place is one pixel, one after another, from this one on.
    straight: Option<usize>,
}

impl Axis {
    /// `n` places, the picture's coordinate (0 to 1) at the i-th `from + i * step`, `size` pixels.
    fn new(n: usize, from: f32, step: f32, size: i32) -> Axis {
        let at: Vec<_> = (0..n)
            .map(|i| {
                let (a, b, f) = neighbours((from as f64 + i as f64 * step as f64) as f32 * size as f32 - 0.5, size);
                (a as u32, b as u32, f)
            })
            .collect();
        let straight = at.first().map(|a| a.0 as usize).filter(|&first| at.iter().enumerate().all(|(i, a)| a.0 as usize == first + i && a.2 == 0.0));
        Axis { at, straight }
    }
}

/// Rows of a stretched picture, one after another: the stored rows last mixed are kept, as the next one often needs them.
struct Rows<'a, const N: usize> {
    pic: &'a Pic,
    across: &'a Axis,
    held: [(i32, Vec<[f32; N]>); 2],
    mixed: Vec<[f32; N]>,
}

impl<'a, const N: usize> Rows<'a, N> {
    fn new(pic: &'a Pic, across: &'a Axis) -> Rows<'a, N> {
        let row = || (-1, vec![[0.0; N]; pic.w as usize]);
        Rows { pic, across, held: [row(), row()], mixed: vec![[0.0; N]; pic.w as usize] }
    }

    /// The row between stored rows `y0` and `y1`, `fy` of the second.
    fn row(&mut self, (y0, y1, fy): (u32, u32, f32), out: &mut [[f32; N]]) {
        let (y0, y1) = (y0 as i32, if fy == 0.0 { y0 } else { y1 } as i32);
        if self.held[0].0 != y0 {
            self.held.swap(0, 1);
            if self.held[0].0 != y0 {
                self.held[0].0 = y0;
                self.pic.read(y0, &mut self.held[0].1);
            }
        }
        let line = if y1 == y0 {
            &self.held[0].1
        } else {
            if self.held[1].0 != y1 {
                self.held[1].0 = y1;
                self.pic.read(y1, &mut self.held[1].1);
            }
            let (a, b) = (self.held[0].1.as_flattened(), self.held[1].1.as_flattened());
            for ((o, a), b) in self.mixed.as_flattened_mut().iter_mut().zip(a).zip(b) {
                *o = a + (b - a) * fy;
            }
            &self.mixed
        };
        if let Some(first) = self.across.straight {
            return out.copy_from_slice(&line[first..first + out.len()]);
        }
        for (o, &(a, b, f)) in out.iter_mut().zip(&self.across.at) {
            let (a, b) = (line[a as usize], line[b as usize]);
            for i in 0..N {
                o[i] = a[i] + (b[i] - a[i]) * f;
            }
        }
    }
}

// ---- drawing ----------------------------------------------------------------------------------------------------------

/// The pixels a viewport covers: left, top, right, bottom.
fn covered(to: &Pic, v: [f32; 4]) -> [i32; 4] {
    let edge = |at: f32, most: i32| (at - 0.5).ceil().clamp(0.0, most as f32) as i32;
    [edge(v[0], to.w), edge(v[1], to.h), edge(v[0] + v[2], to.w), edge(v[1] + v[3], to.h)]
}

/// Has `f` do rows `from` to `to` in pieces, on as many threads as the work is worth.
fn in_bands(from: i32, to: i32, width: i32, dear: bool, f: impl Fn(i32, i32) + Sync) {
    let rows = to - from;
    let pixels = rows as i64 * width as i64 * if dear { 16 } else { 1 };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get() as i64);
    let n = (pixels / 100_000).clamp(1, ((threads + 1) / 2).min(8)).min(rows.max(1) as i64) as i32;
    if n <= 1 {
        return f(from, to);
    }
    std::thread::scope(|s| {
        for i in 1..n {
            let f = &f;
            s.spawn(move || f(from + rows * i / n, from + rows * (i + 1) / n));
        }
        f(from, from + rows / n);
    });
}

fn eight(v: f32) -> u8 {
    (v * 255.0 + 0.5) as u8 // (below 0 is 0, above 255 is 255, a NaN 0)
}

/// Writes a row of colours from pixel `x` on; `over`: laid over what is there. `kept`: 0 where nothing is drawn.
fn write(row: &mut [u8], kind: Kind, x: usize, colours: &mut [V4], kept: &[bool], over: bool, below: &mut Vec<V4>) {
    let all = kept.is_empty() || kept.iter().all(|&k| k);
    let bytes = match kind {
        Kind::R8 => 1,
        Kind::Rg8 | Kind::R16 => 2,
        Kind::Rg16 | Kind::Bgra8 => 4,
        Kind::Half4 => 8,
        Kind::Float4 => 16,
    };
    let row = &mut row[x * bytes..][..colours.len() * bytes];
    if over || !all {
        // what is there, of 0 to 1
        below.clear();
        below.resize(colours.len(), [0.0; 4]);
        let there = Pic { base: row.as_mut_ptr(), pitch: row.len(), slice: 0, w: colours.len() as i32, h: 1, d: 1, kind };
        match kind {
            Kind::R8 | Kind::Rg8 | Kind::R16 | Kind::Rg16 => (0..colours.len()).for_each(|i| below[i] = there.load(i as i32, 0, 0)),
            _ => there.read(0, below),
        }
        for (i, c) in colours.iter_mut().enumerate() {
            let b = below[i];
            if !all && !kept[i] {
                *c = b;
            } else if over {
                let rest = 1.0 - c[3];
                *c = std::array::from_fn(|k| c[k] + b[k] * rest);
            }
        }
    }
    let sixteen = |v: f32| ((v * 65535.0 + 0.5) as u16).to_le_bytes();
    match kind {
        Kind::R8 => row.iter_mut().zip(colours).for_each(|(o, c)| *o = eight(c[0])),
        Kind::Rg8 => row.as_chunks_mut::<2>().0.iter_mut().zip(colours).for_each(|(o, c)| *o = [eight(c[0]), eight(c[1])]),
        Kind::R16 => row.as_chunks_mut::<2>().0.iter_mut().zip(colours).for_each(|(o, c)| *o = sixteen(c[0])),
        Kind::Rg16 => row.as_chunks_mut::<4>().0.iter_mut().zip(colours).for_each(|(o, c)| {
            let (a, b) = (sixteen(c[0]), sixteen(c[1]));
            *o = [a[0], a[1], b[0], b[1]];
        }),
        Kind::Bgra8 => row.as_chunks_mut::<4>().0.iter_mut().zip(colours).for_each(|(o, c)| *o = [eight(c[2]), eight(c[1]), eight(c[0]), eight(c[3])]),
        Kind::Half4 => into_halves(colours.as_flattened(), row),
        Kind::Float4 => row.as_chunks_mut::<4>().0.iter_mut().zip(colours.as_flattened()).for_each(|(o, c)| *o = c.to_le_bytes()),
    }
}

pub fn clear(to: &mut Pic, colour: V4) {
    let mut one = vec![colour; to.w as usize];
    for y in 0..to.h {
        // SAFETY: the only one that has the picture
        write(unsafe { to.row_mut(y) }, to.kind, 0, &mut one, &[], false, &mut Vec::new());
    }
}

/// One triangle over the viewport (x, y, width, height), with these pictures (t0 on) and numbers (b0; b1 of the vertex
/// shader).
pub fn draw(shader: Shader, to: &Pic, viewport: [f32; 4], views: &[Option<Pic>], k: &[f32], turn: &[f32], over: bool) {
    let part = covered(to, viewport);
    if part[0] >= part[2] || part[1] >= part[3] {
        return;
    }
    let view = |i: usize| views.get(i).and_then(|v| v.as_ref());
    match shader {
        Shader::Video => {
            if let (Some(y), Some(c), true) = (view(0), view(1), k.len() >= 20 && turn.len() >= 8 && to.kind == Kind::Bgra8) {
                video(to, part, viewport, y, c, k, turn);
            }
        }
        Shader::Overlay => {
            if let (Some(ink), true) = (view(0), k.len() >= 2) {
                overlay(to, part, ink, [k[0], k[1]], over);
            }
        }
        Shader::Layer => {
            if k.len() >= 68 {
                Layer::new(k, views).draw(to, part, over);
            }
        }
        Shader::Planes => {
            if let (Some(stage), true) = (view(2), k.len() >= 24) {
                planes(to, part, stage, k);
            }
        }
    }
}

// ---- visual.hlsl ------------------------------------------------------------------------------------------------------

/// The distance from `p` to a box with round corners (negative inside).
fn round_box(p: V2, lo: V2, hi: V2, r: f32) -> f32 {
    let side = |i: usize| (p[i] - (lo[i] + hi[i]) * 0.5).abs() - ((hi[i] - lo[i]) * 0.5 - r).max(0.0);
    let q = [side(0), side(1)];
    (q[0].max(0.0).powi(2) + q[1].max(0.0).powi(2)).sqrt() + q[0].max(q[1]).min(0.0) - r
}

fn cover(d: f32) -> f32 {
    saturate(0.5 - d)
}

fn toward(a: V3, b: V3, k: f32) -> V3 {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * k)
}

fn octets(c: V3) -> [u8; 4] {
    [c[2], c[1], c[0], 1.0].map(|v| (saturate(v) * 255.0 + 0.5) as u8)
}

/// The visualizer's numbers, as the shader names them. What is the same all over (the card's inside, a bar's inside, the
/// rows of a meter) is worked out once: at 60 pictures a second most of the time would go there.
struct Visual<'a> {
    size: &'a [f32],
    card: &'a [f32],
    inner: &'a [f32],
    misc: &'a [f32],
    colours: [V3; 7],
    values: &'a [f32],
}

impl Visual<'_> {
    /// The card, before anything is on it.
    fn ground(&self, p: V2) -> V3 {
        let [background, surface, border, ..] = self.colours;
        let (c, s) = (self.card, self.misc[1]);
        // (well inside, there is nothing to work out)
        let edge = self.misc[0] + s + 1.0;
        if p[0] > c[0] + edge && p[0] < c[2] - edge && p[1] > c[1] + edge && p[1] < c[3] - edge {
            return surface;
        }
        let d = round_box(p, [c[0], c[1]], [c[2], c[3]], self.misc[0]);
        toward(toward(background, border, cover(d)), surface, cover(d + s))
    }

    fn card(&self, out: &mut [u8], w: usize) {
        let (c, edge, inside) = (self.card, self.misc[0] + self.misc[1] + 1.0, octets(self.colours[1]));
        let ends = [(c[0] + edge).max(0.0) as usize + 1, (c[2] - edge).max(0.0) as usize];
        for (y, row) in out.chunks_exact_mut(4 * w).enumerate() {
            let py = y as f32 + 0.5;
            let flat = if py > c[1] + edge && py < c[3] - edge { ends[0].min(w)..ends[1].min(w) } else { 0..0 };
            for (x, o) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *o = if flat.contains(&x) { inside } else { octets(self.ground([x as f32 + 0.5, py])) };
            }
        }
    }

    /// The bars, a column of pixels at a time: only the pixels a bar or its peak touches.
    fn bars(&self, out: &mut [u8], wide: usize) {
        let [.., bar, low, peak_ink, _] = self.colours;
        let (n, s, inner) = (self.size[3] as i32, self.misc[1], self.inner);
        let h = inner[3] - inner[1];
        let pitch = (inner[2] - inner[0]) / n as f32;
        let half_gap = pitch * self.misc[2] * 0.5;
        let last = (inner[3] + 4.0 * s).min(self.size[1]);
        let fill = |y: usize| toward(low, bar, 0.45 + 0.55 * saturate((inner[3] - y as f32 - 0.5) / h));
        let fills: Vec<[u8; 4]> = (0..self.size[1] as usize).map(|y| octets(fill(y))).collect();
        for x in (inner[0] - s - 1.0).max(0.0) as usize..(inner[2] + s + 1.0).min(self.size[0]) as usize {
            let px = x as f32 + 0.5;
            let i = (((px - inner[0]) / pitch).floor() as i32).clamp(0, n - 1);
            let (x0, x1) = (inner[0] + i as f32 * pitch + half_gap, inner[0] + (i + 1) as f32 * pitch - half_gap);
            // (a peak's round cap is wider than a very thin bar)
            let beside = 0.5 + (s - (x1 - x0) * 0.5).max(0.0);
            if px < x0 - beside || px > x1 + beside {
                continue;
            }
            let r = (2.0 * s).min((x1 - x0) * 0.5);
            let (level, peak) = (self.values[4 * i as usize], self.values[4 * i as usize + 1]);
            let top = inner[3] - (level * h).max(2.0 * s);
            let py = (peak > level + 0.004).then_some(inner[3] - peak * h);
            let first = py.map_or(top, |py| top.min(py - 2.0 * s)) - 1.0;
            for y in first.max(inner[1] - 4.0 * s).max(0.0) as usize..(last + 0.5) as usize {
                let p = [px, y as f32 + 0.5];
                if p[1] < inner[1] - 4.0 * s || p[1] > inner[3] + 4.0 * s {
                    continue;
                }
                let at = 4 * (y * wide + x);
                if px >= x0 + r && px <= x1 - r && p[1] > top + r && p[1] < inner[3] && py.is_none_or(|py| p[1] > py + 0.5) {
                    out[at..at + 4].copy_from_slice(&fills[y]);
                    continue;
                }
                let mut c = toward(self.ground(p), fill(y), cover(round_box(p, [x0, top], [x1, inner[3] + r], r)));
                if let Some(py) = py {
                    c = toward(c, peak_ink, 0.85 * cover(round_box(p, [x0, py - 2.0 * s], [x1, py], s)));
                }
                out[at..at + 4].copy_from_slice(&octets(c));
            }
        }
    }

    fn levels(&self, out: &mut [u8], wide: usize) {
        let [.., bar, low, peak_ink, hot] = self.colours;
        let (n, s, inner) = (self.size[3] as i32, self.misc[1], self.inner);
        let (w, h, gap) = (inner[2] - inner[0], inner[3] - inner[1], 10.0 * s);
        let row = ((h - gap * (n - 1) as f32) / n as f32).min(26.0 * s);
        let y0 = inner[1] + (h - (row * n as f32 + gap * (n - 1) as f32)) * 0.5;
        let seg = w / 20.0;
        let r = (4.0 * s).min(row * 0.5);
        let (left, right) = ((inner[0] - 4.0 * s).max(0.0), (inner[2] + 4.0 * s).min(self.size[0]));
        for y in (inner[1] - 4.0 * s).max(0.0) as usize..(inner[3] + 4.0 * s).min(self.size[1]) as usize {
            let py = y as f32 + 0.5;
            let i = (((py - y0) / (row + gap)).floor() as i32).clamp(0, n - 1);
            let top = y0 + i as f32 * (row + gap);
            if py < top - 2.0 * s - 0.5 || py > top + row + 2.0 * s + 0.5 {
                continue;
            }
            // between a meter's round corners every row is the one before (which lies there too)
            if py > top + r + 1.5 && py < top + row - r - 0.5 {
                let line = 4 * (y * wide + left as usize);
                out.copy_within(line - 4 * wide..line - 4 * wide + 4 * (right as usize - left as usize), line);
                continue;
            }
            let (level, peak) = (self.values[4 * i as usize], self.values[4 * i as usize + 1]);
            for x in left as usize..right as usize {
                let p = [x as f32 + 0.5, py];
                if p[0] < inner[0] - 4.0 * s || p[0] > inner[2] + 4.0 * s || py < inner[1] - 4.0 * s || py > inner[3] + 4.0 * s {
                    continue;
                }
                let at = p[0] - inner[0];
                let track = round_box(p, [inner[0], top], [inner[2], top + row], r);
                let mut c = toward(self.ground(p), low, cover(track));
                let gap_cover = if at > seg * 0.5 { saturate(1.5 * s + 0.5 - (at - (at / seg).floor() * seg)) } else { 0.0 };
                let fill = cover(track.max(p[0] - (inner[0] + level * w))) * (1.0 - gap_cover);
                c = toward(c, if at >= self.misc[3] * w { hot } else { bar }, fill);
                if peak > 0.002 {
                    let xp = inner[0] + peak * w;
                    c = toward(c, peak_ink, 0.9 * cover(round_box(p, [xp - 2.0 * s, top - 2.0 * s], [xp, top + row + 2.0 * s], 0.5 * s)));
                }
                let at = 4 * (y * wide + x);
                out[at..at + 4].copy_from_slice(&octets(c));
            }
        }
    }
}

/// The visualizer (`k`: its constant buffer) as BGRA, `w` x `h`, rows top down.
pub fn visual(k: &[f32], w: usize, h: usize) -> Vec<u8> {
    let colours = [0, 1, 2, 3, 4, 5, 6].map(|i| [k[16 + 4 * i], k[17 + 4 * i], k[18 + 4 * i]]);
    let v = Visual { size: &k[0..4], card: &k[4..8], inner: &k[8..12], misc: &k[12..16], colours, values: &k[44..300] };
    let mut out = vec![0u8; w * h * 4];
    if out.is_empty() || v.size[0] != w as f32 || v.size[1] != h as f32 {
        return out;
    }
    v.card(&mut out, w);
    match v.size[3] >= 1.0 {
        true if v.size[2] < 1.5 => v.bars(&mut out, w),
        true => v.levels(&mut out, w),
        false => {}
    }
    out
}

// ---- nv12.hlsl --------------------------------------------------------------------------------------------------------

/// Rows of red, green and blue out of a decoded picture's two planes.
struct Video<'a> {
    bright: Rows<'a, 1>,
    colours: Rows<'a, 2>,
    y: Vec<[f32; 1]>,
    c: Vec<[f32; 2]>,
    rows: &'a [f32],
}

/// The axes of both planes: across and down.
struct Axes {
    bright: [Axis; 2],
    colours: [Axis; 2],
}

impl Axes {
    /// `size` places whose coordinate in the shown picture starts at `from` and goes on by `step`; `map` is the visible part of
    /// the coded picture, `aside` how far aside the colours lie.
    fn new(size: [usize; 2], from: V2, step: V2, map: &[f32], aside: &[f32], (y, c): (&Pic, &Pic)) -> Axes {
        let axis = |i: usize, n: i32, aside: f32| Axis::new(size[i], from[i] * map[i] + map[2 + i] + aside, step[i] * map[i], n);
        Axes { bright: [axis(0, y.w, 0.0), axis(1, y.h, 0.0)], colours: [axis(0, c.w, aside[0]), axis(1, c.h, aside[1])] }
    }
}

impl<'a> Video<'a> {
    fn new(y: &'a Pic, c: &'a Pic, axes: &'a Axes, rows: &'a [f32]) -> Video<'a> {
        let n = axes.bright[0].at.len();
        Video { bright: Rows::new(y, &axes.bright[0]), colours: Rows::new(c, &axes.colours[0]), y: vec![[0.0]; n], c: vec![[0.0; 2]; n], rows }
    }

    /// The numbers of red, green and blue, not cut to 0 to 1 yet.
    fn row(&mut self, axes: &Axes, y: usize, out: &mut [V4]) {
        self.bright.row(axes.bright[1].at[y], &mut self.y);
        self.colours.row(axes.colours[1].at[y], &mut self.c);
        let (r, g, b) = (&self.rows[0..4], &self.rows[4..8], &self.rows[8..12]);
        for ((o, y), c) in out.iter_mut().zip(&self.y).zip(&self.c) {
            let v = |m: &[f32]| m[0] * y[0] + m[1] * c[0] + m[2] * c[1] + m[3];
            *o = [v(r), v(g), v(b), 1.0];
        }
    }
}

/// HDR's numbers as an ordinary screen's (light.hlsl's `shown`), by how they stand for light.
fn shown_by(light: f32) -> Option<&'static Shown> {
    static PQ: OnceLock<Option<Shown>> = OnceLock::new();
    static HLG: OnceLock<Option<Shown>> = OnceLock::new();
    match light {
        l if l < 0.5 => None,
        l if l < 1.5 => PQ.get_or_init(|| Shown::new(1)).as_ref(),
        _ => HLG.get_or_init(|| Shown::new(2)).as_ref(),
    }
}

fn shown(v: V3, light: f32) -> V3 {
    match shown_by(light) {
        Some(s) => s.show(v),
        None => v.map(saturate),
    }
}

fn video(to: &Pic, [left, top, right, bottom]: [i32; 4], vp: [f32; 4], y: &Pic, c: &Pic, k: &[f32], turn: &[f32]) {
    // where the first pixel is in the turned picture, and the next ones
    let (from, step) = ([(left as f32 + 0.5 - vp[0]) / vp[2], (top as f32 + 0.5 - vp[1]) / vp[3]], [1.0 / vp[2], 1.0 / vp[3]]);
    let sideways = turn[1] != 0.0;
    // the picture's own axes: u runs along the target's rows, or down them when it is turned onto its side
    let (u, v) = if sideways { ((turn[1], 1), (turn[2], 0)) } else { ((turn[0], 0), (turn[3], 1)) };
    let start = [u.0 * from[u.1] + turn[4], v.0 * from[v.1] + turn[5]];
    let steps = [u.0 * step[u.1], v.0 * step[v.1]];
    let (w, h) = ((right - left) as usize, (bottom - top) as usize);
    let size = if sideways { [h, w] } else { [w, h] };
    let axes = Axes::new(size, start, steps, &k[12..16], &k[17..19], (y, c));
    let lit = shown_by(k[16]);
    // rows of the picture itself, `row` where each goes
    let paint = |n: usize, row: &(dyn Fn(usize) -> &'static mut [u8] + Sync)| {
        in_bands(0, n as i32, size[0] as i32, lit.is_some(), |a, b| {
            let mut rows = Video::new(y, c, &axes, &k[..12]);
            let mut colours = vec![[0.0; 4]; size[0]];
            for y in a..b {
                rows.row(&axes, y as usize, &mut colours);
                if let Some(s) = lit {
                    for c in &mut colours {
                        let [r, g, b] = s.show([c[0], c[1], c[2]]);
                        *c = [r, g, b, 1.0];
                    }
                }
                row(y as usize).as_chunks_mut::<4>().0.iter_mut().zip(&colours).for_each(|(o, c)| *o = [eight(c[2]), eight(c[1]), eight(c[0]), 255]);
            }
        })
    };
    if !sideways {
        // SAFETY: rows of the target inside it, each written by one thread
        return paint(h, &|y| unsafe { std::slice::from_raw_parts_mut(to.base.add((top as usize + y) * to.pitch + left as usize * 4), w * 4) });
    }
    let mut upright = vec![0u8; w * h * 4];
    let base = upright.as_mut_ptr() as usize;
    // SAFETY: rows of `upright`, each written by one thread
    paint(w, &|y| unsafe { std::slice::from_raw_parts_mut((base as *mut u8).add(y * h * 4), h * 4) });
    // and turned over: rows to columns, a block at a time
    in_bands(0, h as i32, w as i32, false, |a, b| {
        for block in (0..w).step_by(32) {
            for y in a as usize..b as usize {
                for x in block..(block + 32).min(w) {
                    let from = (x * h + y) * 4;
                    // SAFETY: inside both; each row of the target is one thread's
                    unsafe { std::ptr::copy_nonoverlapping(upright.as_ptr().add(from), to.base.add((top as usize + y) * to.pitch + (left as usize + x) * 4), 4) };
                }
            }
        }
    });
}

/// An NV12 picture (`w` x `h`, no padding) as BGRA at another size, as it is shown on a stage of that size.
pub fn at_size(nv12: &[u8], (w, h): (u32, u32), look: (u8, bool), (ow, oh): (u32, u32), out: &mut [u8]) {
    let (wide, down) = (w as usize, h as usize);
    assert!(nv12.len() >= wide * down * 3 / 2 && out.len() >= 4 * ow as usize * oh as usize);
    let c = crate::render::colour_bits(look.0, look.1, (0, 0, w, h), (w, h), 8);
    let aside = crate::render::aside(0);
    let mut k = [0.0f32; 20];
    k[..12].copy_from_slice(c.rows.as_flattened());
    k[12..16].copy_from_slice(&c.uv);
    (k[17], k[18]) = (aside.0 / w as f32, aside.1 / h as f32);
    let plane = |from: usize, w: i32, h: i32, kind| Pic { base: nv12[from..].as_ptr().cast_mut(), pitch: wide, slice: 0, w, h, d: 1, kind };
    let (y, uv) = (plane(0, w as i32, h as i32, Kind::R8), plane(wide * down, w as i32 / 2, h as i32 / 2, Kind::Rg8));
    let to = Pic { base: out.as_mut_ptr(), pitch: 4 * ow as usize, slice: 0, w: ow as i32, h: oh as i32, d: 1, kind: Kind::Bgra8 };
    video(&to, [0, 0, ow as i32, oh as i32], [0.0, 0.0, ow as f32, oh as f32], &y, &uv, &k, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
}

// ---- overlay.hlsl -----------------------------------------------------------------------------------------------------

fn overlay(to: &Pic, [left, top, right, bottom]: [i32; 4], ink: &Pic, place: V2, over: bool) {
    let (mut line, mut colours, mut below) = (vec![[0.0; 4]; ink.w as usize], Vec::new(), Vec::new());
    for y in top..bottom {
        let from = (y as f32 + 0.5 - place[1]) as i32;
        colours.clear();
        colours.resize((right - left) as usize, [0.0f32; 4]); // (outside the overlay is nothing)
        if (0..ink.h).contains(&from) {
            ink.read(from, &mut line);
            for (x, c) in (left..right).zip(&mut colours) {
                let at = (x as f32 + 0.5 - place[0]) as i32;
                *c = usize::try_from(at).ok().and_then(|at| line.get(at)).copied().unwrap_or([0.0; 4]);
            }
        }
        // SAFETY: this thread has the target
        write(unsafe { to.row_mut(y) }, to.kind, left as usize, &mut colours, &[], over, &mut below);
    }
}

// ---- planes.hlsl ------------------------------------------------------------------------------------------------------

/// An even spread of 0 to 1 over the pixels.
fn spread(x: i32, y: i32) -> f32 {
    let f = |v: f32| v - v.floor();
    f(52.9829189 * f(x as f32 * 0.06711056 + y as f32 * 0.00583715))
}

fn planes(to: &Pic, [left, top, right, bottom]: [i32; 4], stage: &Pic, k: &[f32]) {
    let (wide, code, steps) = (&k[0..4], &k[4..8], &k[8..12]);
    let dither = wide[3] > 0.5;
    let last = [wide[0] as i32 - 1, wide[1] as i32 - 1];
    let number = |v: f32, x: i32, y: i32| (v + if dither { spread(x, y) } else { 0.5 }).floor().clamp(steps[2], steps[1]) * steps[0];
    in_bands(top, bottom, (right - left) * 4, false, |a, b| {
        let width = stage.w as usize;
        let (mut colours, mut below) = (vec![[0.0; 4]; (right - left) as usize], Vec::new());
        // the stage's rows, of 0 to 1; four of them are needed for a row of colours
        let mut held: [(i32, Vec<V4>); 4] = [(); 4].map(|_| (-1, vec![[0.0; 4]; width]));
        let get = |held: &mut (i32, Vec<V4>), y: i32| {
            if held.0 != y {
                held.0 = y;
                stage.read(y, &mut held.1);
                held.1.iter_mut().for_each(|c| *c = c.map(saturate));
            }
        };
        let mut column = vec![[0.0f32; 3]; width];
        for y in a..b {
            if wide[2] < 0.5 {
                get(&mut held[0], y);
                for (x, c) in (left..right).zip(&mut colours) {
                    let p = held[0].1[x as usize];
                    let v = number(code[0] + code[1] * dot3(&k[12..], [p[0], p[1], p[2]]), x, y);
                    *c = [v, v, 0.0, 1.0];
                }
            } else {
                // -1 9 9 -1 down
                column.iter_mut().for_each(|c| *c = [0.0; 3]);
                for (j, weight) in [-1.0f32, 9.0, 9.0, -1.0].into_iter().enumerate() {
                    let row = (2 * y + j as i32 - 1).clamp(0, last[1]);
                    let at = (row & 3) as usize;
                    get(&mut held[at], row);
                    for (c, p) in column.iter_mut().zip(&held[at].1) {
                        for i in 0..3 {
                            c[i] += weight * p[i];
                        }
                    }
                }
                // -1 0 9 16 9 0 -1 across
                for (x, out) in (left..right).zip(&mut colours) {
                    let mut c = [0.0f32; 3];
                    for (dx, weight) in [(-3, -1.0f32), (-1, 9.0), (0, 16.0), (1, 9.0), (3, -1.0)] {
                        let p = column[(2 * x + dx).clamp(0, last[0]) as usize];
                        for i in 0..3 {
                            c[i] += weight * p[i];
                        }
                    }
                    let v = |row: &[f32]| number(code[2] + code[3] / 512.0 * dot3(row, c), x, y);
                    *out = [v(&k[16..]), v(&k[20..]), 0.0, 1.0];
                }
            }
            // SAFETY: each row is one thread's
            write(unsafe { to.row_mut(y) }, to.kind, left as usize, &mut colours, &[], false, &mut below);
        }
    });
}

// ---- light.hlsl: an HDR stage -----------------------------------------------------------------------------------------

const WHITE: f32 = 203.0;
const PEAK: f32 = 1000.0;
const TO_2020: [V3; 3] = [[0.627404, 0.329283, 0.043313], [0.069097, 0.919540, 0.011362], [0.016391, 0.088013, 0.895595]];
const TO_709: [V3; 3] = [[1.660491, -0.587641, -0.072850], [-0.124550, 1.132900, -0.008349], [-0.018151, -0.100579, 1.118730]];

fn mul(m: &[V3; 3], v: V3) -> V3 {
    [dot3(&m[0], v), dot3(&m[1], v), dot3(&m[2], v)]
}

fn pq_light(v: f32) -> f32 {
    let p = saturate(v).powf(1.0 / 78.84375);
    10000.0 * ((p - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * p)).powf(1.0 / 0.159_301_76)
}

fn hlg_light(v: V3) -> V3 {
    let scene = v.map(|v| {
        let v = saturate(v);
        if v <= 0.5 { v * v / 3.0 } else { (((v - 0.55991073) / 0.17883277).exp() + 0.28466892) / 12.0 }
    });
    let by = PEAK * dot3(&scene, [0.2627, 0.6780, 0.0593]).max(1e-6).powf(0.2);
    scene.map(|c| by * c)
}

fn hlg(c: V3) -> V3 {
    let c = c.map(|c| c.max(0.0) / PEAK);
    let most = c[0].max(c[1]).max(c[2]).max(1.0);
    let c = c.map(|c| c / most);
    let by = dot3(&c, [0.2627, 0.6780, 0.0593]).max(1e-7).powf(-1.0 / 6.0);
    c.map(|c| {
        let e = c * by;
        saturate(if e <= 1.0 / 12.0 { (3.0 * e).sqrt() } else { 0.17883277 * (12.0 * e - 0.28466892).max(1e-6).ln() + 0.55991073 })
    })
}

fn raised(v: V3) -> V3 {
    hlg(mul(&TO_2020, v.map(|v| WHITE * saturate(v).powf(2.4))))
}

fn kept(v: V3, light: f32) -> V3 {
    if light < 0.5 {
        raised(v)
    } else if light < 1.5 {
        hlg(v.map(pq_light))
    } else {
        v.map(saturate)
    }
}

fn regraded(v: V3, was: V3, now: V3) -> V3 {
    let light = mul(&TO_709, hlg_light(v));
    hlg(mul(&TO_2020, std::array::from_fn(|i| light[i] * (saturate(now[i]).powf(2.4) + 1e-4) / (saturate(was[i]).powf(2.4) + 1e-4))))
}

// ---- compose.hlsl -----------------------------------------------------------------------------------------------------

const NEAR: f32 = 0.9;

/// compose.hlsl's constants, by its names, and the pictures.
struct Layer<'a> {
    place: [V4; 3],
    mask_place: [V4; 3],
    crop: V4,
    colour: V4,
    rows: &'a [f32],
    uv_map: &'a [f32],
    how: V4,
    size: V4,
    key: V4,
    more: V4,
    change: V4,
    views: &'a [Option<Pic>],
}

/// What a pixel's place in the picture comes to.
#[derive(Clone, Copy, Default)]
struct Spot {
    uv: V2,
    across: V2,
    down: V2,
    /// How much of the pixel the picture covers (0: none).
    cover: f32,
}

impl<'a> Layer<'a> {
    fn new(k: &'a [f32], views: &'a [Option<Pic>]) -> Layer<'a> {
        let v = |i: usize| [k[i], k[i + 1], k[i + 2], k[i + 3]];
        Layer {
            place: [v(0), v(4), v(8)],
            mask_place: [v(12), v(16), v(20)],
            crop: v(24),
            colour: v(28),
            rows: &k[32..44],
            uv_map: &k[44..48],
            how: v(48),
            size: v(52),
            key: v(56),
            more: v(60),
            change: v(64),
            views,
        }
    }

    fn view(&self, i: usize) -> Option<&'a Pic> {
        self.views.get(i).and_then(|v| v.as_ref())
    }

    fn uv(&self, x: i32, y: i32) -> (V2, f32) {
        let p = [x as f32 + 0.5, y as f32 + 0.5, 1.0];
        let z = dot3(&self.place[2], p);
        ([dot3(&self.place[0], p) / z, dot3(&self.place[1], p) / z], z)
    }

    fn spot(&self, x: i32, y: i32) -> Spot {
        let (uv, z) = self.uv(x, y);
        if z <= 0.0 {
            return Spot::default();
        }
        // neighbours in the pixel's 2 x 2 block, as the card takes them
        let by = |a: V2, b: V2| [b[0] - a[0], b[1] - a[1]];
        let across = by(self.uv(x & !1, y).0, self.uv(x | 1, y).0);
        let down = by(self.uv(x, y & !1).0, self.uv(x, y | 1).0);
        self.covered(Spot { uv, across, down, cover: 0.0 })
    }

    fn covered(&self, mut s: Spot) -> Spot {
        let c = self.crop;
        s.cover = 1.0;
        for i in 0..2 {
            let steep = (s.across[i] * s.across[i] + s.down[i] * s.down[i]).sqrt().max(1e-9);
            for far in [(s.uv[i] - c[i]) / steep, (c[2 + i] - s.uv[i]) / steep] {
                s.cover *= if self.size[2] > 0.0 { smoothstep(0.0, 1.0, far / self.size[2].max(1e-6)) } else { saturate(far + 0.5) };
            }
        }
        s
    }

    fn to_rgb(&self, y: f32, c: V2) -> V3 {
        let m = self.rows;
        let v = std::array::from_fn(|i| m[4 * i] * y + m[4 * i + 1] * c[0] + m[4 * i + 2] * c[1] + m[4 * i + 3]);
        self.lit(v)
    }

    fn lit(&self, v: V3) -> V3 {
        if self.place[0][3] > 0.5 { kept(v, self.colour[0]) } else { shown(v, self.colour[0]) }
    }

    /// The colour at a place in the picture.
    fn one(&self, uv: V2) -> V4 {
        if self.how[0] < 0.5 {
            let (Some(y), Some(c)) = (self.view(0), self.view(1)) else { return [0.0; 4] };
            let at = [uv[0] * self.uv_map[0] + self.uv_map[2], uv[1] * self.uv_map[1] + self.uv_map[3]];
            let c = c.sample(at[0] + self.colour[1], at[1] + self.colour[2]);
            let [r, g, b] = self.to_rgb(y.sample(at[0], at[1])[0], [c[0], c[1]]);
            return [r, g, b, 1.0];
        }
        self.view(2).map_or([0.0; 4], |t| t.sample(uv[0], uv[1]))
    }

    /// Noise taken out (non-local means): see the shader.
    fn cleaned(&self, uv: V2, noise: f32) -> V4 {
        let alike = |far: f32, noise: f32| (-(far - 2.0 * noise * noise).max(0.0) / (NEAR * NEAR * noise * noise)).exp();
        // the mean of the 7 x 7 places by how alike the 3 x 3 around them are, `more` a further reason to doubt one
        fn mean<const N: usize>(get: impl Fn(i32, i32) -> [f32; N], shares: impl Fn(f32) -> f32, told: usize, more: impl Fn(i32, i32) -> f32) -> [f32; N] {
            let near: Vec<[f32; N]> = (0..81).map(|i| get(i % 9 - 4, i / 9 - 4)).collect();
            let at = |i: i32, j: i32| &near[((j + 4) * 9 + i + 4) as usize];
            let (mut sum, mut whole, mut most) = ([0.0f32; N], 0.0f32, 0.0f32);
            for j in -3..=3 {
                for i in -3..=3 {
                    if i == 0 && j == 0 {
                        continue;
                    }
                    let mut far = 0.0;
                    for k in 0..9 {
                        let (a, b) = (at(i + k % 3 - 1, j + k / 3 - 1), at(k % 3 - 1, k / 3 - 1));
                        far += (0..told).map(|n| (a[n] - b[n]) * (a[n] - b[n])).sum::<f32>();
                    }
                    let w = shares(far / (9 * told) as f32) * more(i, j);
                    (0..N).for_each(|n| sum[n] += w * at(i, j)[n]);
                    whole += w;
                    most = most.max(w);
                }
            }
            let most = most.max(1e-4);
            std::array::from_fn(|n| (sum[n] + most * at(0, 0)[n]) / (whole + most))
        }
        if self.how[0] > 0.5 {
            let Some(t) = self.view(2) else { return [0.0; 4] };
            return mean(|i, j| t.sample(uv[0] + i as f32 / self.size[0], uv[1] + j as f32 / self.size[1]), |far| alike(far, noise), 3, |_, _| 1.0);
        }
        let (Some(bright), Some(colours)) = (self.view(0), self.view(1)) else { return [0.0; 4] };
        let at = [uv[0] * self.uv_map[0] + self.uv_map[2], uv[1] * self.uv_map[1] + self.uv_map[3]];
        let m = self.rows;
        let spread_y = noise / ((m[0].abs() + m[4].abs() + m[8].abs()) / 3.0).max(1e-3);
        let [y] = mean(|i, j| [bright.sample(at[0] + i as f32 / bright.w as f32, at[1] + j as f32 / bright.h as f32)[0]], |far| alike(far, spread_y), 1, |_, _| 1.0);
        let spread_c = spread_y * 0.35;
        let half = [colours.w as f32, colours.h as f32];
        let c = mean(
            |i, j| {
                let c = colours.sample(at[0] + i as f32 / half[0] + self.colour[1], at[1] + j as f32 / half[1] + self.colour[2]);
                [c[0], c[1]]
            },
            |far| alike(far, spread_c),
            2,
            |i, j| {
                let there = bright.sample(at[0] + i as f32 / half[0], at[1] + j as f32 / half[1])[0] - y;
                (-there * there / (2.25 * spread_y * spread_y)).exp()
            },
        );
        let [r, g, b] = self.to_rgb(y, c);
        [r, g, b, 1.0]
    }

    /// Two pictures of one size on their way from the first to the second.
    fn changing(&self, uv: V2) -> V4 {
        let (Some(first), Some(second)) = (self.view(2), self.view(6)) else { return [0.0; 4] };
        let within = |t: &Pic, uv: V2| if uv.iter().all(|v| (0.0..=1.0).contains(v)) { t.sample(uv[0], uv[1]) } else { [0.0; 4] };
        let (kind, k) = (self.change[0] as i32, self.change[1]);
        let mut way = [self.change[3].cos(), self.change[3].sin()];
        if kind == 3 || kind == 4 {
            let far = way[0].abs().max(way[1].abs());
            way = way.map(|w| w / far);
            let b = within(second, [uv[0] + way[0] * (1.0 - k), uv[1] + way[1] * (1.0 - k)]);
            let a = within(first, if kind == 3 { [uv[0] - way[0] * k, uv[1] - way[1] * k] } else { uv });
            return std::array::from_fn(|i| b[i] + a[i] * (1.0 - b[3]));
        }
        let (a, b) = (first.sample(uv[0], uv[1]), second.sample(uv[0], uv[1]));
        if kind == 1 {
            return lerp4(a, b, k);
        }
        if kind == 5 || kind == 6 {
            let v = if kind == 5 { 0.0 } else { 1.0 };
            let shade = |by: f32| [v * by, v * by, v * by, by];
            return if k < 0.5 { lerp4(a, shade(a[3]), k * 2.0) } else { lerp4(shade(b[3]), b, k * 2.0 - 1.0) };
        }
        let wide = self.size[0] / self.size[1];
        let p = [(uv[0] - 0.5) * wide, uv[1] - 0.5];
        let half_w = wide * 0.5;
        let along = p[0] * way[0] + p[1] * way[1];
        let reach = way[0].abs() * half_w + way[1].abs() * 0.5;
        let at = match kind {
            2 => along / (2.0 * reach) + 0.5,
            7 => (p[0] * p[0] + p[1] * p[1]).sqrt() / (half_w * half_w + 0.25).sqrt(),
            8 => {
                let turns = (p[0].atan2(-p[1]) - self.change[3]) / std::f32::consts::TAU + 2.0;
                turns - turns.floor()
            }
            _ => along.abs() / reach,
        };
        let soft = self.change[2].max(1e-4);
        lerp4(b, a, smoothstep(0.0, 1.0, (at - k * (1.0 + soft) + soft) / soft))
    }

    /// The colour a pixel takes from the picture.
    fn colour_at(&self, s: &Spot) -> V4 {
        if self.how[0] > 1.5 {
            let c = self.colour;
            return [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]];
        }
        if self.change[0] > 0.5 {
            return self.changing(s.uv);
        }
        let uv = [s.uv[0].clamp(self.crop[0], self.crop[2]), s.uv[1].clamp(self.crop[1], self.crop[3])];
        let (n, m) = self.places(s.across, s.down);
        let mut c = [0.0f32; 4];
        for j in 0..m {
            for i in 0..n {
                let (a, d) = ((i as f32 + 0.5) / n as f32 - 0.5, (j as f32 + 0.5) / m as f32 - 0.5);
                let to = [uv[0] + s.across[0] * a + s.down[0] * d, uv[1] + s.across[1] * a + s.down[1] * d];
                let one = if self.more[3] > 0.0 { self.cleaned(to, self.more[3]) } else { self.one(to) };
                (0..4).for_each(|i| c[i] += one[i]);
            }
        }
        c.map(|c| c / (n * m) as f32)
    }

    /// How many places across and down a pixel takes its colour from: enough to miss none of the picture's.
    fn places(&self, across: V2, down: V2) -> (i32, i32) {
        let n = |d: V2| (((d[0] * self.size[0]).hypot(d[1] * self.size[1]) * 0.5 - 0.02).ceil() as i32).clamp(1, 8);
        (n(across), n(down))
    }

    /// The colour as it is laid down: corrected, cut out, mixed with what is below.
    fn finish(&self, x: i32, y: i32, c: V4, cover: f32) -> V4 {
        let mut alpha = c[3];
        let mut s = if alpha > 0.0 { [c[0], c[1], c[2]].map(|v| v / alpha.max(1e-6)) } else { [0.0; 3] };
        let (kind, side) = (self.place[0][3], self.how[3]);
        let hdr = kind > 0.5 && kind < 1.5;
        if hdr && self.how[0] > 0.5 && self.place[1][3] < 0.5 {
            s = raised(s);
        }
        let full = s;
        let changed = hdr && (self.more[0] > 0.5 || side > 1.5);
        if changed || kind > 1.5 {
            s = shown(s, 2.0);
        }
        let plain = s;
        if self.more[0] > 0.5 {
            let (stays, out) = self.keyed(s);
            alpha *= stays;
            s = out;
        }
        if let Some(t) = self.view(3).filter(|_| side > 1.5) {
            s = t.sample3(s.map(|v| saturate(v) * ((side - 1.0) / side) + 0.5 / side));
        }
        if changed {
            s = regraded(full, plain, s);
        }
        let mut a = alpha * cover * self.how[2];
        if self.more[2] > 0.5 {
            let p = [x as f32 + 0.5, y as f32 + 0.5, 1.0];
            let w: V3 = std::array::from_fn(|i| dot3(&self.mask_place[i], p));
            let at = [w[0] / w[2], w[1] / w[2]];
            let inside = w[2] > 0.0 && at.iter().all(|v| (0.0..=1.0).contains(v));
            let there = self.view(5).filter(|_| inside).map_or(0.0, |t| t.sample(at[0], at[1])[3]);
            a *= if self.more[2] > 1.5 { 1.0 - there } else { there };
        }
        let mode = self.how[1] as i32;
        if mode == 1 {
            a = (a > spread(x, y)) as u8 as f32;
        }
        if mode < 2 {
            let dither = if self.size[3] > 0.0 { (spread(x, y) - 0.5) * self.size[3] } else { 0.0 };
            return [s[0] * a + dither, s[1] * a + dither, s[2] * a + dither, a];
        }
        let b = self.view(4).map_or([0.0; 4], |t| t.load(x.min(t.w - 1), y.min(t.h - 1), 0));
        let under = if b[3] > 0.0 { [b[0], b[1], b[2]].map(|v| v / b[3].max(1e-6)) } else { [0.0; 3] };
        let mixed = blend(mode, under, s);
        let c = |i: usize| a * (1.0 - b[3]) * s[i] + a * b[3] * mixed[i] + (1.0 - a) * b[i];
        [c(0), c(1), c(2), a + (1.0 - a) * b[3]]
    }

    /// A colour taken out: how much of the pixel stays, and its colour without the screen's.
    fn keyed(&self, mut s: V3) -> (f32, V3) {
        const Y: V3 = [0.2126, 0.7152, 0.0722];
        let parts = |s: V3| {
            let y = dot3(&Y, s);
            (y, [(s[2] - y) / 1.8556, (s[0] - y) / 1.5748])
        };
        let key = self.key;
        let (mut y, mut c) = parts(s);
        let stays = smoothstep(key[2], key[3].max(key[2] + 1e-4), (c[0] - key[0]).hypot(c[1] - key[1]));
        let light = self.mask_place[0][3];
        if light > 0.0 && stays < 1.0 {
            let lit = [light + 1.5748 * key[1], light - 0.18732 * key[0] - 0.46812 * key[1], light + 1.8556 * key[0]];
            s = std::array::from_fn(|i| ((s[i] - (1.0 - stays) * lit[i]) / stays.max(1e-3)).max(0.0).min(s[i].max(1.0)));
            (y, c) = parts(s);
        }
        let long = (key[0] + 1e-9).hypot(key[1] + 1e-9);
        let way = [(key[0] + 1e-9) / long, (key[1] + 1e-9) / long];
        let much = (c[0] * way[0] + c[1] * way[1]).max(0.0) * self.more[1];
        let c = [c[0] - way[0] * much, c[1] - way[1] * much];
        (stays, [y + 1.5748 * c[1], y - 0.18732 * c[0] - 0.46812 * c[1], y + 1.8556 * c[0]])
    }

    fn draw(&self, to: &Pic, [left, top, right, bottom]: [i32; 4], over: bool) {
        // a picture laid down straight, one place a pixel: its rows are read as a video's are
        let p = &self.place;
        let straight = p[0][1] == 0.0 && p[1][0] == 0.0 && p[2][..3] == [0.0, 0.0, 1.0];
        let (across, down) = ([p[0][0], 0.0], [0.0, p[1][1]]);
        let kind = self.how[0];
        let plain = straight && kind < 1.5 && self.change[0] <= 0.5 && self.more[3] <= 0.0 && self.places(across, down) == (1, 1);
        let dear = p[0][3] > 0.5 || kind < 0.5 && self.colour[0] > 0.5 || !plain && kind < 1.5 || self.more[0] > 0.5 || self.how[3] > 1.5;
        // only where the picture is: the rest of the target stays as it is
        let (mut left, mut top, mut right, mut bottom) = (left, top, right, bottom);
        if straight && p[0][0] > 0.0 && p[1][1] > 0.0 {
            let pad = 2.0;
            let edge = |i: usize, at: f32, pad: f32| (at - p[i][2]) / p[i][i] + pad;
            (left, top) = (left.max(edge(0, self.crop[0], -pad).clamp(-1.0, 1e6) as i32), top.max(edge(1, self.crop[1], -pad).clamp(-1.0, 1e6) as i32));
            (right, bottom) = (right.min(edge(0, self.crop[2], pad).clamp(0.0, 1e6) as i32), bottom.min(edge(1, self.crop[3], pad).clamp(0.0, 1e6) as i32));
            if left >= right || top >= bottom {
                return;
            }
        }
        let n = (right - left) as usize;
        // the axes of the picture's rows, kept inside the part shown as each place is
        let axis = |i: usize, count: usize, first: i32, size: i32, scale: f32, shift: f32| {
            let (lo, hi) = (self.crop[i], self.crop[2 + i]);
            let at = (0..count).map(|k| {
                let uv = (p[i][i] * (first as f32 + k as f32 + 0.5) + p[i][2]).clamp(lo, hi);
                let (a, b, f) = neighbours((uv * scale + shift) * size as f32 - 0.5, size);
                (a as u32, b as u32, f)
            });
            let at: Vec<_> = at.collect();
            let straight = at.first().map(|a| a.0 as usize).filter(|&f| at.iter().enumerate().all(|(i, a)| a.0 as usize == f + i && a.2 == 0.0));
            Axis { at, straight }
        };
        let m = (bottom - top) as usize;
        let u = self.uv_map;
        let both = |pic: &Pic, scale: V2, shift: V2| [axis(0, n, left, pic.w, scale[0], shift[0]), axis(1, m, top, pic.h, scale[1], shift[1])];
        let axes = match (self.view(0), self.view(1)) {
            (Some(y), Some(c)) if plain && kind < 0.5 => {
                Some(Axes { bright: both(y, [u[0], u[1]], [u[2], u[3]]), colours: both(c, [u[0], u[1]], [u[2] + self.colour[1], u[3] + self.colour[2]]) })
            }
            _ => None,
        };
        let still = self.view(2).filter(|_| plain && kind > 0.5).map(|t| (t, both(t, [1.0; 2], [0.0; 2])));
        in_bands(top, bottom, right - left, dear, |a, b| {
            let mut video = axes.as_ref().and_then(|x| Some((Video::new(self.view(0)?, self.view(1)?, x, self.rows), x)));
            let mut rows = still.as_ref().map(|(t, x)| (Rows::<4>::new(t, &x[0]), x));
            let (mut colours, mut kept, mut below) = (vec![[0.0; 4]; n], vec![false; n], Vec::new());
            for y in a..b {
                let fast = if let Some((v, x)) = &mut video {
                    v.row(x, (y - top) as usize, &mut colours);
                    let simple = p[0][3] <= 0.5 && self.colour[0] < 0.5;
                    for c in &mut colours {
                        let v = [c[0], c[1], c[2]];
                        let [r, g, b] = if simple { v.map(saturate) } else { self.lit(v) };
                        *c = [r, g, b, 1.0];
                    }
                    true
                } else if let Some((r, x)) = &mut rows {
                    r.row(x[1].at[(y - top) as usize], &mut colours);
                    true
                } else {
                    false
                };
                for (i, (c, k)) in colours.iter_mut().zip(&mut kept).enumerate() {
                    let x = left + i as i32;
                    let s = if straight {
                        self.covered(Spot { uv: [p[0][0] * (x as f32 + 0.5) + p[0][2], p[1][1] * (y as f32 + 0.5) + p[1][2]], across, down, cover: 0.0 })
                    } else {
                        self.spot(x, y)
                    };
                    *k = s.cover > 0.0;
                    if *k {
                        *c = self.finish(x, y, if fast { *c } else { self.colour_at(&s) }, s.cover);
                    }
                }
                // SAFETY: each row is one thread's
                write(unsafe { to.row_mut(y) }, to.kind, left as usize, &mut colours, &kept, over, &mut below);
            }
        });
    }
}

// ---- the photo editor's ways to lay one colour over another ----

fn lum(c: V3) -> f32 {
    dot3(&c, [0.3, 0.59, 0.11])
}

fn low(c: V3) -> f32 {
    c[0].min(c[1]).min(c[2])
}

fn top_of(c: V3) -> f32 {
    c[0].max(c[1]).max(c[2])
}

fn set_lum(c: V3, want: f32) -> V3 {
    let by = want - lum(c);
    let mut c = c.map(|v| v + by);
    let (l, n, x) = (lum(c), low(c), top_of(c));
    if n < 0.0 {
        c = c.map(|v| l + (v - l) * l / (l - n));
    }
    if x > 1.0 {
        c = c.map(|v| l + (v - l) * (1.0 - l) / (x - l));
    }
    c
}

fn set_sat(c: V3, s: f32) -> V3 {
    let n = low(c);
    let r = top_of(c) - n;
    if r > 0.0 { c.map(|v| (v - n) * s / r) } else { [0.0; 3] }
}

fn dodge(b: f32, s: f32) -> f32 {
    if b <= 0.0 { 0.0 } else if s >= 1.0 { 1.0 } else { (b / (1.0 - s)).min(1.0) }
}

fn burn(b: f32, s: f32) -> f32 {
    if b >= 0.999999 { 1.0 } else if s <= 0.0 { 0.0 } else { 1.0 - ((1.0 - b) / s).min(1.0) }
}

fn hard(b: f32, s: f32) -> f32 {
    if s <= 0.5 { b * 2.0 * s } else { b + (2.0 * s - 1.0) - b * (2.0 * s - 1.0) }
}

fn soft(b: f32, s: f32) -> f32 {
    let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
    if s <= 0.5 { b - (1.0 - 2.0 * s) * b * (1.0 - b) } else { b + (2.0 * s - 1.0) * (d - b) }
}

fn channel(mode: i32, b: f32, s: f32) -> f32 {
    match mode {
        2 => b.min(s),
        3 => b * s,
        4 => burn(b, s),
        5 => (b + s - 1.0).max(0.0),
        7 => b.max(s),
        8 => b + s - b * s,
        9 => dodge(b, s),
        10 => (b + s).min(1.0),
        12 => hard(s, b),
        13 => soft(b, s),
        14 => hard(b, s),
        15 if s <= 0.5 => burn(b, 2.0 * s),
        15 => dodge(b, 2.0 * s - 1.0),
        16 => saturate(b + 2.0 * s - 1.0),
        17 if s <= 0.5 => b.min(2.0 * s),
        17 => b.max(2.0 * s - 1.0),
        18 => (b + s >= 0.999999) as u8 as f32,
        19 => (b - s).abs(),
        20 => b + s - 2.0 * b * s,
        21 => (b - s).max(0.0),
        22 if s <= 0.0 => (b > 0.0) as u8 as f32,
        22 => (b / s).min(1.0),
        _ => s,
    }
}

fn blend(mode: i32, b: V3, s: V3) -> V3 {
    match mode {
        6 if lum(s) < lum(b) => s,
        11 if lum(s) > lum(b) => s,
        6 | 11 => b,
        23 => set_lum(set_sat(s, top_of(b) - low(b)), lum(b)),
        24 => set_lum(set_sat(b, top_of(s) - low(s)), lum(b)),
        25 => set_lum(s, lum(b)),
        26 => set_lum(b, lum(s)),
        _ => std::array::from_fn(|i| channel(mode, b[i], s[i])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_go_there_and_back() {
        for h in 0..=u16::MAX {
            let v = of_half(h);
            if v.is_nan() {
                assert!(of_half(to_half(v)).is_nan());
            } else {
                assert_eq!(to_half(v), h, "{v}");
            }
        }
        for (v, h) in [(1.0, 0x3C00), (0.5, 0x3800), (-2.0, 0xC000), (65504.0, 0x7BFF), (65520.0, 0x7C00), (1e9, 0x7C00), (6e-8, 1), (1e-9, 0), (1.0 + 1.0 / 2048.0, 0x3C00), (1.0 + 3.0 / 2048.0, 0x3C02)] {
            assert_eq!(to_half(v), h, "{v}");
        }
        // the processor's own way gives the same
        let all: Vec<f32> = (0..200_003u32).map(|i| f32::from_bits(i.wrapping_mul(2_654_435_761))).filter(|v| !v.is_nan()).collect();
        let mut out = vec![0; all.len() * 2];
        into_halves(&all, &mut out);
        assert!(all.iter().zip(out.as_chunks::<2>().0).all(|(v, o)| to_half(*v) == u16::from_le_bytes(*o)));
        let mut back = vec![0.0; all.len()];
        from_halves(&out, &mut back);
        assert!(back.iter().zip(out.as_chunks::<2>().0).all(|(v, o)| of_half(u16::from_le_bytes(*o)).to_bits() == v.to_bits()));
    }
}
