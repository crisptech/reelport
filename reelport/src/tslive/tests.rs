//! Live MPEG-TS: a stream joined anywhere finds its packets; its segments start on a keyframe and hold every picture
//! and sound frame after it, whole and in order (the same octets as the stream's own); a stream with its sync octets
//! broken is refused by name; a time stamp jump begins a new run; udp:// addresses (multicast and every interface
//! refused by name); a stream sent over UDP on 127.0.0.1 is read; a mutation loop over damaged streams.

use super::*;
use std::io::Cursor;

/// fixtures/t64-live.ts: 64x48 H.264 (a keyframe every 15 pictures, B-frames) and AAC, 6 s (FFmpeg's testsrc2 and a
/// 440 Hz sine; `ffmpeg -f lavfi -i testsrc2=s=64x48:r=30:d=6 -f lavfi -i sine=f=440:r=48000:d=6 -c:v libx264 -g 15
/// -keyint_min 15 -sc_threshold 0 -bf 2 -c:a aac -b:a 32k -ac 1 -f mpegts`).
pub(crate) fn fixture() -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/t64-live.ts")).expect("fixtures/t64-live.ts")
}

/// The pictures (decoding time, octets, keyframe) and sound frames (time, octets) of a transport stream read whole.
type Whole = (Vec<(Option<i64>, Vec<u8>, bool)>, Vec<(Option<i64>, Vec<u8>)>);

fn read_all(data: &[u8], goes_on: bool) -> Whole {
    let mut cur = Cursor::new(data.to_vec());
    let m = crate::mpeg::read(&mut cur).expect("a transport stream");
    let vi = m.streams.iter().position(|s| s.es.kind() == crate::mpeg::Kind::Video).expect("video");
    let mut v = crate::mpeg::VideoTrack::open(&m, vi);
    if goes_on {
        v.go_on();
    }
    let mut pics = Vec::new();
    while let Some(a) = v.next(&mut cur).expect("pictures") {
        pics.push((a.au.dts.or(a.au.pts), a.au.data, a.au.key));
    }
    let mut frames = Vec::new();
    if let Some(si) = m.streams.iter().position(|s| s.es.kind() == crate::mpeg::Kind::Audio) {
        let mut st = crate::mpeg::SoundTrack::open(&m, si);
        let mut cur = Cursor::new(data.to_vec());
        while let Some((_, f)) = st.next(&mut cur).expect("sound") {
            frames.push((f.pts, f.data));
        }
    }
    (pics, frames)
}

fn cut_all(data: &[u8], piece: usize) -> (Vec<Seg>, Cutter) {
    let mut c = Cutter::new();
    for chunk in data.chunks(piece) {
        c.feed(chunk).expect("fed");
    }
    let segs = c.take();
    (segs, c)
}

#[test]
fn a_stream_joined_anywhere_finds_its_packets() {
    let d = fixture();
    for o in [0usize, 1, 57, 187, 188, 189, 1000, 12345] {
        let (p, size, lead) = find_sync(&d[o..]).expect("sync");
        assert_eq!((size, lead), (188, 0));
        assert_eq!(p, (188 - o % 188) % 188, "joined at {o}");
    }
    // the control: octets with no sync
    assert!(find_sync(&[0x47u8; 100]).is_none());
    assert!(find_sync(&vec![0u8; 4096]).is_none());
}

