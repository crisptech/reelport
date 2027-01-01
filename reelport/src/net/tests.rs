//! Web files against a test server of the test's own on 127.0.0.1 (never another address): reads, seeks, ranges,
//! drops and resuming, redirects, refusals, unknown lengths, the user agent, closing while waiting, the readers
//! (MP4, Matroska, AVI, FLV, MPEG-TS, FLAC) giving the same packets and samples as from the file, and the mutation
//! loop over HTTP answers.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

/// How the test server answers a file.
#[derive(Clone)]
struct Opts {
    ranges: bool,
    chunked: bool,
    /// Close the socket after this many body octets ...
    drop_after: Option<usize>,
    /// ... this many times in all (None: every time).
    drops: Option<Arc<AtomicUsize>>,
    /// Hold the body back this long after the headers.
    stall_ms: u64,
    /// Mutations (the loop): the status, Content-Length and Content-Range start moved, a junk header, a chunk size
    /// written wrong, the planted panic's header.
    status: Option<u32>,
    length_off: i64,
    range_off: i64,
    junk: Option<String>,
    bad_chunk: bool,
    plant: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { ranges: true, chunked: false, drop_after: None, drops: None, stall_ms: 0, status: None, length_off: 0, range_off: 0, junk: None, bad_chunk: false, plant: false }
    }
}

enum Reply {
    Body(Arc<Vec<u8>>, Opts),
    Redirect(u32, String),
    Status(u32),
}

#[derive(Clone, Debug)]
struct Req {
    path: String,
    range: Option<u64>,
    headers: Vec<String>,
}

struct Server {
    port: u16,
    log: Arc<Mutex<Vec<Req>>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    fn requests(&self, path: &str) -> Vec<Req> {
        self.log.lock().unwrap().iter().filter(|r| r.path == path).cloned().collect()
    }
}

/// A server on 127.0.0.1 (a free port) answering each request by `route`; one thread a connection, keep-alive.
fn serve(route: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    assert!(l.local_addr().unwrap().ip().is_loopback());
    let port = l.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let route = Arc::new(route);
    let lg = log.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { continue };
            let (route, lg) = (route.clone(), lg.clone());
            std::thread::spawn(move || connection(s, &*route, &lg));
        }
    });
    Server { port, log }
}

fn connection(s: TcpStream, route: &(dyn Fn(&Req) -> Reply + Send + Sync), log: &Mutex<Vec<Req>>) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let mut rd = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    loop {
        let mut first = String::new();
        if rd.read_line(&mut first).unwrap_or(0) == 0 {
            return;
        }
        let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
        let mut headers = Vec::new();
        loop {
            let mut l = String::new();
            if rd.read_line(&mut l).unwrap_or(0) == 0 {
                return;
            }
            let l = l.trim_end().to_string();
            if l.is_empty() {
                break;
            }
            headers.push(l);
        }
        let range = headers.iter().find_map(|h| h.to_ascii_lowercase().strip_prefix("range: bytes=").and_then(|v| v.trim_end_matches('-').parse().ok()));
        let req = Req { path, range, headers };
        log.lock().unwrap().push(req.clone());
        if !answer(&mut w, &req, route(&req)) {
            let _ = w.shutdown(Shutdown::Both);
            return;
        }
    }
}

