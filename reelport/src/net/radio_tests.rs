//! Radio against a radio server of the test's own on 127.0.0.1 (never another address): ICY metadata taken out of the
//! octets wherever the reads split it, the titles kept in order and taken when the player reaches them, SHOUTcast's
//! "ICY 200 OK" read over a socket of our own, a dropped stream asked for again from "now", a server that lies about
//! its interval given up by name, and the mutation loop over ICY streams with its planted-panic control.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

/// How the test station answers.
#[derive(Clone)]
struct Radio {
    /// Sent round and round from "now" (a station never ends).
    sound: Arc<Vec<u8>>,
    /// The title from each sound octet on.
    titles: Vec<(usize, Vec<u8>)>,
    metaint: usize,
    /// "HTTP/1.0 200 OK" or "ICY 200 OK".
    status: &'static str,
    /// icy-metaint said (else blocks are sent with no header: the control).
    header: bool,
    /// icy-metaint says this instead of `metaint`.
    lie: Option<usize>,
    /// The first connection is closed after this many sound octets.
    drop_after: Option<usize>,
    /// Connections after the first get a 404 (the reconnect's control).
    once: bool,
    /// The first connection sends nothing more after this many sound octets, holding the socket open for 10 s.
    stall_after: Option<usize>,
    /// Written in writes of this many octets (blocks split everywhere).
    chunk: usize,
    /// Mutations (the loop): the n-th block's length octet changed, a block of junk, the planted panic's title.
    bad_len: Option<(usize, u8)>,
    junk_block: Option<usize>,
    plant: bool,
}

impl Radio {
    fn new(sound: Arc<Vec<u8>>) -> Radio {
        Radio { sound, titles: Vec::new(), metaint: 4000, status: "HTTP/1.0 200 OK", header: true, lie: None, drop_after: None, once: false, stall_after: None, chunk: 997, bad_len: None, junk_block: None, plant: false }
    }
}

struct Station {
    port: u16,
    /// The connections made.
    conns: Arc<AtomicUsize>,
    asked_icy: Arc<Mutex<Vec<bool>>>,
}

impl Station {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/radio", self.port)
    }
}

fn station(r: Radio) -> Station {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    assert!(l.local_addr().unwrap().ip().is_loopback());
    let port = l.local_addr().unwrap().port();
    let (now, conns, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
    let (n2, c2, a2) = (now.clone(), conns.clone(), asked.clone());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { continue };
            let (r, now, conns, asked) = (r.clone(), n2.clone(), c2.clone(), a2.clone());
            std::thread::spawn(move || listener(s, &r, &now, &conns, &asked));
        }
    });
    Station { port, conns, asked_icy: asked }
}

/// A metadata block: the length octet, then the text NUL-padded to a multiple of 16.
fn block(text: &[u8]) -> Vec<u8> {
    let n = text.len().div_ceil(16);
    let mut b = vec![n as u8];
    b.extend_from_slice(text);
    b.resize(1 + n * 16, 0);
    b
}

