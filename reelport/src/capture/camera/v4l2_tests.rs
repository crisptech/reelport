//! A stand-in camera drives the whole path (list, formats, streaming, unplugging, refusals, damaged answers), and the
//! structures' sizes and ioctl numbers are checked against the layout computed field by field.

use super::*;
use crate::capture::camera::{Camera, Picture};

// ---- the layout -------------------------------------------------------------------------------------------------------

/// (size, alignment) of fields laid out as C lays them: each field's offset, and the structure's size.
fn layout(fields: &[(usize, usize)]) -> (Vec<usize>, usize) {
    let (mut at, mut widest, mut offsets) = (0usize, 1usize, Vec::new());
    for &(size, align) in fields {
        at = at.div_ceil(align) * align;
        offsets.push(at);
        at += size;
        widest = widest.max(align);
    }
    (offsets, at.div_ceil(widest) * widest)
}

const U32: (usize, usize) = (4, 4);
const I64: (usize, usize) = (8, 8);
const fn bytes(n: usize) -> (usize, usize) {
    (n, 1)
}
const fn words(n: usize) -> (usize, usize) {
    (4 * n, 4)
}

#[test]
fn the_structures_have_the_sizes_and_offsets_their_fields_give() {
    let (at, size) = layout(&[bytes(16), bytes(32), bytes(32), U32, U32, U32, words(3)]);
    assert_eq!((size, at[1], at[4], at[5]), (CAPABILITY, 16, 84, 88));
    let (at, size) = layout(&[U32, U32, U32, bytes(32), U32, U32, words(3)]);
    assert_eq!((size, at[4]), (FMTDESC, 44));
    // v4l2_pix_format is twelve words; v4l2_format's union (200 octets) is aligned to 8 (it holds pointers)
    let (pix, pix_size) = layout(&[U32; 12]);
    let (at, size) = layout(&[U32, (200, 8)]);
    assert_eq!((size, pix_size), (FORMAT, 48));
    let inside: Vec<usize> = pix.iter().map(|o| at[1] + o).collect();
    // width, height, pixel format, field, row pitch, colour space, priv, encoding, range
    assert_eq!([inside[0], inside[1], inside[2], inside[3], inside[4], inside[6], inside[7], inside[9], inside[10]], [8, 12, 16, 20, 24, 32, 36, 44, 48]);
    let (_, size) = layout(&[U32, U32, U32, U32, bytes(1), bytes(3)]);
    assert_eq!(size, REQUESTBUFFERS);
    let (timecode, timecode_size) = layout(&[U32, U32, bytes(1), bytes(1), bytes(1), bytes(1), bytes(4)]);
    assert_eq!((timecode[2], timecode_size), (8, 16));
    // index, type, used, flags, field, time (seconds, microseconds), timecode, sequence, memory, m, length, reserved, fd
    let (at, size) = layout(&[U32, U32, U32, U32, U32, I64, I64, (16, 4), U32, U32, I64, U32, U32, U32]);
    assert_eq!(size, BUFFER);
    assert_eq!([at[2], at[3], at[5], at[6], at[9], at[10], at[11]], [8, 12, 24, 32, 60, 64, 72]);
    let (_, size) = layout(&[U32, (200, 4)]);
    assert_eq!(size, STREAMPARM);
    // (in the capture parameters, after two words, the time per frame: offset 12 in the whole)
    let (at, _) = layout(&[U32, U32, U32, words(2)]);
    assert_eq!(at[3], 12);
    let (at, size) = layout(&[U32, U32, U32, words(6), words(2)]);
    assert_eq!((size, at[3]), (FRMSIZEENUM, 12));
    let (at, size) = layout(&[U32, U32, U32, U32, U32, words(6), words(2)]);
    assert_eq!((size, at[5]), (FRMIVALENUM, 20));
}

#[test]
fn the_ioctl_numbers_are_the_kernels() {
    let known = [
        (QUERYCAP, 0x8068_5600u32),
        (ENUM_FMT, 0xC040_5602),
        (G_FMT, 0xC0D0_5604),
        (S_FMT, 0xC0D0_5605),
        (REQBUFS, 0xC014_5608),
        (QUERYBUF, 0xC058_5609),
        (QBUF, 0xC058_560F),
        (DQBUF, 0xC058_5611),
        (STREAMON, 0x4004_5612),
        (STREAMOFF, 0x4004_5613),
        (G_PARM, 0xC0CC_5615),
        (S_PARM, 0xC0CC_5616),
        (ENUM_FRAMESIZES, 0xC02C_564A),
        (ENUM_FRAMEINTERVALS, 0xC034_564B),
    ];
    for (i, (got, want)) in known.into_iter().enumerate() {
        assert_eq!(got, want, "number {i}: {got:#010x}");
    }
    assert_eq!(fourcc(b"YUYV"), 0x5659_5559);
    assert_eq!(fourcc(b"NV12"), 0x3231_564E);
}

// ---- the stand-in -----------------------------------------------------------------------------------------------------

/// (pixel format, sizes, each with its intervals as (numerator, denominator))
type Offer = (u32, Vec<(u32, u32, Vec<(u32, u32)>)>);