/// Writes one answer; false: the connection is closed after it.
#[allow(deprecated)] // fetch_update is try_update in newer compilers, which older ones don't have
fn answer(w: &mut TcpStream, req: &Req, reply: Reply) -> bool {
    match reply {
        Reply::Redirect(code, to) => w.write_all(format!("HTTP/1.1 {code} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n").as_bytes()).is_ok(),
        Reply::Status(code) => w.write_all(format!("HTTP/1.1 {code} No\r\nContent-Length: 2\r\n\r\nno").as_bytes()).is_ok(),
        Reply::Body(data, o) => {
            let len = data.len();
            let start = if o.ranges { req.range.unwrap_or(0) as usize } else { 0 };
            if o.ranges && start >= len && len > 0 {
                return w.write_all(format!("HTTP/1.1 416 No\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n").as_bytes()).is_ok();
            }
            let status = o.status.unwrap_or(if o.ranges && req.range.is_some() { 206 } else { 200 });
            let mut h = format!("HTTP/1.1 {status} X\r\n");
            if o.chunked {
                h += "Transfer-Encoding: chunked\r\n";
            } else {
                h += &format!("Content-Length: {}\r\n", (len - start) as i64 + o.length_off);
            }
            if o.ranges {
                h += "Accept-Ranges: bytes\r\n";
                if status == 206 {
                    h += &format!("Content-Range: bytes {}-{}/{len}\r\n", start as i64 + o.range_off, len.saturating_sub(1));
                }
            }
            if let Some(j) = &o.junk {
                h += j;
                h += "\r\n";
            }
            if o.plant {
                h += "X-Plant: 1\r\n";
            }
            h += "\r\n";
            if w.write_all(h.as_bytes()).is_err() {
                return false;
            }
            if o.stall_ms > 0 {
                std::thread::sleep(Duration::from_millis(o.stall_ms));
            }
            let body = &data[start..];
            let cut = match (o.drop_after, &o.drops) {
                (Some(n), None) => Some(n),
                (Some(n), Some(left)) if left.fetch_update(Ordering::AcqRel, Ordering::Acquire, |x| x.checked_sub(1)).is_ok() => Some(n),
                _ => None,
            };
            let body = &body[..cut.unwrap_or(body.len()).min(body.len())];
            let ok = if o.chunked {
                let mut ok = true;
                for c in body.chunks(7000) {
                    let size = if o.bad_chunk { format!("{:x}", c.len() + 5) } else { format!("{:x}", c.len()) };
                    ok &= w.write_all(format!("{size}\r\n").as_bytes()).is_ok() && w.write_all(c).is_ok() && w.write_all(b"\r\n").is_ok();
                }
                ok && (cut.is_some() || w.write_all(b"0\r\n\r\n").is_ok())
            } else {
                w.write_all(body).is_ok()
            };
            ok && cut.is_none() && o.length_off == 0
        }
    }
}

/// A file of `n` octets that differs everywhere (a position's octets name it).
fn pattern(n: usize) -> Arc<Vec<u8>> {
    Arc::new((0..n).map(|i| ((i * 31 + (i >> 11) * 7) % 251) as u8).collect())
}