/// Joined at 20 places (mid-packet), the segments start with the PAT and a keyframe, and their pictures are the
/// stream's own from the first keyframe after the join, every one, in order; their sound frames a run of the stream's
/// own with none lost between segments. Control: a list with one picture taken out is found.
#[test]
fn joined_mid_packet_the_segments_hold_every_picture_and_sound_frame_from_the_first_keyframe() {
    let d = fixture();
    let (pics, frames) = read_all(&d, false);
    assert_eq!(pics.len(), 180);
    let mut checked = 0;
    for k in 0..20usize {
        let o = (k * 2459 + 61) % (d.len() / 2);
        let (segs, cut) = cut_all(&d[o..], 1316);
        assert!(segs.len() >= 4, "joined at {o}: {} segments", segs.len());
        assert_eq!(cut.skipped, ((188 - o % 188) % 188) as u64);
        let mut got_pics = Vec::new();
        let mut got_frames = Vec::new();
        for (i, s) in segs.iter().enumerate() {
            assert_eq!(s.data[0], 0x47);
            assert_eq!((s.data[1] & 0x1F, s.data[2]), (0, 0), "a segment starts with the PAT");
            let (p, f) = read_all(&s.data, i > 0);
            if i == 0 {
                assert!(s.key && p[0].2, "the first segment starts on a keyframe");
            }
            got_pics.extend(p);
            got_frames.extend(f);
        }
        // the pictures: the stream's own from the first keyframe after the join, every one up to the last cut
        let first = pics.iter().position(|p| p.0.is_some() && p.0 == got_pics[0].0).expect("the first picture is the stream's");
        assert!(pics[first].2);
        assert!(got_pics.len() + 40 >= pics.len() - first, "joined at {o}: {} of {} pictures", got_pics.len(), pics.len() - first);
        let same = got_pics.len() <= pics.len() - first && got_pics.iter().zip(&pics[first..]).all(|(a, b)| a == b);
        assert!(same, "joined at {o}: the pictures differ from the stream's");
        // the sound: a run of the stream's own frames (none lost at a cut)
        let s0 = frames.iter().position(|f| f.0.is_some() && f.0 == got_frames[0].0).expect("the first sound frame is the stream's");
        let run = got_frames.len() <= frames.len() - s0 && got_frames.iter().zip(&frames[s0..]).all(|(a, b)| a == b);
        assert!(run, "joined at {o}: a sound frame lost or changed");
        // the control: one picture taken out is found
        let mut fewer = got_pics.clone();
        fewer.remove(fewer.len() / 2);
        assert!(!fewer.iter().zip(&pics[first..]).all(|(a, b)| a == b));
        checked += 1;
    }
    assert_eq!(checked, 20);
}

#[test]
fn a_stream_with_its_sync_octets_broken_is_refused_by_name() {
    let mut d = fixture();
    for i in (0..d.len()).step_by(188) {
        d[i] = 0;
    }
    let mut c = Cutter::new();
    let mut err = None;
    for _ in 0..12 {
        if let Err(e) = c.feed(&d) {
            err = Some(e);
            break;
        }
    }
    let e = err.expect("refused");
    assert!(e.contains(NOT_TS), "{e}");
    // the control: the stream as it is gives segments
    let (segs, _) = cut_all(&fixture(), 4096);
    assert!(!segs.is_empty());
}

#[test]
fn a_time_stamp_jump_begins_a_new_run_from_a_keyframe() {
    let d = fixture();
    let mut twice = d.clone();
    twice.extend_from_slice(&d);
    let (segs, cut) = cut_all(&twice, 9000);
    assert_eq!(cut.runs, 2);
    let first_of_two = segs.iter().position(|s| s.disc == 1).expect("a second run");
    assert!(segs[first_of_two].key);
    assert!(segs[..first_of_two].iter().all(|s| s.disc == 0));
    // the control: once, one run
    assert_eq!(cut_all(&d, 9000).1.runs, 1);
}