#[derive(Clone)]
struct Setup {
    capabilities: u32,
    device_caps: u32,
    offers: Vec<Offer>,
    /// Frame sizes given as a range (min, max, step for width and height) and intervals as a range.
    stepwise: Option<([u32; 6], [u32; 6])>,
    no_sizes: bool,
    no_intervals: bool,
    padding: u32,
    /// The device's own rows apart from what it is set to: None: the true one.
    pitch: Option<u32>,
    open_error: Option<i32>,
    /// How many buffers it says it gave, whatever was asked.
    gives: Option<u32>,
    /// The first this many takes fail with a passing fault.
    faults: u32,
    /// (request, errno)
    errors: Vec<(u32, i32)>,
    /// Gives back another size than asked.
    other_size: bool,
    colour: (u32, u32, u32, u32),
    /// Frames until the camera is gone.
    unplug_after: Option<u32>,
    monotonic: bool,
    /// Frames (by number) flagged as damaged, and cut short.
    damaged_frames: Vec<u32>,
    short_frames: Vec<u32>,
    /// Damages answers and fails requests at random with this seed.
    damage: Option<u64>,
    /// How long a frame takes.
    every: Duration,
}

impl Default for Setup {
    fn default() -> Setup {
        let small = vec![(64, 48, vec![(1, 30), (1, 15)])];
        Setup {
            capabilities: CAP_VIDEO_CAPTURE | CAP_STREAMING | CAP_DEVICE_CAPS,
            device_caps: CAP_VIDEO_CAPTURE | CAP_STREAMING,
            offers: vec![(fourcc(b"YUYV"), small.clone()), (fourcc(b"NV12"), small), (fourcc(b"H264"), vec![(1920, 1080, vec![(1, 30)])])],
            stepwise: None,
            no_sizes: false,
            no_intervals: false,
            padding: 0,
            pitch: None,
            open_error: None,
            gives: None,
            faults: 0,
            errors: Vec::new(),
            other_size: false,
            colour: (1, PIX_PRIV_MAGIC, 0, 0),
            unplug_after: None,
            monotonic: true,
            damaged_frames: Vec::new(),
            short_frames: Vec::new(),
            damage: None,
            every: Duration::from_millis(5),
        }
    }
}

#[derive(Default)]
struct Log {
    requests: Vec<u32>,
    queued: VecDeque<u32>,
    frames: u32,
    stamped: Vec<f64>,
    streaming: bool,
    closed: bool,
    rate: (u32, u32),
}

struct Stand {
    nodes: Vec<(&'static str, Setup)>,
    log: Arc<Mutex<Log>>,
}

impl Stand {
    fn new(setup: Setup) -> Arc<Stand> {
        Arc::new(Stand { nodes: vec![("/dev/video0", setup)], log: Arc::default() })
    }
}

impl System for Stand {
    fn nodes(&self) -> Vec<String> {
        self.nodes.iter().map(|n| n.0.to_string()).collect()
    }

    fn open(&self, id: &str) -> Result<Box<dyn Driver>, i32> {
        let Some((_, setup)) = self.nodes.iter().find(|n| n.0 == id) else { return Err(ENOENT) };
        if let Some(e) = setup.open_error {
            return Err(e);
        }
        let seed = setup.damage.unwrap_or(0) * 2_654_435_761 + 1;
        Ok(Box::new(Device { s: setup.clone(), log: self.log.clone(), pixel: fourcc(b"YUYV"), size: (64, 48), buffers: Vec::new(), seed, due: Instant::now() }))
    }
}

struct Device {
    s: Setup,
    log: Arc<Mutex<Log>>,
    pixel: u32,
    size: (u32, u32),
    buffers: Vec<Vec<u8>>,
    seed: u64,
    due: Instant,
}

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// The picture of frame `n`: luma n + x + y, chroma U 90 and V 170.
fn luma(n: u32, x: u32, y: u32) -> u8 {
    (n + x + y) as u8
}

/// A camera's JPEG picture (64x48), as its bytes and as NV12.
fn jpeg_picture() -> (Vec<u8>, Vec<u8>) {
    const FILE: &[u8] = include_bytes!("../../../fixtures/j64.avi");
    let a = crate::avi::read(&mut std::io::Cursor::new(FILE)).unwrap();
    let c = a.video().next().unwrap().chunks[0];
    let data = FILE[c.offset as usize..][..c.size as usize].to_vec();
    let mut j = Unpacked::default();
    let nv12 = j.nv12(&data).unwrap().data.to_vec();
    (data, nv12)
}

impl Device {
    fn pitch(&self) -> u32 {
        let row = if self.pixel == fourcc(b"YUYV") { 2 * self.size.0 } else { self.size.0 };
        self.s.pitch.unwrap_or(row + self.s.padding)
    }

    fn sizeimage(&self) -> usize {
        let rows = if self.pixel == fourcc(b"YUYV") { self.size.1 } else { self.size.1 * 3 / 2 };
        self.pitch() as usize * rows as usize
    }