fn listener(s: TcpStream, r: &Radio, now: &AtomicUsize, conns: &AtomicUsize, asked: &Mutex<Vec<bool>>) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut rd = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    let mut icy = false;
    loop {
        let mut l = String::new();
        if rd.read_line(&mut l).unwrap_or(0) == 0 {
            return;
        }
        if l.trim_end().is_empty() {
            break;
        }
        icy |= l.to_ascii_lowercase().starts_with("icy-metadata: 1");
    }
    let n = conns.fetch_add(1, Ordering::AcqRel);
    asked.lock().unwrap().push(icy);
    if r.once && n > 0 {
        let _ = w.write_all(b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let meta = icy || !r.header;
    let mut h = format!("{}\r\nContent-Type: audio/mpeg\r\nicy-name: Test Station\r\nicy-genre: Tests\r\nicy-br: 128\r\n", r.status);
    if icy && r.header {
        h += &format!("icy-metaint: {}\r\n", r.lie.unwrap_or(r.metaint));
    }
    if r.plant {
        h += "X-Plant: 1\r\n";
    }
    h += "\r\n";
    if w.write_all(h.as_bytes()).is_err() {
        return;
    }
    // the stream from "now", a block after every `metaint` sound octets (the title when it changed on this
    // connection, else an empty one)
    let mut out = Vec::new();
    let mut sent_title: Option<Vec<u8>> = None;
    let mut since = 0usize;
    let mut blocks = 0usize;
    let mut this_conn = 0usize;
    loop {
        let at = now.fetch_add(1, Ordering::AcqRel);
        if r.drop_after.is_some_and(|d| n == 0 && this_conn >= d) {
            now.fetch_sub(1, Ordering::AcqRel);
            break;
        }
        if r.stall_after.is_some_and(|d| n == 0 && this_conn >= d) {
            now.fetch_sub(1, Ordering::AcqRel);
            let _ = w.write_all(&out);
            std::thread::sleep(Duration::from_secs(10));
            return;
        }
        out.push(r.sound[at % r.sound.len()]);
        this_conn += 1;
        since += 1;
        if meta && since == r.metaint {
            since = 0;
            let title = r.titles.iter().rev().find(|(from, _)| *from <= at).map(|(_, t)| t.clone());
            let mut b = if r.plant {
                block(b"StreamTitle='PLANTED PANIC';")
            } else if title != sent_title {
                let mut text = b"StreamTitle='".to_vec();
                text.extend_from_slice(title.as_deref().unwrap_or_default());
                text.extend_from_slice(b"';StreamUrl='';");
                sent_title = title;
                block(&text)
            } else {
                vec![0]
            };
            if r.junk_block == Some(blocks) {
                b = std::iter::once(255u8).chain((0..255 * 16).map(|i| (i * 7 + 3) as u8)).collect();
            }
            if let Some((k, v)) = r.bad_len {
                if k == blocks {
                    b[0] = v;
                }
            }
            blocks += 1;
            out.extend_from_slice(&b);
        }
        if out.len() >= r.chunk {
            if w.write_all(&out).is_err() {
                return;
            }
            out.clear();
        }
    }
    // only a drop ends a connection: the station itself never ends (its sound goes round)
    let _ = w.write_all(&out);
    let _ = w.shutdown(Shutdown::Both);
}

fn pattern(n: usize) -> Arc<Vec<u8>> {
    Arc::new((0..n).map(|i| ((i * 31 + (i >> 11) * 7) % 251) as u8).collect())
}

/// `n` octets from the address, as a reader gets them (an error ends it).
fn read_n(url: &str, n: usize) -> (Vec<u8>, Option<String>) {
    let mut w = Web::open(url).unwrap();
    let mut out = vec![0u8; n];
    let mut got = 0;
    while got < n {
        match w.read(&mut out[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) => {
                out.truncate(got);
                return (out, Some(e.to_string()));
            }
        }
    }
    out.truncate(got);
    (out, None)
}

fn at(url: &str) -> PathBuf {
    PathBuf::from(url)
}

/// The blocks are taken out wherever a read splits them (writes of 997 octets, then of 1 octet): the reader gets the
/// sound octet for octet; the titles (UTF-8, Latin-1, quotes and semicolons) come in order, each taken when the
/// player reaches its place. Control: blocks sent without icy-metaint stay in the octets.
#[test]
fn icy_blocks_are_taken_out_wherever_split_and_titles_come_in_order() {
    let sound = pattern(120_000);
    let titles = vec![(0usize, b"One".to_vec()), (40_000, "Bj\u{f6}rk - J\u{f3}ga".as_bytes().to_vec()), (80_000, b"Caf\xE9 'quoted'; part 2".to_vec())];
    for chunk in [997usize, 1] {
        let s = station(Radio { titles: titles.clone(), chunk, ..Radio::new(sound.clone()) });
        let (got, err) = read_n(&s.url(), sound.len());
        assert_eq!(err, None);
        assert!(got == *sound, "chunk {chunk}: the sound differs from octet {:?}", got.iter().zip(sound.iter()).position(|(a, b)| a != b));
        assert_eq!(s.asked_icy.lock().unwrap().as_slice(), [true]);
        let p = at(&s.url());
        let st = station_of(&p);
        assert_eq!((st.name.as_str(), st.genre.as_str(), st.bitrate, st.metaint, st.answer), ("Test Station", "Tests", Some(128), Some(4000), "HTTP"));
        // nothing is heard before the player says where it is: then the titles in order
        assert_eq!(st.titles_seen, 0);
        play_to(&p, 50_000);
        let st = station_of(&p);
        assert_eq!((st.titles_seen, st.title.as_deref()), (2, Some("Bj\u{f6}rk - J\u{f3}ga")));
        play_to(&p, u64::MAX);
        let st = station_of(&p);
        let heard: Vec<(&str, u64)> = st.history.iter().map(|h| (h.1.as_str(), h.2)).collect();
        // each title in the first block after the octet where it changed (within one interval of it)
        assert_eq!(heard, [("One", 4000), ("Bj\u{f6}rk - J\u{f3}ga", 44_000), ("Caf\u{e9} 'quoted'; part 2", 84_000)]);
        // the station never ends: the fetch reads on ahead of the reader, so 30 blocks at least
        assert!(st.blocks >= 30 && st.bad_blocks == 0, "{} {}", st.blocks, st.bad_blocks);
    }
    // the control: the same blocks with no icy-metaint header are octets of the "sound"
    let s = station(Radio { titles, header: false, ..Radio::new(sound.clone()) });
    let (got, _) = read_n(&s.url(), sound.len());
    assert!(got != *sound);
}

fn station_of(p: &Path) -> crate::radio::Station {
    super::station(p).expect("a station")
}

/// SHOUTcast v1's "ICY 200 OK", which WinHTTP refuses: asked for again over a socket of our own, the station's sound
/// unbroken from where it is then, and its titles. Control: an Icecast-style "HTTP/1.0 200 OK" stays with WinHTTP (its answer says HTTP).
#[test]
fn icy_200_ok_is_read_over_a_socket_of_our_own() {
    let sound = pattern(60_000);
    for (status, answer) in [("ICY 200 OK", "ICY"), ("HTTP/1.0 200 OK", "HTTP")] {
        let s = station(Radio { status, titles: vec![(0, b"Shout".to_vec())], ..Radio::new(sound.clone()) });
        let (got, err) = read_n(&s.url(), sound.len());
        assert_eq!(err, None, "{status}");
        // the refused WinHTTP answer used up some of the station's time: the sound goes on from "now", unbroken
        let from = (0..sound.len()).find(|&o| got.iter().enumerate().all(|(i, &b)| b == sound[(o + i) % sound.len()]));
        assert!(from.is_some(), "{status}: the sound is not the station's, unbroken");
        let p = at(&s.url());
        play_to(&p, u64::MAX);
        let st = station_of(&p);
        assert_eq!((st.answer, st.title.as_deref(), st.name.as_str()), (answer, Some("Shout"), "Test Station"), "{status}");
    }
}

/// A dropped stream is asked for again at once, from where the station is now: the reader goes on with no octet lost
/// or doubled (the test station's "now" is where the last connection stopped), the reconnect and its gap counted.
/// Control: a station that answers only once ends the reading with an error.
#[test]
fn a_dropped_radio_stream_is_asked_for_again_from_now() {
    let sound = pattern(150_000);
    let s = station(Radio { drop_after: Some(50_000), ..Radio::new(sound.clone()) });
    let t0 = Instant::now();
    let (got, err) = read_n(&s.url(), sound.len());
    assert_eq!(err, None);
    assert!(got == *sound);
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    let st = station_of(&at(&s.url()));
    assert_eq!((st.reconnects, s.conns.load(Ordering::Acquire)), (1, 2));
    assert!(st.gap_last_ms > 0.0 && st.gap_last_ms < 2000.0, "{}", st.gap_last_ms);
    // the control
    let s = station(Radio { drop_after: Some(50_000), once: true, ..Radio::new(sound.clone()) });
    let (got, err) = read_n(&s.url(), sound.len());
    assert!(err.is_some() && got.len() < sound.len(), "{} {err:?}", got.len());
}

/// A station whose server stops sending but keeps the connection open is not waited on: after LIVE_STALL_MS with no
/// octets it is asked for again from "now", the reader going on unbroken. Control: the same 3 s wait for octets
/// that a station sending steadily never hits (no reconnect).
#[test]
fn a_stalled_radio_stream_is_asked_for_again_without_waiting_for_the_receive_timeout() {
    let sound = pattern(150_000);
    let s = station(Radio { stall_after: Some(50_000), ..Radio::new(sound.clone()) });
    let t0 = Instant::now();
    let (got, err) = read_n(&s.url(), sound.len());
    let took = t0.elapsed();
    assert_eq!(err, None);
    assert!(got == *sound);
    // waited out, the stall would end with the station's 10 s hold (10.3 s before LIVE_STALL_MS; 4.3 s after, 7.1 s
    // while the whole suite runs)
    assert!(took >= Duration::from_millis(LIVE_STALL_MS as u64) && took < Duration::from_millis(9_500), "{took:?}");
    let st = station_of(&at(&s.url()));
    assert_eq!((st.reconnects, s.conns.load(Ordering::Acquire)), (1, 2));
    // the gap counts from the last octets, not from giving the connection up
    assert!(st.gap_last_ms >= LIVE_STALL_MS as f64, "{}", st.gap_last_ms);
    // the control
    let s = station(Radio::new(sound.clone()));
    let (got, err) = read_n(&s.url(), sound.len());
    assert!(err.is_none() && got == *sound);
    assert_eq!(station_of(&at(&s.url())).reconnects, 0);
}

/// A server whose icy-metaint is wrong: two blocks that don't read as metadata in a row and the stream is asked for
/// again without metadata (by name, in the stats), the sound going on; an interval past the limit is not asked
/// for at all. Control: one damaged block alone is ignored and counted.
#[test]
fn a_wrong_interval_is_given_up_by_name_and_the_sound_goes_on() {
    let sound = pattern(200_000);
    let s = station(Radio { lie: Some(3000), ..Radio::new(sound.clone()) });
    let (got, err) = read_n(&s.url(), 150_000);
    assert_eq!((err, got.len()), (None, 150_000));
    let st = station_of(&at(&s.url()));
    assert!(st.icy_error.as_deref().is_some_and(|e| e.contains("asked again without titles")), "{:?}", st.icy_error);
    assert_eq!(s.asked_icy.lock().unwrap().as_slice(), [true, false]);
    // past the limit: never asked for
    let s = station(Radio { lie: Some(10_000_000), ..Radio::new(sound.clone()) });
    let (_, err) = read_n(&s.url(), 50_000);
    assert_eq!(err, None);
    let st = station_of(&at(&s.url()));
    assert!(st.icy_error.as_deref().is_some_and(|e| e.contains("icy-metaint")), "{:?}", st.icy_error);
    // the control: one junk block in a good stream
    let s = station(Radio { junk_block: Some(3), titles: vec![(0, b"T".to_vec())], ..Radio::new(sound.clone()) });
    let (got, err) = read_n(&s.url(), 100_000);
    assert_eq!(err, None);
    assert!(got[..12_000] == sound[..12_000]);
    let st = station_of(&at(&s.url()));
    assert_eq!((st.bad_blocks, st.icy_error.is_none(), s.asked_icy.lock().unwrap().len()), (1, true, 1));
}

/// The mutation loop over ICY streams: lengths of blocks changed, junk blocks, lies about the interval, writes split
/// anywhere, drops. 0 panics (on the reader or the fetch thread) and 0 hangs. Control: a planted panic on a title is
/// found in every case.
#[test]
fn mutation_loop_over_icy_streams_never_panics_or_hangs() {
    crate::hls::tests::quiet_panics();
    let run = |cases: u64, plant: bool| {
        let before = FETCH_PANICS.load(Ordering::Relaxed);
        let (mut panics, mut hangs, mut errors) = (0u64, 0u64, 0u64);
        let sound = pattern(40_000);
        for batch in (0..cases).collect::<Vec<_>>().chunks(8) {
            let runs: Vec<_> = batch
                .iter()
                .map(|&n| {
                    let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                    let mut rnd = move || {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x
                    };
                    let mut r = Radio::new(sound.clone());
                    r.metaint = 500 + (rnd() % 3000) as usize;
                    r.chunk = 1 + (rnd() % 3000) as usize;
                    r.titles = vec![(0, (0..(rnd() % 300)).map(|_| rnd() as u8).collect()), (20_000, b"x';y='z".to_vec())];
                    match rnd() % 5 {
                        0 => r.bad_len = Some(((rnd() % 6) as usize, rnd() as u8)),
                        1 => r.junk_block = Some((rnd() % 6) as usize),
                        2 => r.lie = Some(1 + (rnd() % 600_000) as usize),
                        3 => r.drop_after = Some((rnd() % 30_000) as usize),
                        _ => {}
                    }
                    r.plant = plant;
                    let s = station(r);
                    let (tx, rx) = std::sync::mpsc::channel();
                    let url = s.url();
                    std::thread::spawn(move || {
                        crate::hls::tests::quiet_panics();
                        let r = std::panic::catch_unwind(|| {
                            let (got, err) = read_n(&url, 30_000);
                            let p = at(&url);
                            play_to(&p, u64::MAX);
                            let _ = stats_json(&p);
                            (got.len(), err)
                        });
                        let _ = tx.send(r);
                    });
                    (rx, s)
                })
                .collect();
            for (rx, _s) in runs {
                match rx.recv_timeout(Duration::from_secs(40)) {
                    Ok(Ok((_, None))) => {}
                    Ok(Ok((_, Some(_)))) => errors += 1,
                    Ok(Err(_)) => panics += 1,
                    Err(_) => hangs += 1,
                }
            }
        }
        (panics, FETCH_PANICS.load(Ordering::Relaxed) - before, hangs, errors)
    };
    let _turn = crate::hls::tests::LOOP_TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (panics, fetch, hangs, errors) = run(96, false);
    let (cpanics, cfetch, changs, _) = run(16, true);
    println!("icy mutation loop: 96 cases, {panics} panics (+{fetch} on fetch threads), {hangs} hangs, {errors} ended in an error; control (planted panic): {cpanics}+{cfetch} panics of 16, {changs} hangs");
    assert_eq!((panics, fetch, hangs), (0, 0, 0));
    // the blocks are taken out as the reader takes its octets: the planted panic shows there (or on a fetch thread)
    assert_eq!(cpanics + cfetch, 16, "the planted panic must be found in every case");
}