/// Every segment says which stream time sits at its start (the reader that opens a run first may be the sound's, whose
/// packets go to the segment they end in): on the time line the segments make, every picture of both runs is shown one
/// step after the one before it, across the jump too. Control: a time line 7 ms off at the jump is found.
#[test]
fn every_segment_carries_its_run_s_origin() {
    let d = fixture();
    let mut twice = d.clone();
    twice.extend_from_slice(&d);
    let segs = cut_all(&twice, 9000).0;
    let shown = |off: f64| {
        let (mut start, mut at) = (0.0, Vec::new());
        for s in &segs {
            let mut cur = Cursor::new(s.data.to_vec());
            let m = crate::mpeg::read(&mut cur).expect("a segment");
            let vi = m.streams.iter().position(|x| x.es.kind() == crate::mpeg::Kind::Video).expect("video");
            let mut v = crate::mpeg::VideoTrack::open(&m, vi);
            v.go_on();
            while let Some(a) = v.next(&mut cur).expect("pictures") {
                at.push(start + a.au.pts.expect("a time") as f64 / TICKS - s.base + if s.disc == 1 { off } else { 0.0 });
            }
            start += s.duration;
        }
        at.sort_by(f64::total_cmp);
        // (the last cut may fall between a picture and the ones shown before it)
        at.truncate(at.len() - 3);
        at
    };
    let odd = |at: &[f64]| at.windows(2).filter(|w| (w[1] - w[0] - 1.0 / 30.0).abs() > 1e-3).count();
    let at = shown(0.0);
    // (up to the last cut)
    let one = read_all(&d, false).0.len();
    assert!(at.len() > 2 * one - 10 && at.len() <= 2 * one, "{}", at.len());
    assert!(at[0].abs() < 1e-6, "{}", at[0]);
    assert_eq!(odd(&at), 0);
    assert_eq!(odd(&shown(0.007)), 1);
}

/// The first segment goes out five pictures after the first keyframe (enough to tell how long one lasts in a stream
/// with B-frames; three without them), without waiting for the sound packet being sent to end; the later ones are longer and go out as soon as they are cut too (their sound whole:
/// joined_mid_packet...).
#[test]
fn the_first_segment_is_short_and_waits_for_no_sound() {
    let d = fixture();
    let (pics, _) = read_all(&d, false);
    for o in [0usize, 5_000, 40_061] {
        let mut c = Cutter::new();
        let mut at = o;
        while c.out.is_empty() {
            c.feed(&d[at..at + 188]).unwrap();
            at += 188;
        }
        let first = &c.out[0];
        let (p, _) = read_all(&first.data, false);
        assert!(first.key && p.len() == 5 && (0.16..0.17).contains(&first.duration), "joined at {o}: {} s", first.duration);
        // out with the first packets of the picture after it
        let sent = read_all(&d[o - o % 188..at], false).0;
        let i = pics.iter().position(|x| x.0 == p[0].0).unwrap();
        let sent = sent.last().and_then(|x| pics.iter().position(|y| y.0 == x.0)).unwrap();
        assert!(sent <= i + p.len(), "joined at {o}: out after picture {sent}, the segment ends before {}", i + p.len());
        let mut last = 0.0;
        while at + 188 <= d.len() {
            let n = c.out.len();
            c.feed(&d[at..at + 188]).unwrap();
            at += 188;
            if c.out.len() > n {
                last += 1.0;
                assert!(c.cur.as_ref().is_some_and(|x| x.data.len() < 8 * 188), "a segment out late");
            }
        }
        assert!(last > 10.0);
        let segs = c.take();
        for s in segs[1..].windows(2) {
            // (one before a keyframe ends there)
            assert!((if s[1].key { 0.03 } else { 0.199 }..0.201).contains(&s[0].duration), "{} s", s[0].duration);
        }
    }
}