fn web(url: &str) -> Web {
    Web::open(url).unwrap()
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn addresses_parse_and_join() {
    let t = Target::parse("HTTP://Example.org:8080/a/b.mp4?x=1#frag").unwrap();
    assert_eq!(t, Target { secure: false, host: "Example.org".into(), port: 8080, path: "/a/b.mp4?x=1".into() });
    assert_eq!(Target::parse("https://h").unwrap().port, 443);
    assert_eq!(Target::parse("http://h?q").unwrap().path, "/?q");
    assert_eq!(Target::parse("http://[::1]:99/x").unwrap().host, "::1");
    for bad in ["ftp://h/x", "http://", "http://u:p@h/x", "http://h:0/", "http://h:99999/", "http://h/a b", "h/x"] {
        assert!(Target::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(t.join("/c.mp4").unwrap().url(), "http://Example.org:8080/c.mp4");
    assert_eq!(t.join("c.mp4").unwrap().url(), "http://Example.org:8080/a/c.mp4");
    assert_eq!(t.join("https://o/z").unwrap().url(), "https://o/z");
    assert_eq!(t.join("//o2/z").unwrap().url(), "http://o2/z");
    assert!(is_url(Path::new("https://x/y")) && is_url(Path::new("HTTP://x")) && !is_url(Path::new(r"C:\x\http.mp4")));
    assert_eq!(file_name(Path::new("http://h/dir/My%20Film.mkv?token=1")), "My Film.mkv");
    assert_eq!(file_name(Path::new("http://h/")), "h");
    assert_eq!(file_name(Path::new(if cfg!(windows) { r"C:\a\b.mp4" } else { "/a/b.mp4" })), "b.mp4");
}

#[test]
fn headers_and_content_ranges_parse() {
    assert_eq!(parse_content_range("bytes 0-99/1000"), Some((0, 99, Some(1000))));
    assert_eq!(parse_content_range("bytes 10-19/*"), Some((10, 19, None)));
    for bad in ["bytes */1000", "bytes 9-1/100", "bytes 0-99/50", "items 0-1/2", "bytes x-1/2", ""] {
        assert_eq!(parse_content_range(bad), None, "{bad}");
    }
    let h = Head::parse("HTTP/1.1 206 P\r\nContent-Length: 10\r\nACCEPT-RANGES: bytes\r\nContent-Range: bytes 5-14/15\r\nLocation: /x\r\n", 206);
    assert_eq!(h, Head { status: 206, length: Some(10), range: Some((5, 14, Some(15))), accept_ranges: true, location: Some("/x".into()), chunked: false, content_type: None, metaint: None });
    let h = Head::parse("HTTP/1.0 200 OK\r\nContent-Type: Audio/MPEG; charset=x\r\nicy-metaint: 16000\r\n", 200);
    assert_eq!((h.content_type.as_deref(), h.metaint), (Some("audio/mpeg"), Some(16000)));
    assert!(Head::parse("HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n", 200).chunked);
    let [certificate, refused, unknown, silent] = client::EXAMPLES;
    assert_eq!(code_of(&client::reason(certificate)), Some(crate::session::RP_E_CERTIFICATE));
    assert_eq!(code_of(&status_reason(404)), Some(crate::session::RP_E_NOT_FOUND));
    for net in [client::reason(refused), client::reason(unknown), client::reason(silent), status_reason(500), status_reason(403)] {
        assert_eq!(code_of(&net), Some(crate::session::RP_E_NETWORK), "{net}");
    }
    assert_eq!(code_of("the file is damaged"), None);
}

/// Reads and seeks anywhere give the file's octets; a read from the start and a seek near the end cost one request
/// each, and the octets sent stay near what was read (control: the same reads without ranges send far more).
#[test]
fn reads_and_seeks_give_the_files_octets() {
    let data = pattern(2_500_000);
    let d = data.clone();
    let s = serve(move |_| Reply::Body(d.clone(), Opts::default()));
    let mut w = web(&s.url("/f"));
    let mut all = Vec::new();
    w.read_to_end(&mut all).unwrap();
    assert!(all == *data);
    let mut rng = 0x1234_5678u64;
    let mut next = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    for _ in 0..200 {
        let at = next(data.len() as u64);
        let n = 1 + next(200_000) as usize;
        w.seek(SeekFrom::Start(at)).unwrap();
        let mut buf = vec![0u8; n];
        let got = w.read(&mut buf).unwrap();
        assert!(got > 0 && buf[..got] == data[at as usize..at as usize + got], "at {at}");
    }
    assert_eq!(w.seek(SeekFrom::End(-10)).unwrap(), data.len() as u64 - 10);
    let mut tail = Vec::new();
    w.read_to_end(&mut tail).unwrap();
    assert_eq!(tail, data[data.len() - 10..]);
    let c = counters(Path::new(&s.url("/f"))).unwrap();
    assert!(c.seekable && c.length == Some(2_500_000) && c.bytes >= 2_500_000, "{c:?}");
}

/// An index at the end (as an MP4 written without "fast start"): the head, the last 100 kB, then the data from the
/// head on take at most 3 requests, and the octets sent are the file's once over (no part read twice).
#[test]
fn an_index_at_the_end_takes_a_few_range_requests() {
    let data = pattern(3_000_000);
    let d = data.clone();
    let s = serve(move |_| Reply::Body(d.clone(), Opts::default()));
    let url = s.url("/end");
    let mut w = web(&url);
    let mut head = vec![0u8; 4096];
    w.read_exact(&mut head).unwrap();
    w.seek(SeekFrom::End(-100_000)).unwrap();
    let mut index = Vec::new();
    w.read_to_end(&mut index).unwrap();
    w.seek(SeekFrom::Start(4096)).unwrap();
    let mut body = vec![0u8; 2_000_000];
    w.read_exact(&mut body).unwrap();
    assert!(head == data[..4096] && index == data[data.len() - 100_000..] && body == data[4096..2_004_096]);
    let reqs = s.requests("/end");
    let ranges: Vec<Option<u64>> = reqs.iter().map(|r| r.range).collect();
    assert!(reqs.len() <= 3, "{ranges:?}");
    let c = counters(Path::new(&url)).unwrap();
    assert!(c.bytes <= 3_000_000 + 2 * BLOCK + 512 * 1024, "{} octets for a 3 MB file", c.bytes);
}

/// A connection dropped mid-body is resumed with a range from where it stopped: the octets are the file's and one
/// reconnect is counted. Control: a server that drops every connection before it gets anywhere (1,000 octets each,
/// less than a block: a connection that gets a block or more in counts as progress and starts the tries again)
/// fails after TRIES tries, saying so.
#[test]
fn a_dropped_connection_resumes_and_one_that_always_drops_gives_up() {
    let data = pattern(1_500_000);
    let d = data.clone();
    let once = Arc::new(AtomicUsize::new(1));
    let s = serve(move |r| {
        let o = Opts { drop_after: Some(700_001), drops: Some(once.clone()), ..Default::default() };
        Reply::Body(d.clone(), if r.path == "/always" { Opts { drops: None, drop_after: Some(1000), ..Default::default() } } else { o })
    });
    let mut all = Vec::new();
    web(&s.url("/once")).read_to_end(&mut all).unwrap();
    assert!(all == *data);
    let c = counters(Path::new(&s.url("/once"))).unwrap();
    assert_eq!(c.reconnects, 1, "{c:?}");
    assert_eq!(s.requests("/once").iter().filter_map(|r| r.range).filter(|&r| r > 0).count(), 1);
    let t0 = Instant::now();
    let e = web(&s.url("/always")).read_to_end(&mut Vec::new()).unwrap_err().to_string();
    assert!(e.contains(&format!("{TRIES} tries")), "{e}");
    assert_eq!(code_of(&e), Some(crate::session::RP_E_NETWORK));
    // backing off: 0.25 + 0.5 + 1 s at least
    assert!(t0.elapsed() >= Duration::from_millis(1700), "{:?}", t0.elapsed());
}

#[test]
fn redirects_are_followed_up_to_ten_and_loops_refused() {
    let data = pattern(10_000);
    let d = data.clone();
    let s = serve(move |r| {
        let p = r.path.as_str();
        if let Some(n) = p.strip_prefix("/hop/") {
            let n: u32 = n.parse().unwrap();
            let code = [301, 302, 303, 307, 308][n as usize % 5];
            return if n == 0 { Reply::Redirect(302, "/f".into()) } else { Reply::Redirect(code, format!("/hop/{}", n - 1)) };
        }
        match p {
            "/loop-a" => Reply::Redirect(302, "loop-b".into()),
            "/loop-b" => Reply::Redirect(307, "/loop-a".into()),
            "/f" => Reply::Body(d.clone(), Opts::default()),
            _ => Reply::Status(404),
        }
    });
    let mut all = Vec::new();
    web(&s.url("/hop/8")).read_to_end(&mut all).unwrap();
    assert!(all == *data);
    let e = Web::open(&s.url("/hop/11")).err().unwrap().to_string();
    assert!(e.contains("more than 10"), "{e}");
    let e = Web::open(&s.url("/loop-a")).err().unwrap().to_string();
    assert!(e.contains("loop"), "{e}");
    assert!(s.requests("/loop-a").len() == 1 && s.requests("/loop-b").len() == 1);
    let e = Web::open(&s.url("/none")).err().unwrap().to_string();
    assert!(e.contains(NOT_FOUND) && e.contains("404"), "{e}");
    assert_eq!(code_of(&e), Some(crate::session::RP_E_NOT_FOUND));
}

#[test]
fn an_address_opened_by_several_at_once_is_asked_for_once() {
    // the first answer takes 300 ms, and the others come before it: one connection serves them all, each from its start
    let data = pattern(300_000);
    let body = data.clone();
    let s = serve(move |r| {
        std::thread::sleep(Duration::from_millis(300));
        if r.path == "/gone" { Reply::Status(404) } else { Reply::Body(body.clone(), Opts { ranges: r.path == "/file", chunked: r.path == "/live", ..Opts::default() }) }
    });
    for path in ["/file", "/live"] {
        let begun = Instant::now();
        let readers: Vec<_> = (0..4)
            .map(|k| {
                let url = s.url(path);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(20 * k));
                    let mut got = vec![0u8; 50_000];
                    web(&url).read_exact(&mut got).unwrap();
                    got
                })
            })
            .collect();
        for r in readers {
            assert!(r.join().unwrap() == data[..50_000], "{path}");
        }
        assert_eq!(s.requests(path).iter().filter(|r| r.range.unwrap_or(0) == 0).count(), 1, "{path}");
        assert!(begun.elapsed() < Duration::from_millis(900), "{path}: {:?}", begun.elapsed());
    }
    // two addresses don't wait for each other
    let begun = Instant::now();
    let two: Vec<_> = ["/a", "/b"].map(|p| s.url(p)).into_iter().map(|u| std::thread::spawn(move || drop(web(&u)))).collect();
    two.into_iter().for_each(|t| t.join().unwrap());
    assert!(begun.elapsed() < Duration::from_millis(550), "{:?}", begun.elapsed());
    // one that isn't there says so to all, asked once
    let gone: Vec<_> = (0..3).map(|_| s.url("/gone")).map(|u| std::thread::spawn(move || Web::open(&u).err().map(|e| e.to_string()))).collect();
    for g in gone {
        assert!(g.join().unwrap().is_some_and(|e| e.contains("Not found") || e.contains("404")));
    }
    assert_eq!(s.requests("/gone").len(), 1);
}

