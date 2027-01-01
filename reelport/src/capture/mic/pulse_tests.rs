//! A stand-in sound server on a socket of its own drives the whole microphone path (lists, formats, times, losing the
//! stream, refusals, damaged replies); the tests at the end use the real server where one answers.

use super::*;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::atomic::AtomicU32;

// ---- the stand-in -----------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Then {
    /// Sends sound until the client goes.
    Keep,
    /// Ends the stream after 20 packets (a source unplugged).
    Kill,
    /// Hangs up after 20 packets (the server gone).
    HangUp,
}

/// (name, description, channels, rate, what output it monitors)
type Src = (&'static str, &'static str, u8, u32, Option<&'static str>);

const SOURCES: [Src; 4] = [
    ("out.monitor", "Monitor of Speakers", 2, 48_000, Some("out")),
    ("mic1", "Webcam microphone", 1, 16_000, None),
    ("mic2", "Line in", 2, 44_100, None),
    ("tv.monitor", "Monitor of TV", 2, 48_000, Some("tv")),
];

#[derive(Clone)]
struct Setup {
    sources: Vec<Src>,
    default_source: &'static str,
    default_sink: &'static str,
    /// The source's and the monitored output's delay, microseconds.
    source_us: u64,
    sink_us: u64,
    held_octets: i64,
    then: Then,
    /// The error every question after the greeting gets.
    refuse: Option<u32>,
    /// Damages the body of the replies after the greeting with this seed.
    damage: Option<u64>,
}

impl Default for Setup {
    fn default() -> Setup {
        Setup { sources: SOURCES.to_vec(), default_source: "mic2", default_sink: "out", source_us: 30_000, sink_us: 0, held_octets: 0, then: Then::Keep, refuse: None, damage: None }
    }
}

/// What the stand-in heard and did.
#[derive(Default)]
struct Told {
    /// (source, no_move, adjust_latency, channels, rate) of each record stream asked for.
    records: Vec<(String, bool, bool, u8, u32)>,
    /// When each packet was sent.
    sent: Vec<f64>,
    deleted: u32,
}

struct Fake {
    path: PathBuf,
    told: Arc<Mutex<Told>>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn say_source(s: Say, i: u32, v: &Src) -> Say {
    let &(name, title, ch, rate, of) = v;
    let places: Vec<u8> = if ch == 1 { vec![0] } else { (1..=ch).collect() };
    let spec = [&[5, ch][..], &rate.to_be_bytes()].concat();
    let s = s.number(i).text(Some(name)).text(Some(title)).raw(b'a', &spec).raw(b'm', &[&[ch][..], &places].concat());
    let s = s.number(NONE).raw(b'v', &[&[ch][..], &[0, 1, 0, 0].repeat(ch as usize)].concat()).yes(false);
    let s = s.number(if of.is_some() { 0 } else { NONE }).text(of);
    let s = s.raw(b'U', &[0; 8]).text(Some("stand-in")).number(0).properties(&[("device.class", "sound")]);
    s.raw(b'U', &[0; 8]).raw(b'V', &[0, 1, 0, 0]).number(0).number(65537).number(NONE)
}

fn say_sink(s: Say, name: &str) -> Say {
    let s = s.number(0).text(Some(name)).text(Some("Speakers")).raw(b'a', &[5, 2, 0, 0, 0xBB, 0x80]).raw(b'm', &[2, 1, 2]);
    let s = s.number(NONE).raw(b'v', &[2, 0, 1, 0, 0, 0, 1, 0, 0]).yes(false).number(3).text(Some(&format!("{name}.monitor")));
    let s = s.raw(b'U', &[0; 8]).text(Some("stand-in")).number(0).properties(&[]);
    s.raw(b'U', &[0; 8]).raw(b'V', &[0, 1, 0, 0]).number(0).number(65537).number(NONE)
}

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// A few octets changed, cut off or added.
fn damage(body: &mut Vec<u8>, seed: &mut u64) {
    match random(seed) % 4 {
        0 => body.truncate(random(seed) as usize % (body.len() + 1)),
        1 => body.extend((0..random(seed) % 40).map(|_| random(seed) as u8)),
        _ => {
            for _ in 0..1 + random(seed) % 4 {
                if !body.is_empty() {
                    let at = random(seed) as usize % body.len();
                    body[at] = [0, 0xFF, random(seed) as u8, b'P', b't', b'x'][random(seed) as usize % 6];
                }
            }
        }
    }
}

fn frame(out: &Mutex<UnixStream>, stream: u32, body: &[u8]) -> bool {
    let head = [body.len() as u32, stream, 0, 0, 0].map(u32::to_be_bytes);
    out.lock().unwrap().write_all(&[head.as_flattened(), body].concat()).is_ok()
}

impl Fake {
    fn new(setup: Setup) -> Fake {
        static N: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!("rp-mic-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("a socket for the stand-in");
        let told = Arc::new(Mutex::new(Told::default()));
        let held = told.clone();
        std::thread::spawn(move || {
            for c in listener.incoming() {
                let Ok(c) = c else { return };
                let (setup, told) = (setup.clone(), held.clone());
                std::thread::spawn(move || serve(c, setup, told));
            }
        });
        Fake { path, told }
    }

    fn at(&self) -> Vec<PathBuf> {
        vec![self.path.clone()]
    }

    fn open(&self, id: Option<&str>, loopback: bool) -> Result<Mic, Error> {
        open_at(&self.at(), id, loopback)
    }
}

fn serve(mut read: UnixStream, mut setup: Setup, told: Arc<Mutex<Told>>) {
    let out = Arc::new(Mutex::new(read.try_clone().unwrap()));
    let mut seed = setup.damage.unwrap_or(0) * 2_654_435_761 + 1;
    let stop = Arc::new(AtomicBool::new(false));
    loop {
        let mut head = [0u8; 20];
        if read.read_exact(&mut head).is_err() {
            break;
        }
        let mut body = vec![0u8; u32::from_be_bytes(head[..4].try_into().unwrap()) as usize];
        if read.read_exact(&mut body).is_err() {
            break;
        }
        let mut h = Heard(&body);
        let (Some(cmd), Some(tag)) = (h.number(), h.number()) else { break };
        let ok = || Say::new(command::REPLY, tag);
        let err = |code| Say::new(command::ERROR, tag).number(code);
        let greeting = cmd == command::AUTH || cmd == command::SET_CLIENT_NAME;
        let mut sound = None;
        let reply = match cmd {
            _ if greeting => ok().number(15),
            _ if setup.refuse.is_some() => err(setup.refuse.unwrap()),
            command::GET_SERVER_INFO => {
                let s = ok().text(Some("stand-in")).text(Some("1")).text(Some("user")).text(Some("host")).raw(b'a', &[5, 2, 0, 0, 0xBB, 0x80]);
                s.text(Some(setup.default_sink)).text(Some(setup.default_source)).number(7).raw(b'm', &[2, 1, 2])
            }
            command::GET_SOURCE_INFO_LIST => setup.sources.iter().enumerate().fold(ok(), |s, (i, v)| say_source(s, i as u32, v)),
            command::GET_SOURCE_INFO => {
                h.number();
                let name = h.text().unwrap_or_default();
                match setup.sources.iter().find(|s| s.0 == name) {
                    Some(v) => say_source(ok(), 0, v),
                    // (as the server does: a name that no source can have is another error)
                    None if name.contains(' ') => err(3),
                    None => err(5),
                }
            }
            command::GET_SINK_INFO => {
                h.number();
                let name = h.text().unwrap_or_default();
                if setup.sources.iter().any(|s| s.4 == Some(name.as_str())) {
                    say_sink(ok(), &name)
                } else {
                    err(5)
                }
            }
            command::CREATE_RECORD_STREAM => {
                let (ch, rate) = h.sample_spec().unwrap();
                h.places();
                h.number();
                let name = h.text().unwrap();
                h.number();
                h.yes();
                let pieces = h.number().unwrap();
                let flags: Vec<bool> = (0..9).map(|_| h.yes().unwrap()).collect();
                told.lock().unwrap().records.push((name.clone(), flags[5], flags[8], ch as u8, rate));
                sound = Some((pieces as usize, ch as usize, rate));
                let s = ok().number(7).number(3).number(NONE).number(pieces).raw(b'a', &[&[5, ch as u8][..], &rate.to_be_bytes()].concat());
                s.raw(b'm', &[1, 0]).number(0).text(Some(&name)).yes(false).raw(b'U', &setup.source_us.to_be_bytes())
            }
            command::GET_RECORD_LATENCY => {
                let s = ok().raw(b'U', &setup.sink_us.to_be_bytes()).raw(b'U', &setup.source_us.to_be_bytes()).yes(true).raw(b'T', &[0; 8]).raw(b'T', &[0; 8]);
                s.raw(b'r', &setup.held_octets.to_be_bytes()).raw(b'r', &0i64.to_be_bytes())
            }
            command::DELETE_RECORD_STREAM => {
                told.lock().unwrap().deleted += 1;
                ok()
            }
            _ => err(2),
        };
        let mut reply = reply.0;
        if setup.damage.is_some() && !greeting && random(&mut seed).is_multiple_of(3) {
            // (the command and the question's number stay: the rest is what a damaged reply holds)
            let mut rest = reply.split_off(10);
            damage(&mut rest, &mut seed);
            reply.extend(rest);
        }
        if !frame(&out, NONE, &reply) {
            break;
        }
        if let Some((size, ch, rate)) = sound {
            let (out, told, stop, then) = (out.clone(), told.clone(), stop.clone(), setup.then);
            setup.then = Then::Keep;
            std::thread::spawn(move || send_sound(&out, &told, &stop, then, size, ch, rate));
        }
    }
    stop.store(true, Ordering::Release);
}

/// Packets of 1/200 s, each sent when its last frame is "captured": a 1 kHz sine at 0.5 in every channel.
fn send_sound(out: &Mutex<UnixStream>, told: &Mutex<Told>, stop: &AtomicBool, then: Then, size: usize, ch: usize, rate: u32) {
    let frames = size / (4 * ch.max(1));
    let start = Instant::now();
    for k in 0u64.. {
        let due = start + Duration::from_secs_f64((k + 1) as f64 * frames as f64 / rate as f64);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if stop.load(Ordering::Acquire) {
            return;
        }
        if k == 20 && then == Then::Kill {
            frame(out, NONE, &Say::new(command::RECORD_STREAM_KILLED, NONE).number(7).0);
            return;
        }
        if k == 20 && then == Then::HangUp {
            let _ = out.lock().unwrap().shutdown(std::net::Shutdown::Both);
            return;
        }
        let mut b = Vec::with_capacity(size);
        for i in 0..frames {
            let v = (0.5 * (std::f64::consts::TAU * 1000.0 * (k as usize * frames + i) as f64 / rate as f64).sin()) as f32;
            for _ in 0..ch {
                b.extend_from_slice(&v.to_le_bytes());
            }
        }
        told.lock().unwrap().sent.push(qpc_seconds());
        // cut where no frame ends: the reader has to put the halves together
        let cut = if k % 7 == 3 { size / 2 + 1 } else { size };
        if !frame(out, 7, &b[..cut]) || (cut < size && !frame(out, 7, &b[cut..])) {
            return;
        }
    }
}

fn wait_for(seconds: f64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    while !done() {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// The kind and words of a refusal.
fn refused(r: Result<Mic, Error>) -> (Kind, String) {
    match r {
        Ok(_) => panic!("it opened"),
        Err(e) => (e.kind, e.text),
    }
}

// ---- the list and opening ---------------------------------------------------------------------------------------------

#[test]
fn the_list_leaves_monitors_out_and_marks_the_default() {
    let fake = Fake::new(Setup::default());
    let all = list_at(&fake.at()).unwrap();
    let seen: Vec<(&str, &str, bool)> = all.iter().map(|i| (i.id.as_str(), i.name.as_str(), i.default)).collect();
    assert_eq!(seen, [("mic1", "Webcam microphone", false), ("mic2", "Line in", true)]);
    // the server's default is a monitor: the first microphone is the default
    let fake = Fake::new(Setup { default_source: "out.monitor", ..Setup::default() });
    let all = list_at(&fake.at()).unwrap();
    assert_eq!(all.iter().map(|i| i.default).collect::<Vec<_>>(), [true, false]);
}

#[test]
fn the_default_microphone_opens_in_its_own_format_and_stays_on_its_source() {
    let fake = Fake::new(Setup::default());
    let mic = fake.open(None, false).unwrap();
    assert_eq!(mic.shared.format, Format { rate: 44_100, channels: 2, mask: 3, float: true, bits: 32 });
    assert!(!mic.shared.loopback);
    drop(mic);
    assert_eq!(fake.told.lock().unwrap().records, [("mic2".to_string(), true, true, 2, 44_100)]);
    assert!(wait_for(1.0, || fake.told.lock().unwrap().deleted == 1), "the stream is deleted on close");
    let mic = fake.open(Some("mic1"), false).unwrap();
    assert_eq!((mic.shared.format.rate, mic.shared.format.channels), (16_000, 1));
    // the server's default is a monitor: not recorded as a microphone
    let fake = Fake::new(Setup { default_source: "out.monitor", ..Setup::default() });
    let _mic = fake.open(None, false).unwrap();
    assert_eq!(fake.told.lock().unwrap().records[0].0, "mic1");
}

#[test]
fn loopback_records_an_outputs_monitor() {
    let fake = Fake::new(Setup::default());
    let mic = fake.open(None, true).unwrap();
    assert!(mic.shared.loopback);
    let _tv = fake.open(Some("tv"), true).unwrap();
    let asked: Vec<String> = fake.told.lock().unwrap().records.iter().map(|r| r.0.clone()).collect();
    assert_eq!(asked, ["out.monitor", "tv.monitor"]);
    assert_eq!(refused(fake.open(Some("no such output"), true)).0, Kind::NotFound);
}

#[test]
fn what_cannot_be_opened_says_why_in_words() {
    let fake = Fake::new(Setup::default());
    for id in ["gone_mic", "gone mic"] {
        let (kind, text) = refused(fake.open(Some(id), false));
        assert_eq!(kind, Kind::NotFound, "{id}");
        assert!(text.contains("isn't connected"), "{text}");
    }
    let fake = Fake::new(Setup { refuse: Some(1), ..Setup::default() });
    let (kind, text) = refused(fake.open(None, false));
    assert_eq!(kind, Kind::Denied);
    assert!(text.contains("refused access to the microphone"), "{text}");
    assert_eq!(list_at(&fake.at()).unwrap_err().kind, Kind::Denied);
    let fake = Fake::new(Setup { refuse: Some(26), ..Setup::default() });
    assert_eq!(refused(fake.open(None, false)).0, Kind::Busy);
    // only monitors: there is no microphone
    let fake = Fake::new(Setup { sources: vec![SOURCES[0]], default_source: "out.monitor", ..Setup::default() });
    let (kind, text) = refused(fake.open(None, false));
    assert_eq!(kind, Kind::NotFound);
    assert!(text.starts_with("There is no microphone"), "{text}");
    // and it lists none, without an error
    assert_eq!(list_at(&fake.at()).unwrap(), []);
    // a format no microphone has
    let fake = Fake::new(Setup { sources: vec![("odd", "Odd", 2, 4_000, None)], default_source: "odd", ..Setup::default() });
    assert_eq!(refused(fake.open(None, false)).0, Kind::Format);
    // no server at all
    let nowhere = vec![std::env::temp_dir().join("rp-mic-nobody-listens")];
    let e = list_at(&nowhere).unwrap_err();
    assert!(e.kind == Kind::Device && e.text.contains("no sound server"), "{e}");
    assert_eq!(refused(open_at(&nowhere, None, false)).0, Kind::Device);
}

#[test]
fn a_socket_this_user_may_not_open_is_a_refusal() {
    use std::os::unix::fs::PermissionsExt;
    let fake = Fake::new(Setup::default());
    std::fs::set_permissions(&fake.path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if UnixStream::connect(&fake.path).is_ok() {
        println!("this user may open anything (root): not tested");
        return;
    }
    let e = list_at(&fake.at()).unwrap_err();
    assert!(e.kind == Kind::Denied && e.text.contains("permission denied"), "{e}");
}

// ---- what comes -------------------------------------------------------------------------------------------------------

#[test]
fn the_sound_arrives_whole_with_its_level() {
    let fake = Fake::new(Setup::default());
    let mic = fake.open(None, false).unwrap();
    assert!(wait_for(3.0, || mic.shared.queue.lock().unwrap().queued > 22_050));
    let (peak, rms) = mic.level();
    assert!((peak - 0.5).abs() < 0.01 && (rms - 0.5 / 2f64.sqrt()).abs() < 0.01, "{peak} {rms}");
    // every frame once and in order, across the packets that were cut in the middle of a frame
    let (data, _) = mic.read(22_050);
    for (i, f) in data.chunks(2).enumerate() {
        let want = (0.5 * (std::f64::consts::TAU * 1000.0 * i as f64 / 44_100.0).sin()) as f32;
        assert!((f[0] - want).abs() < 1e-6 && f[1] == f[0], "frame {i}: {f:?} for {want}");
    }
    let q = mic.shared.queue.lock().unwrap();
    assert!(q.error.is_none() && !q.ended && q.glitches == 0);
}

/// The middle of how far each packet's time is from what the stand-in knows it to be, milliseconds.
fn time_error(setup: Setup, want_latency: f64) -> f64 {
    let fake = Fake::new(setup);
    let mic = fake.open(Some("mic2"), false).unwrap();
    assert!(wait_for(3.0, || mic.shared.queue.lock().unwrap().packets.len() >= 160));
    let q = mic.shared.queue.lock().unwrap();
    let sent = fake.told.lock().unwrap().sent.clone();
    let mut at = 0.0;
    let mut off = Vec::new();
    for (t, p) in &q.packets {
        // a packet's first frame was captured one packet's length and the latency before the piece it came in was sent
        let k = (at / (p.len() as f64 / 2.0)).round() as usize;
        at += p.len() as f64 / 2.0;
        if (40..sent.len()).contains(&k) {
            off.push((t - (sent[k] - 220.0 / 44_100.0 - want_latency)) * 1e3);
        }
    }
    off.sort_by(f64::total_cmp);
    off[off.len() / 2]
}

#[test]
fn packet_times_have_the_stream_latency_taken_off() {
    let e = time_error(Setup::default(), 0.030);
    println!("source 30 ms: {e:.2} ms off");
    assert!(e.abs() < 4.0, "{e}");
    // what the server still holds counts: 4410 frames of 8 octets are 0.1 s
    let e = time_error(Setup { held_octets: 4410 * 8, ..Setup::default() }, 0.130);
    println!("and 100 ms held: {e:.2} ms off");
    assert!(e.abs() < 4.0, "{e}");
    // a monitor hears sound before the output plays it: the output's delay is added, not taken off
    let e = time_error(Setup { source_us: 10_000, sink_us: 80_000, ..Setup::default() }, -0.070);
    println!("a monitor 80 ms ahead: {e:.2} ms off");
    assert!(e.abs() < 4.0, "{e}");
    // the control: the same times are 30 ms off from what no latency taken off would give
    let e = time_error(Setup::default(), 0.0);
    assert!((e + 30.0).abs() < 4.0, "{e}");
}

#[test]
fn a_lost_stream_is_an_unplugged_microphone() {
    for then in [Then::Kill, Then::HangUp] {
        let fake = Fake::new(Setup { then, ..Setup::default() });
        let mic = fake.open(None, false).unwrap();
        assert!(wait_for(3.0, || mic.shared.queue.lock().unwrap().ended), "the loss is seen");
        let q = mic.shared.queue.lock().unwrap();
        let e = q.error.clone().unwrap();
        assert_eq!(e.kind, Kind::Gone);
        assert!(e.text.contains("unplugged"), "{e}");
        assert!(q.frames > 0, "what came before stays");
    }
    // the control: a stream that goes on ends with no error
    let fake = Fake::new(Setup::default());
    let mic = fake.open(None, false).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(mic.shared.queue.lock().unwrap().error.is_none());
}

#[test]
fn damaged_replies_never_panic() {
    // whole replies, damaged: straight into the readers
    let source = say_source(Say(Vec::new()), 0, &SOURCES[2]).0;
    let sink = say_sink(Say(Vec::new()), "out").0;
    let info = Say(Vec::new()).text(Some("a")).text(Some("b")).text(Some("c")).text(Some("d")).raw(b'a', &[5, 2, 0, 0, 0xBB, 0x80]).text(Some("out")).text(Some("mic2")).0;
    let made = Say(Vec::new()).number(7).number(3).number(NONE).number(64).raw(b'a', &[5, 2, 0, 0, 0xBB, 0x80]).raw(b'm', &[2, 1, 2]).number(0).text(Some("mic")).yes(false).raw(b'U', &[0; 8]).0;
    let late = Say(Vec::new()).raw(b'U', &[0; 8]).raw(b'U', &[0xFF; 8]).yes(true).raw(b'T', &[0; 8]).raw(b'T', &[0; 8]).raw(b'r', &i64::MAX.to_be_bytes()).raw(b'r', &i64::MIN.to_be_bytes()).0;
    assert!(super::source(&mut Heard(&source)).is_some() && monitor_of(&sink).is_some() && defaults(&info).is_some() && created(&made).is_some());
    assert_eq!(latency(&late, 100.0), Some(2.0 - 0.0));
    let mut seed = 0x1234_5678_9abc_def1;
    let mut taken = 0;
    for i in 0..20_000 {
        let mut b = [&source, &sink, &info, &made, &late][i % 5].clone();
        damage(&mut b, &mut seed);
        taken += sources(&b).is_some() as u32;
        let _ = (monitor_of(&b), defaults(&b), created(&b));
        if let Some(l) = latency(&b, 384_000.0) {
            assert!(l.is_finite() && l.abs() <= 2.0);
        }
        if let Some(s) = super::source(&mut Heard(&b)) {
            assert!(s.format.channels as usize <= 255);
        }
    }
    println!("{taken} damaged lists still read");
    // and through a server: every case opens or says why
    let (mut opened, mut refused) = (0, 0);
    for case in 0..1500 {
        let fake = Fake::new(Setup { damage: Some(case + 1), ..Setup::default() });
        match case % 3 {
            0 => match list_at(&fake.at()) {
                Ok(_) => opened += 1,
                Err(_) => refused += 1,
            },
            k => match fake.open(None, k == 2) {
                Ok(_) => opened += 1,
                Err(_) => refused += 1,
            },
        }
    }
    println!("through the stand-in: {opened} opened, {refused} refused");
    assert!(opened > 100 && refused > 100);
}

#[test]
fn a_nest_of_property_lists_does_not_run_the_stack_out() {
    let mut b = b"P".to_vec();
    for _ in 0..200_000 {
        b.extend_from_slice(b"tk\0L\0\0\0\0P");
    }
    assert_eq!(Heard(&b).skip(), None);
}

// ---- the times ----------------------------------------------------------------------------------------------------------

#[test]
fn times_are_even_through_uneven_arrivals_and_start_afresh_after_a_gap() {
    let mut s = Stamps::new(1000);
    let mut seed = 99;
    let (mut worst, mut last) = (0.0f64, f64::MIN);
    for k in 0..600u64 {
        // packets of 10 ms captured from 100.0, latency 20 ms, each arriving up to 8 ms late or early
        let late = (random(&mut seed) % 16_001) as f64 / 1e6 - 0.008;
        let (t, gap) = s.stamp(100.0 + (k + 1) as f64 * 0.01 + 0.02 + late, 10, 0.02);
        assert!(!gap && t >= last);
        if k > 100 {
            worst = worst.max((t - (100.0 + k as f64 * 0.01)).abs());
        }
        last = t;
    }
    assert!(worst < 0.002, "{worst}");
    // a burst: half a second held up and then all at once is not a gap
    for k in 600..640u64 {
        assert!(!s.stamp(100.0 + 6.4 + 0.02, 10, 0.02).1, "packet {k}");
    }
    // 2 s of sound lost: a gap after half a second of packets that all say so, and the times jump there
    let mut gaps = 0;
    let mut t = 0.0;
    for k in 640..800u64 {
        let (at, gap) = s.stamp(102.0 + (k + 1) as f64 * 0.01 + 0.02, 10, 0.02);
        gaps += gap as u32;
        t = at;
        if k == 660 {
            assert!(at < 107.0, "not yet: {at}");
        }
    }
    assert_eq!(gaps, 1);
    assert!((t - (102.0 + 799.0 * 0.01)).abs() < 1e-6, "{t}");
    // the latency said grows by 70 ms: the middle moves back, the times never do
    for k in 800..1000u64 {
        let (at, _) = s.stamp(102.0 + (k + 1) as f64 * 0.01 + 0.02, 10, 0.09);
        assert!(at >= t, "packet {k} went back from {t} to {at}");
        t = at;
    }
}

// ---- the real server ------------------------------------------------------------------------------------------------------

/// Runs only where a sound server answers.
fn server() -> bool {
    let there = addresses().iter().any(|a| UnixStream::connect(a).is_ok());
    if !there {
        eprintln!("no sound server: not tested");
    }
    there
}

#[test]
fn the_real_servers_microphones_are_listed_and_the_default_opens() {
    if !server() {
        return;
    }
    let all = crate::capture::mic::list().unwrap();
    println!("{all:?}");
    assert!(all.iter().all(|i| !i.id.ends_with(".monitor")));
    assert_eq!(all.iter().filter(|i| i.default).count(), all.len().min(1));
    if all.is_empty() {
        println!("no microphone here: not tested");
        return;
    }
    let mic = Mic::open(None, 0).unwrap();
    assert!(wait_for(5.0, || mic.shared.queue.lock().unwrap().frames > mic.shared.format.rate as u64 / 4));
    let q = mic.shared.queue.lock().unwrap();
    println!("{:?}, {} frames, delay {:.1} ms", mic.shared.format, q.frames, q.delay_sum / q.delay_n.max(1) as f64 * 1e3);
    assert!(q.error.is_none());
    drop(q);
    assert_eq!(refused(Mic::open(Some("no such source"), 0)).0, Kind::NotFound);
}

/// A silent output with an exact clock, there while this is.
struct Null(Arc<Server>, u32);

impl Null {
    fn new() -> Null {
        let s = Server::connect(|_, _| {}, ANSWER).unwrap();
        let a = s.ask(|t| Say::new(51, t).text(Some("module-null-sink")).text(Some("sink_name=reelport_mic rate=48000 channels=2"))).unwrap();
        let n = Heard(&a).number().unwrap();
        Null(s, n)
    }
}

impl Drop for Null {
    fn drop(&mut self) {
        let _ = self.0.ask(|t| Say::new(52, t).number(self.1));
        self.0.close();
    }
}

/// Plays half a second of nothing and then 1.5 s of a 1 kHz tone at 0.25 on output `id` and records it by loopback:
/// (frequency heard, its RMS, how far its beginning is from where the player's clock has it, in seconds).
fn heard(id: Option<&str>) -> (f64, f64, f64) {
    use crate::clock::Sound;
    let out = Sound::open_on(id).unwrap();
    let mic = Mic::open(id, super::super::LOOPBACK).unwrap();
    let (rate, ch) = (out.rate as f64, out.format.channels as usize);
    let write = |until: f64| {
        let (epoch, free, at) = out.room();
        let n = free.min(((until - at) * rate).max(0.0) as u32) as usize;
        let first = (at * rate).round() as usize;
        let data: Vec<f32> = (first..first + n)
            .flat_map(|i| {
                let t = i as f64 / rate - 0.5;
                vec![if t >= 0.0 { (0.25 * (std::f64::consts::TAU * 1000.0 * t + 0.3).sin()) as f32 } else { 0.0 }; ch]
            })
            .collect();
        out.write(epoch, &data);
    };
    out.play_from(0.0);
    let start = qpc_seconds();
    let mut zeros = Vec::new();
    while qpc_seconds() < start + 2.6 {
        write(2.0);
        std::thread::sleep(Duration::from_millis(5));
        let (now, t) = (qpc_seconds(), out.now());
        if t > 0.3 && t < 1.9 {
            zeros.push(now - t);
        }
    }
    zeros.sort_by(f64::total_cmp);
    let zero = zeros[zeros.len() / 2];
    let q = mic.shared.queue.lock().unwrap();
    let (f, mch) = (mic.shared.format, mic.shared.format.channels as usize);
    // every frame heard with its own time
    let all: Vec<(f64, f32)> = q.packets.iter().flat_map(|(t, p)| p.chunks(mch).enumerate().map(move |(i, v)| (t + i as f64 / f.rate as f64, v[0]))).collect();
    let begin = all.iter().position(|v| v.1.abs() > 0.02).expect("the tone is heard");
    let tone = &all[begin + f.rate as usize / 10..begin + f.rate as usize * 11 / 10];
    let ups = tone.windows(2).filter(|w| w[0].1 < 0.0 && w[1].1 >= 0.0).count();
    let rms = (tone.iter().map(|v| (v.1 as f64).powi(2)).sum::<f64>() / tone.len() as f64).sqrt();
    println!("{f:?}: {} frames, {} gaps, the clock's zero {:.0} ms after the start", q.frames, q.glitches, (zero - start) * 1e3);
    assert!(q.error.is_none());
    (ups as f64 / (tone.len() as f64 / f.rate as f64), rms, all[begin].0 - (zero + 0.5))
}

#[test]
fn a_tone_played_is_recorded_at_its_frequency_level_and_time() {
    if !server() {
        return;
    }
    let _there = Null::new();
    // (an output just made is 2 s of silence ahead: another sound first, as the clock's test does)
    let first = crate::clock::Sound::open_on(Some("reelport_mic")).unwrap();
    let on = AtomicBool::new(true);
    std::thread::scope(|t| {
        t.spawn(|| {
            first.play_from(0.0);
            while on.load(Ordering::Relaxed) {
                let (epoch, free, _) = first.room();
                first.write(epoch, &vec![0.0; free as usize * 2]);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        std::thread::sleep(Duration::from_millis(2300));
        let r = std::panic::catch_unwind(|| heard(Some("reelport_mic")));
        on.store(false, Ordering::Relaxed);
        let (hz, rms, off) = r.unwrap_or_else(|e| std::panic::resume_unwind(e));
        println!("null output: {hz:.1} Hz, RMS {rms:.4}, begins {:.1} ms from the clock", off * 1e3);
        assert!((hz - 1000.0).abs() < 2.0, "{hz}");
        assert!((rms - 0.25 / 2f64.sqrt()).abs() < 0.003, "{rms}");
        assert!(off.abs() < 0.012, "{off}");
    });
}

#[test]
fn the_default_outputs_loopback_hears_what_is_played() {
    if !server() {
        return;
    }
    let (hz, rms, off) = heard(None);
    println!("default output: {hz:.1} Hz, RMS {rms:.4}, begins {:.1} ms from the clock", off * 1e3);
    assert!((hz - 1000.0).abs() < 5.0 && rms > 0.02, "{hz} {rms}");
    // (this output may be another computer's, by way of a network)
    assert!(off.abs() < 0.3, "{off}");
}