/// Without B-frames three pictures are enough, and one is when they are slow; each segment's own reading of how long a
/// picture lasts is right (one picture alone tells nothing: the player then took every picture for late).
#[test]
fn the_first_segment_tells_how_long_a_picture_lasts() {
    let frame = |s: &Seg| crate::mpeg::read(&mut Cursor::new(s.data.to_vec())).unwrap().streams[0].period;
    // a camera's stream (rtsp.rs's own), 25 a second: no B-frames, two between references, and a pyramid of four
    let order: [&[i64]; 3] = [&[0, 1, 2, 3, 4, 5, 6, 7], &[0, 3, 1, 2, 6, 4, 5, 9], &[0, 4, 2, 1, 3, 8, 6, 5]];
    for (pts, want) in order.iter().zip([3, 5, 5]) {
        let mut mux = crate::rtsp::mux::Mux::new(Some(crate::rtsp::mux::Video::H264), None);
        let mut d = Vec::new();
        for g in 0..4 {
            for (i, p) in pts.iter().enumerate() {
                let key = g == 0 && i == 0;
                let nal = if key { &[0u8, 0, 0, 1, 0x65, 0x88, 0x80, 1][..] } else { &[0u8, 0, 0, 1, 0x41, 0x9A, 0x80, 1][..] };
                mux.picture_marked(&mut d, nal, 90_000 + (g * 9 + p) * 3600, key, false);
            }
        }
        let (segs, _) = cut_all(&d, 188);
        let n = segs[0].data.chunks(188).filter(|p| p[1] & 0x40 != 0 && p[1] & 0x1F != 0).count() - 1; // less the PMT
        assert_eq!((n, frame(&segs[0])), (want, 3600), "{pts:?}");
    }
    // five pictures a second: two of them, not three
    let mut mux = crate::rtsp::mux::Mux::new(Some(crate::rtsp::mux::Video::H264), None);
    let mut d = Vec::new();
    for i in 0..10 {
        let nal = if i == 0 { &[0u8, 0, 0, 1, 0x65, 0x88, 0x80, 1][..] } else { &[0u8, 0, 0, 1, 0x41, 0x9A, 0x80, 1][..] };
        mux.picture_marked(&mut d, nal, 90_000 + i * 18_000, i == 0, false);
    }
    let segs = cut_all(&d, 188).0;
    assert!((0.39..0.41).contains(&segs[0].duration) && frame(&segs[0]) == 18_000, "{} s", segs[0].duration);
}