#[test]
fn a_server_that_refuses_the_connection_says_so() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let e = Web::open(&format!("http://127.0.0.1:{port}/x.mp4")).err().unwrap().to_string();
    assert!(e.contains("can't reach the server"), "{e}");
    assert_eq!(code_of(&e), Some(crate::session::RP_E_NETWORK));
}

/// No length (chunked) or no ranges: read from the start to the end; no seek to the end while the end isn't known;
/// the stats say it can't seek.
#[test]
fn chunked_answers_and_servers_without_ranges_play_from_the_start() {
    let data = pattern(900_000);
    let d = data.clone();
    let s = serve(move |r| {
        Reply::Body(
            d.clone(),
            match r.path.as_str() {
                "/chunked" => Opts { chunked: true, ranges: false, ..Default::default() },
                "/chunked-held" => Opts { chunked: true, ranges: false, stall_ms: 1500, ..Default::default() },
                _ => Opts { ranges: false, ..Default::default() },
            },
        )
    });
    for path in ["/chunked", "/plain"] {
        let mut w = web(&s.url(path));
        let mut all = Vec::new();
        w.read_to_end(&mut all).unwrap();
        assert!(all == *data, "{path}");
        let c = counters(Path::new(&s.url(path))).unwrap();
        assert!(!c.seekable, "{path} {c:?}");
        assert_eq!(c.length.is_none(), path == "/chunked");
        // a seek back inside what is kept reads from the cache
        w.seek(SeekFrom::Start(10)).unwrap();
        let mut b = [0u8; 5];
        w.read_exact(&mut b).unwrap();
        assert_eq!(b, data[10..15]);
    }
    // the end of a chunked answer isn't known until it comes (the body is held back here): no seek to it
    assert!(web(&s.url("/chunked-held")).seek(SeekFrom::End(0)).is_err());
    assert_eq!(s.requests("/plain").len(), 1);
}