    fn draw(&mut self, index: usize, n: u32) {
        let (w, h) = self.size;
        let pitch = self.pitch() as usize;
        let yuy2 = self.pixel == fourcc(b"YUYV");
        let b = &mut self.buffers[index];
        b.fill(0x55);
        if self.pixel == fourcc(b"MJPG") {
            let jpeg = jpeg_picture().0;
            let n = jpeg.len().min(b.len());
            b[..n].copy_from_slice(&jpeg[..n]);
            return;
        }
        // (a damaged answer may have made the buffer anything)
        let mut put = |at: usize, v: u8| {
            if let Some(o) = b.get_mut(at) {
                *o = v;
            }
        };
        for y in 0..h {
            for x in 0..w {
                if yuy2 {
                    put(y as usize * pitch + 2 * x as usize, luma(n, x, y));
                    put(y as usize * pitch + 2 * x as usize + 1, if x % 2 == 0 { 90 } else { 170 });
                } else {
                    put(y as usize * pitch + x as usize, luma(n, x, y));
                    if y < h / 2 {
                        put((h + y) as usize * pitch + x as usize, if x % 2 == 0 { 90 } else { 170 });
                    }
                }
            }
        }
    }

    fn answer(&mut self, request: u32, a: &mut [u8]) -> Result<(), i32> {
        let mut log = self.log.lock().unwrap();
        log.requests.push(request);
        if let Some(&(_, e)) = self.s.errors.iter().find(|e| e.0 == request) {
            return Err(e);
        }
        let offer = |pixel: u32| self.s.offers.iter().find(|o| o.0 == pixel);
        let index = get32(a, 0) as usize;
        match request {
            QUERYCAP => {
                a[16..25].copy_from_slice(b"Stand-in\0");
                put32(a, 84, self.s.capabilities);
                put32(a, 88, self.s.device_caps);
            }
            ENUM_FMT => {
                assert_eq!(get32(a, 4), BUF_TYPE_VIDEO_CAPTURE);
                put32(a, 44, self.s.offers.get(index).ok_or(EINVAL)?.0);
            }
            ENUM_FRAMESIZES => {
                if self.s.no_sizes {
                    return Err(ENOTTY);
                }
                if let Some((range, _)) = self.s.stepwise {
                    if index > 0 {
                        return Err(EINVAL);
                    }
                    put32(a, 8, 3);
                    range.iter().enumerate().for_each(|(i, &v)| put32(a, 12 + 4 * i, v));
                } else {
                    let size = offer(get32(a, 4)).and_then(|o| o.1.get(index)).ok_or(EINVAL)?;
                    put32(a, 8, 1);
                    put32(a, 12, size.0);
                    put32(a, 16, size.1);
                }
            }
            ENUM_FRAMEINTERVALS => {
                if self.s.no_intervals {
                    return Err(ENOTTY);
                }
                if let Some((_, range)) = self.s.stepwise {
                    if index > 0 {
                        return Err(EINVAL);
                    }
                    put32(a, 16, 3);
                    range.iter().enumerate().for_each(|(i, &v)| put32(a, 20 + 4 * i, v));
                } else {
                    let (w, h) = (get32(a, 8), get32(a, 12));
                    let size = offer(get32(a, 4)).and_then(|o| o.1.iter().find(|s| (s.0, s.1) == (w, h))).ok_or(EINVAL)?;
                    let &(num, den) = size.2.get(index).ok_or(EINVAL)?;
                    put32(a, 16, 1);
                    put32(a, 20, num);
                    put32(a, 24, den);
                }
            }
            G_FMT => {
                put32(a, 8, self.size.0);
                put32(a, 12, self.size.1);
            }
            S_FMT => {
                assert_eq!((get32(a, 0), get32(a, 20), get32(a, 36)), (BUF_TYPE_VIDEO_CAPTURE, 1, PIX_PRIV_MAGIC));
                self.pixel = get32(a, 16);
                self.size = (get32(a, 8), get32(a, 12));
                if self.s.other_size {
                    put32(a, 8, 32);
                }
                put32(a, 24, self.pitch());
                put32(a, 28, self.sizeimage() as u32);
                let (space, private, encoding, range) = self.s.colour;
                put32(a, 32, space);
                put32(a, 36, private);
                put32(a, 44, encoding);
                put32(a, 48, range);
            }
            S_PARM => log.rate = (get32(a, 16), get32(a, 12)),
            G_PARM => {
                put32(a, 12, 1);
                put32(a, 16, 25);
            }
            REQBUFS => {
                assert_eq!((get32(a, 4), get32(a, 8)), (BUF_TYPE_VIDEO_CAPTURE, MEMORY_MMAP));
                if let Some(n) = self.s.gives {
                    put32(a, 0, n);
                }
            }
            QUERYBUF => {
                put32(a, 64, index as u32 * 0x10_0000);
                put32(a, 72, self.sizeimage() as u32);
            }
            QBUF => {
                assert_eq!((get32(a, 4), get32(a, 60)), (BUF_TYPE_VIDEO_CAPTURE, MEMORY_MMAP));
                if index >= self.buffers.len() || log.queued.contains(&(index as u32)) {
                    return Err(EINVAL);
                }
                log.queued.push_back(index as u32);
            }
            DQBUF => {
                if self.s.faults > 0 {
                    self.s.faults -= 1;
                    return Err(EIO);
                }
                if self.s.unplug_after.is_some_and(|n| log.frames >= n) {
                    return Err(ENODEV);
                }
                assert!(log.streaming || self.s.damage.is_some(), "taken before the stream is on");
                let i = log.queued.pop_front().ok_or(EAGAIN)?;
                let n = log.frames;
                log.frames += 1;
                drop(log);
                self.draw(i as usize, n);
                let mut log = self.log.lock().unwrap();
                // captured 2 ms ago
                let now = qpc_seconds() - 0.002;
                put32(a, 0, i);
                let used = if self.s.short_frames.contains(&n) { 100 } else { self.sizeimage() };
                put32(a, 8, used as u32);
                let mut flags = if self.s.monotonic { BUF_FLAG_TIMESTAMP_MONOTONIC } else { 0 };
                if self.s.damaged_frames.contains(&n) {
                    flags |= BUF_FLAG_ERROR;
                }
                put32(a, 12, flags);
                a[24..32].copy_from_slice(&(now.floor() as i64).to_ne_bytes());
                a[32..40].copy_from_slice(&((now.fract() * 1e6) as i64).to_ne_bytes());
                log.stamped.push(now);
            }
            STREAMON => log.streaming = true,
            STREAMOFF => log.streaming = false,
            _ => return Err(ENOTTY),
        }
        Ok(())
    }
}

impl Driver for Device {
    fn ioctl(&mut self, request: u32, arg: &mut [u8]) -> Result<(), i32> {
        assert_eq!(arg.len(), ((request >> 16) & 0x3FFF) as usize, "the structure of request {request:#x}");
        let mut r = self.answer(request, arg);
        if self.s.damage.is_some() {
            match random(&mut self.seed) % 24 {
                0 => r = Err([EPERM, ENOENT, EIO, EAGAIN, EBUSY, ENODEV, EINVAL, ENOTTY, 99][random(&mut self.seed) as usize % 9]),
                1..=4 => {
                    for _ in 0..1 + random(&mut self.seed) % 6 {
                        let at = random(&mut self.seed) as usize % (arg.len() / 4);
                        let v = [0, 1, 2, 3, 0x7F, 0x4000, 0x1_0000, u32::MAX, random(&mut self.seed) as u32][random(&mut self.seed) as usize % 9];
                        put32(arg, 4 * at, v);
                    }
                }
                _ => {}
            }
        }
        r
    }