/// Sends `d` over and over to a port of 127.0.0.1 until told to stop.
pub(crate) fn send_udp(d: Vec<u8>) -> (String, u16, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let t = std::thread::spawn(move || {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        while !s2.load(Ordering::Acquire) {
            for c in d.chunks(1316) {
                let _ = sock.send_to(c, ("127.0.0.1", port));
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    (format!("udp://@127.0.0.1:{port}"), port, stop, t)
}

/// Whether a stream has pictures is told from its program's table, and the reading begun for that is the one that goes
/// on: a second one could not listen on the same port. One nobody goes on with ends by itself.
#[test]
fn whether_a_stream_has_pictures_is_told_early_and_its_reading_goes_on() {
    let d = fixture();
    // the same stream with its video named as private data: sound only
    let mut mute = d.clone();
    let pmt = mute.chunks(188).position(|p| p[1] & 0x40 != 0 && p[5] == 0x02).expect("a program table");
    let pid = [mute[pmt * 188 + 1] & 0x1F, mute[pmt * 188 + 2]];
    for p in mute.chunks_mut(188).filter(|p| [p[1] & 0x1F, p[2]] == pid && p[1] & 0x40 != 0) {
        let i = p.iter().position(|&b| b == 0x1B).expect("the H.264 stream");
        p[i] = 0x06;
    }
    let _one = BEGUN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    for (data, want) in [(d, true), (mute, false)] {
        let (url, port, stop, t) = send_udp(data);
        assert_eq!(Feed::pictures(&url), Some(want));
        assert!(std::net::UdpSocket::bind(("127.0.0.1", port)).is_err(), "the reading goes on");
        let feed = Feed::open(&url).expect("taken over");
        assert!(!feed.media().unwrap().segments.is_empty());
        if want {
            drop(feed);
            for _ in 0..100 {
                if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(Feed::pictures(&url), Some(true));
            std::thread::sleep(UNTAKEN + Duration::from_millis(600));
            assert!(std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok(), "nobody went on with it: it ends");
        }
        stop.store(true, Ordering::Release);
        t.join().unwrap();
    }
}

static BEGUN_TESTS: Mutex<()> = Mutex::new(());

#[test]
fn udp_addresses_name_the_local_address_and_multicast_is_refused_by_name() {
    let want: std::net::SocketAddrV4 = "127.0.0.1:5000".parse().unwrap();
    assert_eq!(udp_target("udp://@127.0.0.1:5000").unwrap(), want);
    assert_eq!(udp_target("udp://127.0.0.1:5000").unwrap(), want);
    let e = udp_target("udp://@239.255.1.1:1234").unwrap_err();
    assert!(e.contains(MULTICAST), "{e}");
    let e = udp_target("udp://@:1234").unwrap_err();
    assert!(e.contains("every network interface"), "{e}");
    assert!(udp_target("udp://@127.0.0.1").is_err());
    assert!(udp_target("udp://@127.0.0.1:0").is_err());
    assert!(is_udp("UDP://@127.0.0.1:1") && !is_udp("http://x/udp://"));
}

/// The fixture sent over UDP from a socket bound to 127.0.0.1, 7 packets a datagram: read and cut as from the web.
#[test]
fn a_stream_sent_over_udp_on_the_loopback_address_is_read() {
    let d = fixture();
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let sender = std::thread::spawn(move || {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut at = 5_000;
        let mut sent = 0u64;
        while !s2.load(Ordering::Acquire) {
            let end = (at + 1316).min(d.len());
            let _ = sock.send_to(&d[at..end], ("127.0.0.1", port));
            at = if end == d.len() { 0 } else { end };
            sent += 1;
            if sent.is_multiple_of(8) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        sent
    });
    let url = format!("udp://@127.0.0.1:{port}");
    let feed = Feed::open(&url);
    stop.store(true, Ordering::Release);
    assert!(sender.join().unwrap() > 0);
    let feed = feed.expect("the feed opens");
    let m = feed.media().unwrap();
    assert!(!m.segments.is_empty() && m.keys.as_ref().is_some_and(|k| k.contains(&m.segments[0].msn)));
    let seg = feed.segment(m.segments[0].msn).unwrap();
    assert_eq!(seg[0], 0x47);
    assert!(Arc::ptr_eq(&seg, &feed.segment(m.segments[0].msn).unwrap()), "the one kept, not a copy of it");
    assert!(feed.is_udp());
}

/// Damaged streams (octets changed, cut, repeated, swapped) are cut without a panic or a hang.
#[test]
fn mutation_loop_over_damaged_streams_never_panics_or_hangs() {
    crate::hls::tests::quiet_panics();
    let d = fixture();
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let (mut panics, mut slow) = (0, 0);
    for _ in 0..300 {
        let mut m = d[(rnd() % 50_000) as usize..].to_vec();
        for _ in 0..1 + rnd() % 40 {
            let i = (rnd() % m.len() as u64) as usize;
            match rnd() % 4 {
                0 => m[i] = rnd() as u8,
                1 => m.truncate(i.max(1)),
                2 => {
                    let j = (i + 188).min(m.len());
                    let part = m[i..j].to_vec();
                    m.splice(i..i, part);
                }
                _ => {
                    let j = (rnd() % m.len() as u64) as usize;
                    m.swap(i, j);
                }
            }
        }
        let t0 = Instant::now();
        let r = std::panic::catch_unwind(|| {
            let mut c = Cutter::new();
            for ch in m.chunks(1316) {
                if c.feed(ch).is_err() {
                    break;
                }
            }
            c.take().len()
        });
        panics += usize::from(r.is_err());
        slow += usize::from(t0.elapsed() > Duration::from_secs(1));
    }
    println!("live TS mutation loop: 300 cases, {panics} panics, {slow} over 1 s");
    assert_eq!((panics, slow), (0, 0));
}

/// A minute of segments is kept, so each has a buffer of its own size, not the roomy one it was made in.
#[test]
fn a_finished_segment_is_packed_to_its_size() {
    let mut c = Cutter::new();
    let mut segs = Vec::new();
    for ch in fixture().chunks(64 * 1024) {
        c.feed(ch).unwrap();
        segs.extend(c.take());
    }
    assert!(segs.len() > 5);
    let (used, room): (usize, usize) = (segs.iter().map(|s| s.data.len()).sum(), segs.iter().map(|s| s.data.capacity()).sum());
    assert_eq!(room, used);
    assert!(c.cur.as_ref().is_some_and(|b| b.data.capacity() >= SPARE), "the next one is made in the roomy one");
}

/// What nobody needs of the segments kept: all before the last keyframe segment that lies BEHIND_S behind the reader
/// furthest behind; nothing while nobody reads, or while a paused reader stands at the oldest.
#[test]
fn what_lies_behind_every_reader_is_let_go_back_to_a_keyframe() {
    // 100 segments of 0.2 s from msn 10 on, a keyframe every 10th (2 s)
    let segs: VecDeque<Seg> = (0..100).map(|i| Seg { msn: 10 + i, data: Arc::new(vec![0; 188]), duration: 0.2, disc: 0, key: i % 10 == 0, base: 0.0 }).collect();
    assert_eq!(behind(&segs, NOBODY), 0);
    assert_eq!(behind(&VecDeque::new(), 10), 0, "nothing kept yet");
    assert_eq!(behind(&segs, 10), 0, "paused at the oldest");
    assert_eq!(behind(&segs, 3), 0, "older than any kept");
    assert_eq!(behind(&segs, 10 + 20), 0, "4 s behind it");
    // at index 57: 5 s back is index 32 (or 31, by rounding), the keyframe before it 30
    assert_eq!(behind(&segs, 10 + 57), 30);
    // waiting for the next one, not there yet: 5 s back is 75, its keyframe 70
    assert_eq!(behind(&segs, 110), 70);
    let none: VecDeque<Seg> = segs.iter().cloned().map(|s| Seg { key: false, ..s }).collect();
    assert_eq!(behind(&none, 110), 0, "no keyframe to start from: as many as fit");
}

/// `n` pictures at 25 a second, keyframes where `key` says so, as an RTSP camera's come from its mux.
fn camera(n: i64, key: impl Fn(i64) -> bool) -> Vec<Seg> {
    let mut m = crate::rtsp::mux::Mux::new(Some(crate::rtsp::mux::Video::H264), None);
    let mut ts = Vec::new();
    for i in 0..n {
        m.picture(&mut ts, &[0, 0, 0, 1, if key(i) { 0x65 } else { 0x41 }, 0x88, 0x84, 1, 2, 3], 900_000 + i * 3600, key(i));
    }
    let mut c = Cutter::new();
    c.feed(&ts).unwrap();
    c.take()
}

/// A keyframe starts a segment wherever it falls among the 0.2 s cuts: a reader opened anew can start at each, and what
/// lies behind the readers can go. (Every other one was missed, or all but the first.)
#[test]
fn every_keyframe_starts_a_segment() {
    for every in [25, 33, 48, 50, 52, 75] {
        let segs = camera(400, |i| i % every == 0);
        let (mut at, mut keys) = (0.0, Vec::new());
        for s in &segs {
            if s.key {
                keys.push((at * 25.0f64).round() as i64);
            }
            at += s.duration;
        }
        let want: Vec<i64> = (0..400).step_by(every as usize).filter(|&i| (i as f64) < (at * 25.0).round()).collect();
        assert_eq!(keys, want, "a keyframe every {every} pictures");
    }
    // nothing but keyframes: still cut by the clock, not at every picture
    let segs = camera(250, |_| true);
    assert!(segs.len() <= 51 && segs.iter().skip(1).all(|s| s.duration > 0.15), "{}", segs.len());
}