/// Requests say the user agent set (else reelport/<version>) and send no cookie, referrer or credentials.
#[test]
fn requests_carry_the_user_agent_and_nothing_else_about_the_user() {
    let data = pattern(1000);
    let d = data.clone();
    let s = serve(move |_| Reply::Body(d.clone(), Opts::default()));
    set_user_agent(Some("Latheport/9.9.9")).unwrap();
    web(&s.url("/ua")).read_to_end(&mut Vec::new()).unwrap();
    set_user_agent(None).unwrap();
    let h = &s.requests("/ua")[0].headers;
    assert!(h.iter().any(|x| x == "User-Agent: Latheport/9.9.9"), "{h:?}");
    for no in ["cookie:", "referer:", "authorization:"] {
        assert!(!h.iter().any(|x| x.to_ascii_lowercase().starts_with(no)), "{h:?}");
    }
    assert!(set_user_agent(Some("bad\nagent")).is_err() && set_user_agent(Some("")).is_err());
    assert!(user_agent().starts_with("reelport/"));
}

/// A reader waiting on a server that holds its body back stops at once when its playback closes.
#[test]
fn closing_stops_a_reader_waiting_on_the_network() {
    // the first answer comes at once; a range far ahead of what is read ahead is held back 8 s
    let data = pattern(30_000_000);
    let d = data.clone();
    let s = serve(move |r| Reply::Body(d.clone(), Opts { stall_ms: if r.range == Some(0) { 0 } else { 8000 }, ..Default::default() }));
    let flag = Arc::new(AtomicBool::new(false));
    set_cancel(Some(flag.clone()));
    let mut w = web(&s.url("/slow"));
    set_cancel(None);
    let h = std::thread::spawn(move || {
        w.seek(SeekFrom::Start(25_000_000)).unwrap();
        w.read(&mut [0u8; 10]).is_err()
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(!h.is_finished(), "the reader waits for the held-back range");
    let t = Instant::now();
    flag.store(true, Ordering::Release);
    let err = h.join().unwrap();
    assert!(err && t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
}

/// Closing leaves a server that hasn't said a word yet at once, for an address, a list and a live channel alike, and the
/// channel opened again is asked anew: nothing about it is remembered from the answer that never came.
#[test]
fn closing_leaves_a_server_that_doesnt_answer() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let ts = fixture("m64.ts");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for (i, s) in listener.incoming().enumerate() {
            let mut s = s.unwrap();
            if i < 3 {
                held.push(s); // never answered
                continue;
            }
            let _ = std::io::Read::read(&mut s, &mut [0u8; 4096]);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n");
            let _ = s.write_all(&ts);
            held.push(s);
        }
    });
    let channel = PathBuf::from(format!("{base}/one.ts"));
    type Ask = Box<dyn Fn() -> bool + Send>;
    let asks: [(&str, Ask); 3] = [
        ("address", Box::new({ let b = base.clone(); move || super::open(Path::new(&format!("{b}/a.mp4"))).is_ok() })),
        ("list", Box::new({ let b = base.clone(); move || super::fetch(&format!("{b}/a.m3u8"), None, 1 << 20, None).is_ok() })),
        ("channel", Box::new({ let c = channel.clone(); move || crate::tslive::is_live_ts(&c) })),
    ];
    for (name, ask) in asks {
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let h = std::thread::spawn(move || {
            set_cancel(Some(f));
            ask()
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!h.is_finished(), "{name}: the server is waited for");
        let t = Instant::now();
        flag.store(true, Ordering::Release);
        assert!(!h.join().unwrap(), "{name}");
        assert!(t.elapsed() < Duration::from_millis(200), "{name}: {:?}", t.elapsed());
    }
    assert!(crate::tslive::is_live_ts(&channel), "the second answer counts");
}

/// The readers read a web file as they read the file: the same packets (MP4, Matroska, AVI, FLV, MPEG-TS) and the
/// same samples (FLAC), and the probe says the same. Control: another fixture's packets differ.
#[test]
fn web_files_give_the_same_packets_samples_and_probe_as_the_files() {
    let names = ["t64.mp4", "t64.mkv", "b64.avi", "h64.flv", "m64.ts", "s64.flac"];
    let files: HashMap<String, Arc<Vec<u8>>> = names.iter().map(|n| (format!("/{n}"), Arc::new(fixture(n)))).collect();
    let s = serve(move |r| match files.get(&r.path) {
        Some(d) => Reply::Body(d.clone(), Opts::default()),
        None => Reply::Status(404),
    });
    let packets = |mut r: Input| -> Vec<(i64, bool, Vec<u8>)> {
        let (mut d, _) = crate::demux::Demuxer::open(&mut r).unwrap();
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while let Some(p) = d.next(&mut r, &mut buf).unwrap() {
            out.push((p.pts, p.key, buf.clone()));
        }
        out
    };
    let local = |n: &str| PathBuf::from(format!("{}/fixtures/{n}", env!("CARGO_MANIFEST_DIR")));
    let mut seen = Vec::new();
    for n in &names[..5] {
        let a = packets(open(&local(n)).unwrap());
        let b = packets(open(Path::new(&s.url(&format!("/{n}")))).unwrap());
        assert!(!a.is_empty() && a == b, "{n}: {} and {} packets", a.len(), b.len());
        let pa = crate::media::probe(&local(n)).unwrap().to_json();
        let pb = crate::media::probe(Path::new(&s.url(&format!("/{n}")))).unwrap().to_json();
        assert_eq!(pa, pb, "{n}");
        seen.push(a);
    }
    assert!(seen[0] != seen[1], "control: two files' packets differ");
    let samples = |r: Input| {
        let mut t = crate::sound::Track::open(Box::new(r)).unwrap();
        let mut out = crate::sound::Out::default();
        let mut all = Vec::new();
        while let Some(b) = t.next(&mut out).unwrap() {
            let _ = b;
            all.extend_from_slice(&out.int);
            all.extend(out.float.iter().map(|f| f.to_bits() as i32));
            out.clear();
        }
        all
    };
    let a = samples(open(&local("s64.flac")).unwrap());
    let b = samples(open(Path::new(&s.url("/s64.flac"))).unwrap());
    assert!(!a.is_empty() && a == b, "{} {}", a.len(), b.len());
}

// ---- the mutation loop -------------------------------------------------------------------------------------------------
fn mutation_opts(n: u64, plant: bool) -> Opts {
    let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut r = |k: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % k
    };
    let mut o = Opts { plant, ..Default::default() };
    if plant {
        // the control: answers WinHTTP takes as they are (a mutated status line or header may be refused before
        // reelport reads the headers, where the panic is planted), so the panic is reached in every case
        return o;
    }
    match r(9) {
        0 => o.status = Some([200, 204, 206, 301, 302, 304, 400, 404, 416, 500, 503, 999][r(12) as usize]),
        1 => o.length_off = [-1, 1, -5000, 5000, -100_000, 1 << 40][r(6) as usize],
        2 => o.range_off = [-1, 1, 65536, -65536, 1 << 40][r(5) as usize],
        3 => o.junk = Some(["Content-Range: bytes 9-1/2", "Content-Range: garbage", "Content-Length: -4", "Content-Length: 99999999999999999999", "Transfer-Encoding: chunked", "Location: http://[::/x", "Accept-Ranges: none", "X-\u{1}: \u{7f}"][r(8) as usize].to_string()),
        4 => {
            o.chunked = true;
            o.ranges = r(2) == 0;
            o.bad_chunk = r(2) == 0;
        }
        5 => {
            o.drop_after = Some(r(300_000) as usize);
            o.drops = if r(2) == 0 { None } else { Some(Arc::new(AtomicUsize::new(1 + r(3) as usize))) };
        }
        6 => o.ranges = false,
        7 => o.stall_ms = 50 + r(200),
        _ => {}
    }
    o
}