    fn map(&mut self, index: u32, _offset: u32, length: usize) -> Result<(), i32> {
        if length > 1 << 22 || index as usize != self.buffers.len() {
            return Err(EINVAL);
        }
        self.buffers.push(vec![0; length.max(if self.s.damage.is_some() { 0 } else { self.sizeimage() })]);
        Ok(())
    }

    fn buffer(&self, index: u32) -> &[u8] {
        self.buffers.get(index as usize).map_or(&[], |b| b)
    }

    fn wait(&mut self, ms: i32) -> Result<bool, i32> {
        if self.s.damage.is_some() {
            return Ok(true);
        }
        let now = Instant::now();
        if self.due > now {
            std::thread::sleep((self.due - now).min(Duration::from_millis(ms as u64)));
        }
        if Instant::now() < self.due {
            return Ok(false);
        }
        self.due = Instant::now() + self.s.every;
        Ok(true)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.log.lock().unwrap().closed = true;
    }
}

fn wait_for(seconds: f64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    while !done() {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn open(stand: &Arc<Stand>, want: Want) -> Result<Camera, Error> {
    open_on(stand.clone(), "/dev/video0", &want, 0, 0)
}

fn refused(r: Result<Camera, Error>) -> (Kind, String) {
    match r {
        Ok(_) => panic!("it opened"),
        Err(e) => (e.kind, e.text),
    }
}

fn of(subtype: &str) -> Want {
    Want { subtype: subtype.into(), ..Want::default() }
}

/// The snapshot holds frame number `n`'s picture exactly; its number.
fn check_picture(p: &Picture) -> u32 {
    let (w, h) = (p.w, p.h);
    let n = p.nv12[0] as u32;
    for y in 0..h {
        for x in 0..w {
            assert_eq!(p.nv12[(y * w + x) as usize], luma(n, x, y), "luma at {x},{y}");
        }
    }
    let chroma = &p.nv12[(w * h) as usize..];
    assert!(chroma.chunks(2).all(|c| c == [90, 170]), "chroma");
    n
}

// ---- the list and the formats -------------------------------------------------------------------------------------------

#[test]
fn only_devices_that_capture_and_stream_are_listed() {
    let meta = Setup { device_caps: 0x0080_0000 | CAP_STREAMING, ..Setup::default() };
    let output = Setup { capabilities: CAP_STREAMING | 0x2, device_caps: 0, ..Setup::default() };
    let no_stream = Setup { device_caps: CAP_VIDEO_CAPTURE, ..Setup::default() };
    // an old driver with no per-node capabilities: the device's own say
    let old = Setup { capabilities: CAP_VIDEO_CAPTURE | CAP_STREAMING, device_caps: 0, ..Setup::default() };
    let nodes = vec![("/dev/video0", Setup::default()), ("/dev/video1", meta), ("/dev/video2", output), ("/dev/video3", no_stream), ("/dev/video4", old)];
    let stand = Stand { nodes, log: Arc::default() };
    let ids: Vec<(String, String)> = list_on(&stand).unwrap().into_iter().map(|i| (i.id, i.name)).collect();
    assert_eq!(ids, [("/dev/video0".into(), "Stand-in".into()), ("/dev/video4".into(), "Stand-in".into())]);
    // none at all is an empty list; a refusal with nothing else to show is said
    assert_eq!(list_on(&Stand { nodes: vec![], log: Arc::default() }).unwrap(), []);
    let denied = Setup { open_error: Some(EACCES), ..Setup::default() };
    let e = list_on(&Stand { nodes: vec![("/dev/video0", denied.clone())], log: Arc::default() }).unwrap_err();
    assert!(e.kind == Kind::Denied && e.text.contains("\"video\" group"), "{e}");
    let both = Stand { nodes: vec![("/dev/video0", denied), ("/dev/video1", Setup::default())], log: Arc::default() };
    assert_eq!(list_on(&both).unwrap().len(), 1);
}

#[test]
fn the_formats_are_those_the_driver_counts_out() {
    let all = formats_on(Stand::new(Setup::default()).as_ref(), "/dev/video0").unwrap();
    let seen: Vec<(&str, u32, u32, u32, u32)> = all.iter().map(|f| (f.subtype.as_str(), f.width, f.height, f.fps_num, f.fps_den)).collect();
    assert_eq!(seen, [("YUY2", 64, 48, 30, 1), ("YUY2", 64, 48, 15, 1), ("NV12", 64, 48, 30, 1), ("NV12", 64, 48, 15, 1), ("H264", 1920, 1080, 30, 1)]);
    assert_eq!(all.iter().map(|f| f.index).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    assert_eq!(all[4].path(), "decoded");
    // ranges: the usual sizes inside and the largest; the fastest and the usual rates inside
    // (widths 64 apart from 320: 800 is not one)
    let range = ([320, 1600, 64, 240, 1200, 8], [1, 50, 1, 5, 1, 1000]);
    let one = Setup { offers: vec![(fourcc(b"NV12"), vec![])], stepwise: Some(range), ..Setup::default() };
    let all = formats_on(Stand::new(one).as_ref(), "/dev/video0").unwrap();
    let mut sizes: Vec<(u32, u32)> = all.iter().map(|f| (f.width, f.height)).collect();
    sizes.dedup();
    assert_eq!(sizes, [(320, 240), (640, 480), (1280, 720), (1280, 960), (1600, 1200)]);
    let rates: Vec<f64> = all.iter().filter(|f| f.width == 320).map(|f| f.fps()).collect();
    assert_eq!(rates, [50.0, 30.0, 25.0, 24.0, 15.0, 10.0, 5.0]);
    // no list of sizes: the size it is set to; no list of intervals: the rate it is set to
    let bare = Setup { offers: vec![(fourcc(b"YUYV"), vec![])], no_sizes: true, no_intervals: true, ..Setup::default() };
    let all = formats_on(Stand::new(bare).as_ref(), "/dev/video0").unwrap();
    assert_eq!(all.iter().map(|f| (f.width, f.height, f.fps())).collect::<Vec<_>>(), [(64, 48, 25.0)]);
    assert_eq!(subtype(fourcc(b"H264")), "H264");
    assert_eq!(subtype(fourcc(b"JPEG")), "MJPG");
    assert_eq!(subtype(0x0000_0015), "0x15");
}

#[test]
fn mjpeg_frames_are_decoded_for_a_snapshot() {
    let (_, truth) = jpeg_picture();
    assert!(truth[..64 * 48].iter().any(|&v| v > 200) && truth[..64 * 48].iter().any(|&v| v < 60));
    let offers = vec![(fourcc(b"MJPG"), vec![(64, 48, vec![(1, 30)])])];
    // (sRGB as webcams say it, nothing said of the levels: JPEG's are full; and one that says limited)
    for (colour, full) in [((8, PIX_PRIV_MAGIC, 0, 0), true), ((8, 0, 0, 0), true), ((8, PIX_PRIV_MAGIC, 0, 2), false)] {
        let stand = Stand::new(Setup { offers: offers.clone(), colour, ..Setup::default() });
        let c = open(&stand, Want::default()).unwrap();
        assert_eq!((c.shared.format.subtype.as_str(), c.shared.format.path()), ("MJPG", "decoded"));
        assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 10));
        let p = c.snapshot(2.0).expect("a snapshot");
        assert_eq!((p.w, p.h, p.matrix, p.full_range), (64, 48, 6, full));
        assert!(p.nv12 == truth, "the picture is the one sent");
    }
    // cut short in the headers: dropped, not counted
    let stand = Stand::new(Setup { offers, short_frames: (0..6).collect(), ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    assert!(wait_for(3.0, || stand.log.lock().unwrap().frames >= 12));
    assert!(c.shared.counts.lock().unwrap().frames <= stand.log.lock().unwrap().frames as u64 - 6);
}

/// A JPEG camera recorded: every frame is decoded for it, and goes to FFmpeg (a stand-in here, which keeps what it is
/// sent) with the driver's time.
#[cfg(unix)]
#[test]
fn a_jpeg_cameras_recording_gets_every_frame() {
    use crate::capture::record::{Recorder, Spec};
    use std::os::unix::fs::PermissionsExt;
    let (_, truth) = jpeg_picture();
    let dir = std::env::temp_dir().join(format!("reelport-recorded-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (exe, file) = (dir.join("ffmpeg"), dir.join("a.mp4"));
    let script = "#!/bin/sh\ncase \"$*\" in *-encoders*) echo ' V....D libx264 H.264';; *) for f; do :; done; cat > \"${f#file:}\";; esac\n";
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = crate::ffmpeg::path();
    crate::ffmpeg::set_path(Some(exe));
    let stand = Stand::new(Setup { offers: vec![(fourcc(b"MJPG"), vec![(64, 48, vec![(1, 30)])])], every: Duration::from_millis(15), ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    let spec = Spec { width: 64, height: 48, fps_num: 30, fps_den: 1, video_bps: 0, audio: None, flags: 0 };
    let r = Arc::new(Recorder::start(file.to_str().unwrap(), spec).map_err(|e| e.text).unwrap());
    *c.shared.recorder.lock().unwrap() = Some(r.clone());
    assert!(wait_for(5.0, || r.counts.lock().unwrap().frames >= 20));
    *c.shared.recorder.lock().unwrap() = None;
    let k = r.stop();
    crate::ffmpeg::set_path(before);
    assert!(k.finished && k.error.is_none() && k.dropped == 0, "{k:?}");
    let stamped = stand.log.lock().unwrap().stamped.clone();
    let mut f = std::io::Cursor::new(std::fs::read(&file).unwrap());
    let m = crate::mkv::read_live(&mut f, 0).unwrap();
    let mut w = crate::mkv::Walker::new(&m, 1);
    let (mut n, mut data, mut last) = (0u64, Vec::new(), None);
    while let Some(frame) = w.read(&mut f, &m, &mut data).unwrap() {
        assert!(data[data.len() - truth.len()..] == truth, "frame {n} is the one sent");
        // the driver's times, none left out
        let at = r.t0 + frame.time as f64 / 1e9;
        let which = stamped.iter().position(|t| (t - at).abs() < 2e-6).expect("a time of the driver's");
        assert!(last.is_none_or(|l| which == l + 1), "{last:?} then {which}");
        last = Some(which);
        n += 1;
    }
    assert_eq!(n, k.frames);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn what_cannot_be_decoded_is_never_chosen_and_refused_plainly_when_alone() {
    // the largest is H.264: the largest that can be taken is opened
    let stand = Stand::new(Setup::default());
    let c = open(&stand, Want::default()).unwrap();
    assert_eq!((c.shared.format.width, c.shared.format.subtype.as_str()), (64, "NV12"));
    assert_eq!(c.shared.output, "NV12");
    drop(c);
    assert_eq!(stand.log.lock().unwrap().rate, (30, 1));
    let (kind, text) = refused(open(&stand, Want { width: 1920, ..Want::default() }));
    assert_eq!(kind, Kind::Format);
    assert!(text.contains("only as H264") && text.contains("can't decode"), "{text}");
    let (kind, text) = refused(open(&stand, of("H264")));
    assert!(kind == Kind::Format && text.contains("only as H264"), "{text}");
    let (kind, text) = refused(open(&stand, Want { width: 800, ..Want::default() }));
    assert!(kind == Kind::Format && text.contains("doesn't offer a 800-wide format"), "{text}");
    // a camera with nothing else
    let only = Setup { offers: vec![(fourcc(b"H264"), vec![(640, 480, vec![(1, 30)])])], ..Setup::default() };
    let (kind, text) = refused(open(&Stand::new(only), Want::default()));
    assert!(kind == Kind::Format && text.contains("only as H264"), "{text}");
}

// ---- frames -----------------------------------------------------------------------------------------------------------

#[test]
fn yuy2_and_nv12_frames_arrive_exactly_with_the_drivers_times() {
    for (sub, padding) in [("YUY2", 0), ("YUY2", 32), ("NV12", 0), ("NV12", 16)] {
        let stand = Stand::new(Setup { padding, ..Setup::default() });
        let c = open(&stand, of(sub)).unwrap();
        // many more frames than buffers: every buffer went back
        assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 20), "{sub}: the stream goes on");
        let p = c.snapshot(2.0).expect("a snapshot");
        assert_eq!((p.w, p.h, p.matrix, p.full_range), (64, 48, 6, false));
        let n = check_picture(&p);
        assert!(n > 0, "frame {n}");
        let k = c.shared.counts.lock().unwrap();
        let log = stand.log.lock().unwrap();
        for l in &k.log {
            assert!(log.stamped.iter().any(|s| (s - l.time).abs() < 2e-6), "the driver's time: {}", l.time);
            assert!(l.arrived >= l.time && l.arrived - l.time < 0.5 && l.shown == 0.0);
        }
        assert_eq!((k.shown, k.gaps > 3), (0, false));
        assert!(k.first_frame > k.opened_at && k.error.is_none() && !k.ended);
        assert!(log.queued.len() >= 3, "buffers queued: {:?}", log.queued);
        drop((k, log));
        drop(c);
        let log = stand.log.lock().unwrap();
        assert!(!log.streaming && log.closed, "stopped and closed");
    }
}

#[test]
fn a_time_not_on_our_clock_is_replaced_by_the_arrival() {
    let stand = Stand::new(Setup { monotonic: false, ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 5));
    let k = c.shared.counts.lock().unwrap();
    assert!(k.log.iter().all(|l| l.time == l.arrived));
}

#[test]
fn damaged_and_short_frames_are_dropped_and_their_buffers_go_back() {
    let stand = Stand::new(Setup { damaged_frames: (0..6).collect(), short_frames: (6..12).collect(), ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 3), "the stream goes on");
    let counted = c.shared.counts.lock().unwrap().frames;
    let taken = stand.log.lock().unwrap().frames as u64;
    assert!(taken >= counted + 12, "{counted} counted of {taken}");
}

#[test]
fn a_passing_read_fault_is_waited_out_and_a_lasting_one_ends_the_camera() {
    let stand = Stand::new(Setup { faults: 5, ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 10), "frames after the faults");
    assert!(c.shared.counts.lock().unwrap().error.is_none());
    drop(c);
    let stand = Stand::new(Setup { errors: vec![(DQBUF, EIO)], ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    let t = Instant::now();
    assert!(wait_for(8.0, || c.shared.counts.lock().unwrap().ended), "it gives up");
    assert!(t.elapsed() > Duration::from_secs(2), "but not at once");
    let e = c.shared.counts.lock().unwrap().error.clone().unwrap();
    assert!(e.kind == Kind::Device && e.text.contains("error 5"), "{e}");
}

#[test]
fn a_full_queue_is_emptied_in_order() {
    // a camera much faster than the reader looks: every buffer full each time
    let stand = Stand::new(Setup { every: Duration::ZERO, ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 500));
    let k = c.shared.counts.lock().unwrap();
    assert!(k.log.iter().zip(k.log.iter().skip(1)).all(|(a, b)| a.time <= b.time), "in order");
    assert!(k.error.is_none());
}

#[test]
fn an_unplugged_camera_is_gone_and_a_waiting_snapshot_ends() {
    let stand = Stand::new(Setup { unplug_after: Some(8), every: Duration::from_millis(20), ..Setup::default() });
    let c = open(&stand, Want::default()).unwrap();
    assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().ended));
    let k = c.shared.counts.lock().unwrap();
    let e = k.error.clone().expect("an error");
    assert!(e.kind == Kind::Gone && e.text.contains("unplugged"), "{e}");
    assert_eq!(k.frames, 8);
    drop(k);
    let t = Instant::now();
    assert!(c.snapshot(5.0).is_none());
    assert!(t.elapsed() < Duration::from_secs(1), "no 5 s wait on a dead camera");
}

#[test]
fn a_camera_that_will_not_open_says_why() {
    for (setup, kind, words) in [
        (Setup { errors: vec![(S_FMT, EBUSY)], ..Setup::default() }, Kind::Busy, "another app"),
        (Setup { errors: vec![(REQBUFS, EBUSY)], ..Setup::default() }, Kind::Busy, "another app"),
        (Setup { errors: vec![(STREAMON, EBUSY)], ..Setup::default() }, Kind::Busy, "another app"),
        (Setup { errors: vec![(STREAMON, ENOSPC)], ..Setup::default() }, Kind::Device, "USB bandwidth"),
        (Setup { open_error: Some(EACCES), ..Setup::default() }, Kind::Denied, "permission denied"),
        (Setup { open_error: Some(ENODEV), ..Setup::default() }, Kind::NotFound, "isn't connected"),
        (Setup { errors: vec![(QUERYCAP, ENOTTY)], ..Setup::default() }, Kind::NotFound, "isn't a camera"),
        (Setup { device_caps: CAP_STREAMING, ..Setup::default() }, Kind::NotFound, "doesn't capture"),
        (Setup { errors: vec![(S_FMT, EINVAL)], ..Setup::default() }, Kind::Format, "refused that format"),
        (Setup { other_size: true, ..Setup::default() }, Kind::Format, "set 32x48"),
        (Setup { pitch: Some(10), ..Setup::default() }, Kind::Device, "rows are 10"),
        (Setup { errors: vec![(QBUF, EIO)], ..Setup::default() }, Kind::Device, "error 5"),
        (Setup { gives: Some(0), ..Setup::default() }, Kind::Device, "gave 0 buffers"),
        (Setup { gives: Some(1000), ..Setup::default() }, Kind::Device, "gave 1000 buffers"),
    ] {
        let stand = Stand::new(setup);
        let (got, text) = refused(open(&stand, Want::default()));
        assert!(got == kind && text.contains(words), "{kind:?} {words}: {got:?} {text}");
    }
    let stand = Stand::new(Setup::default());
    assert_eq!(refused(open_on(stand.clone(), "/dev/video9", &Want::default(), 0, 0)).0, Kind::NotFound);
    let (kind, text) = refused(open_on(stand.clone(), "/dev/video0", &Want::default(), 0x1234, 0));
    assert!(kind == Kind::Device && text.contains("window"), "{text}");
    // a driver with no frame rate to set opens all the same
    let stand = Stand::new(Setup { errors: vec![(S_PARM, ENOTTY)], ..Setup::default() });
    assert!(open(&stand, Want::default()).is_ok());
}

#[test]
fn the_colour_matrix_and_range_are_the_drivers() {
    // (colour space, priv, encoding, range) -> (matrix, full)
    for (colour, want) in [
        ((1, PIX_PRIV_MAGIC, 0, 0), (6, false)),
        ((3, PIX_PRIV_MAGIC, 0, 0), (1, false)),
        ((1, PIX_PRIV_MAGIC, 2, 0), (1, false)),
        ((3, PIX_PRIV_MAGIC, 1, 0), (6, false)),
        ((8, PIX_PRIV_MAGIC, 0, 1), (6, true)),
        ((7, 0, 0, 0), (6, true)),
        ((7, PIX_PRIV_MAGIC, 0, 2), (6, false)),
        // without the magic number the later fields mean nothing
        ((3, 0, 1, 1), (1, false)),
        ((0, 0, 0, 0), (2, false)),
    ] {
        let s = start(Stand::new(Setup { colour, ..Setup::default() }).as_ref(), "/dev/video0", &Want::default()).unwrap();
        assert_eq!((s.matrix, s.full_range), want, "{colour:?}");
    }
}

#[test]
fn damaged_driver_answers_never_panic() {
    let (mut opened, mut failed, mut frames) = (0, 0, 0);
    for case in 0..6000u64 {
        let stand = Stand::new(Setup { damage: Some(case + 1), padding: (case % 3) as u32 * 8, ..Setup::default() });
        match case % 4 {
            0 => {
                let _ = list_on(stand.as_ref());
                let _ = formats_on(stand.as_ref(), "/dev/video0");
            }
            k => match start(stand.as_ref(), "/dev/video0", &of(if k == 1 { "YUY2" } else { "NV12" })) {
                Ok(mut c) => {
                    opened += 1;
                    for _ in 0..12 {
                        let r = c.next(|src, _, _| {
                            let (w, h) = (c_size(src.pitch, src.yuy2), src.luma_rows & !1);
                            let (mut l, mut ch) = (vec![0; w * h], vec![0; w * h / 2]);
                            if src.holds(w, h) {
                                super::super::to_nv12(src, w, h, &mut l, &mut ch, w);
                                frames += 1;
                            }
                        });
                        if r.is_err() {
                            break;
                        }
                    }
                }
                Err(_) => failed += 1,
            },
        }
    }
    println!("{opened} opened, {failed} refused, {frames} frames");
    assert!(opened > 500 && failed > 500 && frames > 1000);
}

/// A width the frame's pitch holds (the damaged cases know no other).
fn c_size(pitch: usize, yuy2: bool) -> usize {
    (if yuy2 { pitch / 2 } else { pitch }).min(64) & !1
}

// ---- the test pattern and the C interface ---------------------------------------------------------------------------------

#[test]
fn the_test_pattern_runs_off_windows_and_its_frames_read_back() {
    let c = Camera::open(PATTERN, &Want { width: 1280, height: 720, ..Want::default() }, 0, 0).unwrap();
    assert!(wait_for(3.0, || c.shared.counts.lock().unwrap().frames >= 20));
    let p = c.snapshot(2.0).unwrap();
    assert_eq!((p.w, p.h), (1280, 720));
    let (n, us) = crate::capture::pattern::read(|fx, fy| p.nv12[(fy * 720.0) as usize * 1280 + (fx * 1280.0) as usize]).expect("the block code reads");
    // frame n at n / 30 s of the steady clock
    assert_eq!(us, ((n as f64 / 30.0) * 1e6).round() as u64 as u32);
    let k = c.shared.counts.lock().unwrap();
    assert!(k.log.iter().all(|l| ((l.time * 30.0).round() - l.time * 30.0).abs() < 1e-6));
    assert!(k.error.is_none());
    drop(k);
    assert_eq!(refused(Camera::open(PATTERN, &Want { width: 640, ..Want::default() }, 0, 0)).0, Kind::Format);
    assert_eq!(refused(Camera::open(PATTERN, &Want::default(), 7, 0)).0, Kind::Device);
}

#[test]
fn the_c_interface_opens_the_pattern_and_reports_it_playing() {
    use crate::capture::ffi::*;
    // SAFETY: NUL-terminated names and buffers of the sizes given
    unsafe {
        let h = rp_camera_open(c"reelport:pattern".as_ptr(), std::ptr::null());
        assert!(!h.is_null());
        assert!(wait_for(3.0, || rp_camera_state(h) == 2), "state {}", rp_camera_state(h));
        let (mut w, mut hh) = (0, 0);
        let mut pixels = vec![0u8; 1920 * 1080 * 4];
        assert_eq!(rp_camera_snapshot(h, pixels.as_mut_ptr(), pixels.len(), &mut w, &mut hh), 0);
        assert_eq!((w, hh), (1920, 1080));
        assert!(pixels.chunks(4).any(|p| p[0] > 200) && pixels.chunks(4).any(|p| p[0] < 40));
        assert_eq!(rp_camera_close(h), 0);
        let none = rp_camera_open(c"/dev/video63".as_ptr(), std::ptr::null());
        assert!(none.is_null());
        assert!(rp_camera_close(h) != 0, "closed twice");
    }
    // the real kernel's list: whatever devices there are, never an error on a system with none
    let real = list();
    println!("{real:?}");
    assert!(real.is_ok() || real.unwrap_err().kind == Kind::Denied);
}