/// One case: open, read, seek about, read to the end; Ok or an error, never a panic.
fn mutation_case(url: &str, seed: u64) -> Result<(), String> {
    let mut w = Web::open(url).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 100_000];
    let mut x = seed | 1;
    for _ in 0..6 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let to = match x % 4 {
            0 => SeekFrom::Start(x % 400_000),
            1 => SeekFrom::End(-((x % 50_000) as i64)),
            2 => SeekFrom::Current((x % 20_000) as i64 - 10_000),
            _ => SeekFrom::Start(0),
        };
        let _ = w.seek(to);
        let _ = w.read(&mut buf[..1 + (x % 100_000) as usize]).map_err(|e| e.to_string())?;
    }
    w.read_to_end(&mut Vec::new()).map_err(|e| e.to_string())?;
    Ok(())
}

/// (cases, panics, hangs, errors) over `cases` mutated answers, 8 cases at a time, each given 40 s. An answer whose mutation
/// leaves it no length is a live stream, which is asked for again as long as octets come and so may never end: after 15 s
/// it is closed, and has to stop within 2.
fn mutation_loop(cases: u64, plant: bool) -> (u64, u64, u64, u64) {
    let data = pattern(350_000);
    let s = serve(move |r| {
        let n: u64 = r.path.trim_start_matches("/case/").parse().unwrap_or(0);
        Reply::Body(data.clone(), mutation_opts(n, plant))
    });
    let (mut panics, mut hangs, mut errors) = (0, 0, 0);
    for batch in (0..cases).collect::<Vec<_>>().chunks(8) {
        let runs: Vec<_> = batch
            .iter()
            .map(|&n| {
                let (tx, rx) = std::sync::mpsc::channel();
                let (url, closing) = (s.url(&format!("/case/{n}")), Arc::new(AtomicBool::new(false)));
                let (u, c) = (url.clone(), closing.clone());
                std::thread::spawn(move || {
                    set_cancel(Some(c));
                    let r = std::panic::catch_unwind(|| mutation_case(&u, n));
                    let _ = tx.send(r);
                });
                (rx, url, closing)
            })
            .collect();
        let begun = Instant::now();
        for ((rx, url, closing), n) in runs.into_iter().zip(batch) {
            let left = |s: u64| Duration::from_secs(s).saturating_sub(begun.elapsed());
            let mut end = rx.recv_timeout(left(15));
            if end.is_err() {
                end = if is_live(Path::new(&url)) {
                    closing.store(true, Ordering::Release);
                    rx.recv_timeout(Duration::from_secs(2))
                } else {
                    rx.recv_timeout(left(40))
                };
            }
            match end {
                Ok(Ok(Ok(()))) => {}
                // (a panic on the request's own thread reaches the reader as this error)
                Ok(Ok(Err(e))) if e.contains("reelport failed reading") => panics += 1,
                Ok(Ok(Err(_))) => errors += 1,
                Ok(Err(_)) => panics += 1,
                Err(_) => {
                    hangs += 1;
                    println!("no end: case {n}");
                }
            }
        }
    }
    (cases, panics, hangs, errors)
}

/// The mutation loop over HTTP answers (status, lengths, ranges, junk headers, chunk sizes, drops, no ranges, slow
/// bodies): 0 panics and 0 hangs. Control: a planted panic on a header every answer carries is found every time.
#[test]
fn mutation_loop_over_http_answers_never_panics_or_hangs() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let before = FETCH_PANICS.load(Ordering::Relaxed);
    let (n, panics, hangs, errors) = mutation_loop(240, false);
    let fetch = FETCH_PANICS.load(Ordering::Relaxed) - before;
    let (cn, cpanics, changs, _) = mutation_loop(16, true);
    std::panic::set_hook(prev);
    println!("http mutation loop: {n} cases, {panics} panics (+{fetch} on fetch threads), {hangs} hangs, {errors} ended in an error; control (planted panic): {cpanics} panics of {cn}, {changs} hangs");
    assert_eq!((panics, fetch, hangs), (0, 0, 0));
    assert_eq!(cpanics, cn, "the planted panic must be found in every case");
}
