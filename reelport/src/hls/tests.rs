//! HLS against a test server of the test's own on 127.0.0.1 (never another address; a test build of net.rs reaches
//! nothing else) and local playlists, with the fixtures in fixtures/hls (tools/hls_fixtures.py): playlists and
//! refusals, addresses, AES-128 by BCrypt, the same packets as the segments joined (MPEG-TS, fragmented MP4, byte
//! ranges, encrypted), discontinuities, sound, subtitles, a live window, the probe, and the mutation loop over
//! playlists and segments with its planted-panic control.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;

// ---- the test server -------------------------------------------------------------------------------------------------
type Route = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

pub(crate) struct Server {
    pub(crate) port: u16,
    pub(crate) hits: Arc<AtomicU64>,
}

impl Server {
    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

/// A server on 127.0.0.1 (a free port): GET `path` answers `route(path)` (None: 404), with byte ranges.
pub(crate) fn serve(route: impl Fn(&str) -> Option<Vec<u8>> + Send + Sync + 'static) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    assert!(l.local_addr().unwrap().ip().is_loopback());
    let port = l.local_addr().unwrap().port();
    let route: Route = Arc::new(route);
    let hits = Arc::new(AtomicU64::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { continue };
            let (route, h) = (route.clone(), h.clone());
            std::thread::spawn(move || connection(s, &route, &h));
        }
    });
    Server { port, hits }
}

fn connection(s: TcpStream, route: &Route, hits: &AtomicU64) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let mut rd = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    loop {
        let mut first = String::new();
        if rd.read_line(&mut first).unwrap_or(0) == 0 {
            return;
        }
        let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
        let mut range: Option<(u64, Option<u64>)> = None;
        loop {
            let mut l = String::new();
            if rd.read_line(&mut l).unwrap_or(0) == 0 {
                return;
            }
            let l = l.trim_end().to_ascii_lowercase();
            if l.is_empty() {
                break;
            }
            if let Some(v) = l.strip_prefix("range: bytes=") {
                let (a, b) = v.split_once('-').unwrap_or((v, ""));
                range = a.trim().parse().ok().map(|a| (a, b.trim().parse().ok()));
            }
        }
        hits.fetch_add(1, Ordering::Relaxed);
        let head = |code: u32, len: usize, extra: &str| format!("HTTP/1.1 {code} X\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\n{extra}\r\n");
        let ok = match route(&path) {
            None => w.write_all(head(404, 2, "").as_bytes()).is_ok() && w.write_all(b"no").is_ok(),
            Some(data) => {
                let len = data.len() as u64;
                match range {
                    Some((a, b)) if a < len && b.is_none_or(|b| b >= a) => {
                        let e = b.unwrap_or(len - 1).min(len - 1);
                        let body = &data[a as usize..=e as usize];
                        w.write_all(head(206, body.len(), &format!("Content-Range: bytes {a}-{e}/{len}\r\n")).as_bytes()).is_ok() && w.write_all(body).is_ok()
                    }
                    Some(_) => w.write_all(head(416, 0, &format!("Content-Range: bytes */{len}\r\n")).as_bytes()).is_ok(),
                    None => w.write_all(head(200, data.len(), "").as_bytes()).is_ok() && w.write_all(&data).is_ok(),
                }
            }
        };
        if !ok {
            let _ = w.shutdown(Shutdown::Both);
            return;
        }
    }
}

// ---- the fixtures and playlists around them ---------------------------------------------------------------------------
pub(crate) fn fx_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join("hls").join(rel)
}

pub(crate) fn fx(rel: &str) -> Option<Vec<u8>> {
    if rel.contains("..") || rel.contains(':') {
        return None;
    }
    std::fs::read(fx_path(rel)).ok()
}

const KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

const MASTER: &str = "#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-PURETECH-UNKNOWN:A=1,B=\"x,y\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES,URI=\"subs.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=300000,AVERAGE-BANDWIDTH=250000,RESOLUTION=96x64,FRAME-RATE=30,CODECS=\"avc1.64000a,mp4a.40.2\",SUBTITLES=\"subs\"
b/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=64x48,CODECS=\"avc1.64000a,mp4a.40.2\",SUBTITLES=\"subs\"
a/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=60000,CODECS=\"mp4a.40.2\"
a/index.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=10000,URI=\"a/iframes.m3u8\"
";

const SUBS: &str = "#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:1.5,
s0.vtt
#EXTINF:1.5,
s1.vtt
#EXT-X-ENDLIST
";

const DISC: &str = "#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:1
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:1.0,
a/seg0.ts
#EXTINF:1.0,
a/seg1.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
b/seg0.ts
#EXTINF:1.0,
b/seg1.ts
#EXT-X-ENDLIST
";

fn seg(dir: &str, i: usize) -> Vec<u8> {
    fx(&format!("{dir}/seg{i}.ts")).unwrap()
}

/// The 90 kHz program start of a TS segment (the time line's zero when it is the first).
fn origin_90k(data: &[u8]) -> i64 {
    let data = Arc::new(data.to_vec());
    let (_, _, _, origin, _) = open_video_segment(&data, None).unwrap();
    (origin as i128 * 90_000 / 1_000_000_000) as i64
}

/// The extra files the tests serve beside the fixtures: a master, subtitles, a discontinuity, byte ranges of one file,
/// segments encrypted with their sequence numbers as IV, a wrong key.
fn extras() -> HashMap<String, Vec<u8>> {
    let mut x: HashMap<String, Vec<u8>> = HashMap::new();
    x.insert("master.m3u8".into(), MASTER.into());
    x.insert("subs.m3u8".into(), SUBS.into());
    let o = origin_90k(&seg("b", 0));
    // s0: cue time 0.5 s is stream time MPEGTS (the start); s1: LOCAL 0 is a second after the start
    x.insert("s0.vtt".into(), format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{o},LOCAL:00:00:00.000\n\n00:00:00.500 --> 00:00:01.000\nfirst\n").into());
    x.insert("s1.vtt".into(), format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{},LOCAL:00:00:00.000\n\n00:00:00.700 --> 00:00:01.200\nsecond\n", o + 90_000).into());
    x.insert("disc.m3u8".into(), DISC.into());
    let parts: Vec<Vec<u8>> = (0..3).map(|i| seg("a", i)).collect();
    x.insert("all.ts".into(), parts.concat());
    x.insert(
        "range.m3u8".into(),
        format!(
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:1.0,\n#EXT-X-BYTERANGE:{}@0\nall.ts\n#EXTINF:1.0,\n#EXT-X-BYTERANGE:{}\nall.ts\n#EXTINF:1.0,\n#EXT-X-BYTERANGE:{}\nall.ts\n#EXT-X-ENDLIST\n",
            parts[0].len(),
            parts[1].len(),
            parts[2].len()
        )
        .into(),
    );
    // IV from the media sequence number (no IV attribute): segments 7, 8, 9
    let mut m = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=AES-128,URI=\"../e/key.bin\"\n");
    for (i, p) in parts.iter().enumerate() {
        let msn = 7 + i as u64;
        let mut iv = [0u8; 16];
        iv[8..].copy_from_slice(&msn.to_be_bytes());
        x.insert(format!("m/seg{msn}.ts"), aes::encrypt(&KEY, &iv, p, true));
        m += &format!("#EXTINF:1.0,\nseg{msn}.ts\n");
    }
    x.insert("m/index.m3u8".into(), (m + "#EXT-X-ENDLIST\n").into());
    // e's segments with a wrong key
    x.insert("w/key.bin".into(), vec![0x55; 16]);
    let e = String::from_utf8(fx("e/index.m3u8").unwrap()).unwrap();
    x.insert("w/index.m3u8".into(), e.replace("seg", "../e/seg").into());
    x
}

/// Fixtures and extras by path ("/a/seg0.ts").
fn fixtures_server() -> Server {
    let x = extras();
    serve(move |p| {
        let p = p.split('?').next().unwrap_or("").trim_start_matches('/');
        x.get(p).cloned().or_else(|| fx(p))
    })
}

// ---- packets --------------------------------------------------------------------------------------------------------
pub(crate) fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// (time ns, keyframe, the data's hash)
pub(crate) type Pk = (i64, bool, u64);

/// Every video packet of an HLS address or playlist, readers after boundaries included; and the boundaries' times.
pub(crate) fn hls_packets(loc: &str, choice: Option<u64>) -> Result<(Vec<Pk>, Vec<f64>)> {
    let (mut v, _) = Video::open(Path::new(loc), choice)?;
    let (mut out, mut splits, mut buf) = (Vec::new(), Vec::new(), Vec::new());
    while out.len() < 10_000 {
        buf.clear();
        match v.next(&mut buf)? {
            Some(p) => out.push((p.pts, p.key, fnv(&buf))),
            None => match v.split()? {
                Some((nv, _, start)) => {
                    v = nv;
                    splits.push(start);
                }
                None => break,
            },
        }
    }
    Ok((out, splits))
}

/// Every video packet of a whole file (MPEG-TS, or fragmented MP4 from its start).
pub(crate) fn file_packets(data: Vec<u8>) -> Vec<Pk> {
    let mut cur = Cursor::new(data);
    let mp4 = matches!(&cur.get_ref()[4..8], b"ftyp" | b"moov");
    let (mut dm, _) = if mp4 { Demuxer::from_movie(crate::mp4::read(&mut cur).unwrap(), None).unwrap() } else { Demuxer::open_choice(&mut cur, None).unwrap() };
    let (mut out, mut buf) = (Vec::new(), Vec::new());
    loop {
        buf.clear();
        let Some(p) = dm.next(&mut cur, &mut buf).unwrap() else { break };
        out.push((p.pts, p.key, fnv(&buf)));
    }
    out
}

/// The same packets in the same order, their times apart by one constant (each reader has its own zero) to 1 µs.
pub(crate) fn same_packets(a: &[Pk], b: &[Pk]) -> bool {
    !a.is_empty() && a.len() == b.len() && {
        let d = a[0].0 - b[0].0;
        a.iter().zip(b).all(|(x, y)| x.1 == y.1 && x.2 == y.2 && (x.0 - y.0 - d).abs() <= 1000)
    }
}

// ---- playlists, addresses, AES ------------------------------------------------------------------------------------------
#[test]
fn playlists_read_every_tag_the_set_uses_and_skip_unknown_ones() {
    let base = "http://127.0.0.1:9/x/master.m3u8";
    let Playlist::Master(m) = parse(MASTER, base).unwrap() else { panic!("not a master") };
    assert_eq!(m.variants.len(), 3);
    assert_eq!(m.variants[0].uri, "http://127.0.0.1:9/x/b/index.m3u8");
    assert_eq!((m.variants[0].bandwidth, m.variants[0].average, m.variants[0].resolution, m.variants[0].frame_rate), (300_000, Some(250_000), Some((96, 64)), Some(30.0)));
    assert_eq!(m.variants[0].subtitles.as_deref(), Some("subs"));
    assert!(m.variants[2].sound_only() && !m.variants[1].sound_only());
    assert_eq!(m.variants[0].label(), "96x64, 0.30 Mbit/s");
    assert_eq!(m.variants[2].label(), "sound only, 0.06 Mbit/s");
    assert_eq!(Variant::default().label(), "");
    assert_eq!(m.renditions.len(), 1);
    let r = &m.renditions[0];
    assert_eq!((r.kind, r.group.as_str(), r.language.as_str(), r.default, r.uri.as_deref()), (Kind::Subtitles, "subs", "en", true, Some("http://127.0.0.1:9/x/subs.m3u8")));

    let media = "#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-DISCONTINUITY-SEQUENCE:3
#EXT-X-SOMETHING-NEW:YES
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV=0x0102
#EXTINF:3.9,title
#EXT-X-BYTERANGE:1000@720
all.mp4
#EXTINF:4,
#EXT-X-BYTERANGE:500
all.mp4
#EXT-X-DISCONTINUITY
#EXT-X-KEY:METHOD=NONE
#EXT-X-GAP
#EXTINF:2.5,
../other/c.mp4?t=1
#EXT-X-ENDLIST
";
    let Playlist::Media(p) = parse(media, "http://127.0.0.1:9/x/v/index.m3u8").unwrap() else { panic!("not media") };
    assert_eq!((p.target, p.first_msn, p.ended, p.live()), (4.0, 100, true, false));
    assert_eq!(p.segments.len(), 3);
    let s = &p.segments;
    assert_eq!((s[0].msn, s[0].duration, s[0].range, s[0].disc), (100, 3.9, Some((720, 1000)), 3));
    assert_eq!(s[1].range, Some((1720, 500)), "a range without an offset follows the last one of the file");
    assert_eq!(s[0].map.as_ref().map(|m| (m.uri.as_str(), m.range)), Some(("http://127.0.0.1:9/x/v/init.mp4", Some((0, 720)))));
    let k = s[0].key.as_ref().unwrap();
    assert_eq!(k.uri, "http://127.0.0.1:9/x/v/k.bin");
    assert_eq!(k.iv.unwrap()[14..], [1, 2]);
    assert_eq!((s[2].msn, s[2].disc, s[2].key.is_none(), s[2].gap), (102, 4, true, true));
    assert_eq!(s[2].uri, "http://127.0.0.1:9/x/other/c.mp4?t=1");
    assert!(!s[1].gap);
    // live: no ENDLIST, no VOD type; the start is 3 target durations from the end
    let live = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:50\n".to_string() + &"#EXTINF:2.0,\ns.ts\n".repeat(8);
    let Playlist::Media(l) = parse(&live, "http://127.0.0.1:9/l.m3u8").unwrap() else { panic!() };
    assert!(l.live());
    assert_eq!((l.first_msn, l.last_msn(), l.live_start()), (50, Some(57), 55));
    // a URI line without EXTINF is not a segment; comments are skipped
    let Playlist::Media(c) = parse("#EXTM3U\n#EXT-X-TARGETDURATION:1\n# a comment\nloose.ts\n#EXTINF:1,\na.ts\n", "http://127.0.0.1:9/c.m3u8").unwrap() else { panic!() };
    assert_eq!(c.segments.len(), 1);
}

#[test]
fn drm_and_sample_aes_are_refused_by_name() {
    let with = |key: &str| format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n{key}\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n");
    let cases = [
        ("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"", "SAMPLE-AES"),
        ("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"k\"", "SAMPLE-AES-CTR"),
        ("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"", "FairPlay"),
        ("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:x\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"", "Widevine"),
        ("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:x\",KEYFORMAT=\"com.microsoft.playready\"", "PlayReady"),
        ("#EXT-X-KEY:METHOD=AES-256,URI=\"k\"", "AES-256"),
    ];
    for (key, name) in cases {
        let e = parse(&with(key), "http://127.0.0.1:9/p.m3u8").unwrap_err();
        assert!(e.contains(name), "{key}: {e}");
    }
    let session_key = "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
    assert!(parse(session_key, "http://127.0.0.1:9/p.m3u8").unwrap_err().contains("FairPlay"));
    assert!(parse("#EXTM3U\n#EXT-X-I-FRAMES-ONLY\n#EXT-X-TARGETDURATION:1\n", "http://127.0.0.1:9/p.m3u8").unwrap_err().contains("I-frame"));
    assert!(parse("a.ts\n", "http://127.0.0.1:9/p.m3u8").unwrap_err().contains("#EXTM3U"));
    assert!(parse("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n#EXTINF:1,\na.ts\n", "http://127.0.0.1:9/p.m3u8").unwrap_err().contains("mixes"));
    // control: the same playlist with AES-128 reads
    assert!(parse(&with("#EXT-X-KEY:METHOD=AES-128,URI=\"k\""), "http://127.0.0.1:9/p.m3u8").is_ok());
}

#[test]
fn addresses_join_and_stay_on_the_web() {
    let b = "http://127.0.0.1:9/a/b/list.m3u8?token=1";
    assert_eq!(join(b, "s.ts").unwrap(), "http://127.0.0.1:9/a/b/s.ts");
    assert_eq!(join(b, "../c/./s.ts").unwrap(), "http://127.0.0.1:9/a/c/s.ts");
    assert_eq!(join(b, "../../../../s.ts").unwrap(), "http://127.0.0.1:9/s.ts");
    assert_eq!(join(b, "/r/s.ts").unwrap(), "http://127.0.0.1:9/r/s.ts");
    assert_eq!(join(b, "https://127.0.0.1:10/x.ts").unwrap(), "https://127.0.0.1:10/x.ts");
    for bad in ["file:///c:/windows/win.ini", "ftp://h/x.ts", "skd://key", ""] {
        assert!(join(b, bad).is_err(), "{bad}");
    }
    let local = if cfg!(windows) { r"C:\v\hls\list.m3u8" } else { "/v/hls/list.m3u8" };
    let (beside, above) = if cfg!(windows) { (r"C:\v\hls\a\s.ts", r"C:\v\x\s.ts") } else { ("/v/hls/a/s.ts", "/v/x/s.ts") };
    assert_eq!(join(local, "a/s.ts").unwrap(), beside);
    assert_eq!(join(local, r"a\s.ts").unwrap(), beside);
    assert_eq!(join(local, "../x/s.ts?q").unwrap(), above);
    assert!(join(local, "ftp://h/x.ts").is_err());
    // what counts as HLS: an address ending in .m3u8, a local file with HLS tags, not a plain list
    assert!(is_hls(Path::new("http://127.0.0.1:9/a.m3u8?x=1")));
    assert!(!is_hls(Path::new("http://127.0.0.1:9/a.mp4")));
    assert!(is_hls(&fx_path("a/index.m3u8")));
    let dir = std::env::temp_dir().join("m13").join("cargo-hls");
    std::fs::create_dir_all(&dir).unwrap();
    let plain = dir.join("plain.m3u8");
    std::fs::write(&plain, "#EXTM3U\n#EXTINF:10,A song\nsong.mp3\n").unwrap();
    assert!(!is_hls(&plain));
}

#[test]
fn aes_128_cbc_by_bcrypt_matches_nist_and_round_trips() {
    // NIST SP 800-38A F.2.2 (CBC-AES128.Decrypt), the first two blocks
    let h = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
    let key: [u8; 16] = h("2b7e151628aed2a6abf7158809cf4f3c").try_into().unwrap();
    let iv: [u8; 16] = h("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
    let ct = h("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2");
    let pt = h("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
    assert_eq!(aes::decrypt(&key, &iv, &ct, false).unwrap(), pt);
    assert_eq!(aes::encrypt(&key, &iv, &pt, false), ct);
    // PKCS #7 round trips, every length around the block size
    for n in 0..50usize {
        let data: Vec<u8> = (0..n).map(|i| (i * 7 + n) as u8).collect();
        let enc = aes::encrypt(&KEY, &iv, &data, true);
        assert_eq!(enc.len(), (n / 16 + 1) * 16);
        assert_eq!(aes::decrypt_cbc(&KEY, &iv, &enc).unwrap(), data, "{n}");
        // a wrong key: an error (padding) or other octets, never the clear ones
        let mut wrong = KEY;
        wrong[0] ^= 1;
        assert_ne!(aes::decrypt_cbc(&wrong, &iv, &enc).ok(), Some(data));
    }
    assert!(aes::decrypt_cbc(&KEY, &iv, &[0u8; 15]).is_err());
    assert!(aes::decrypt_cbc(&KEY, &iv, &[]).is_err());
}

#[test]
fn bandwidth_picks_the_best_variant_that_fits() {
    let Playlist::Master(m) = parse(MASTER, "http://127.0.0.1:9/m.m3u8").unwrap() else { panic!() };
    // 300 kbit/s needs 375 kbit/s (SAFETY 0.8); the sound-only variant is never picked while pictures exist
    assert_eq!(choose(&m.variants, 400_000.0), 0);
    assert_eq!(choose(&m.variants, 300_000.0), 1);
    assert_eq!(choose(&m.variants, 10_000.0), 1, "below every variant: the lowest with pictures");
    let mut e = Estimate::default();
    e.add(1e9);
    e.add(1e9);
    e.add(4e6);
    assert_eq!(e.bps(), Some(4e6), "a drop counts at once");
    e.add(1e9);
    let up = e.bps().unwrap();
    assert!(up > 4e6 && up < 2e8, "a rise comes in slowly: {up}");
}

// ---- playing -----------------------------------------------------------------------------------------------------------
#[test]
fn vod_gives_the_packets_of_its_segments_joined() {
    let s = fixtures_server();
    let joined = file_packets((0..3).map(|i| seg("a", i)).collect::<Vec<_>>().concat());
    assert_eq!(joined.len(), 90);
    let (web, splits) = hls_packets(&s.url("/a/index.m3u8"), None).unwrap();
    assert!(splits.is_empty());
    assert!(same_packets(&web, &joined), "{} vs {}", web.len(), joined.len());
    // a local playlist, the same
    let (local, _) = hls_packets(&fx_path("a/index.m3u8").to_string_lossy(), None).unwrap();
    assert!(same_packets(&local, &joined));
    // the master with variant 2 pinned (a/), the same; variant 1 (b/) is another picture: the control
    let (pinned, _) = hls_packets(&s.url("/master.m3u8"), Some(2)).unwrap();
    assert!(same_packets(&pinned, &joined));
    let (other, _) = hls_packets(&s.url("/master.m3u8"), Some(1)).unwrap();
    assert_eq!(other.len(), 90);
    assert!(!same_packets(&other, &joined));
    // byte ranges of one file, the same
    let (ranged, _) = hls_packets(&s.url("/range.m3u8"), None).unwrap();
    assert!(same_packets(&ranged, &joined));
    // the time line starts at the first segment's program start: the first frame at most a frame in
    assert!((0..34_000_000).contains(&web[0].0), "{}", web[0].0);
}

#[test]
fn seeking_lands_on_the_keyframe_of_the_right_segment() {
    let s = fixtures_server();
    let (mut v, _) = Video::open(Path::new(&s.url("/a/index.m3u8")), None).unwrap();
    let mut buf = Vec::new();
    // frames every 1/30 s from 0.0213 (each segment starts with its sound, its first picture 21 ms later),
    // keyframes at each segment's first
    let (first, fr) = (0.021_333, 1.0 / 30.0);
    for want in [2.5, 0.2, 1.0, 2.0, 0.0, 1.03, 1.01] {
        let key = v.seek(want).unwrap();
        let p = v.next(&mut buf).unwrap().unwrap();
        assert!(p.key, "{want}");
        assert!((p.pts - (key * 1e9).round() as i64).abs() <= 1000, "{} {key}", p.pts);
        // the keyframe of the frame on show at `want` (the first from half a frame before it): at 1.0 and 2.0
        // that is the last frame of the segment before, at 1.03 the segment's own first
        let on_show = first + ((want - fr / 2.0 - first) / fr).ceil().max(0.0) * fr;
        let seg = (on_show - first + 1e-6).floor().clamp(0.0, 2.0);
        assert!((key - (seg + first)).abs() < 0.005, "seek {want} -> {key}, want the keyframe at {}", seg + first);
    }
    assert!((v.duration() - 3.0).abs() < 1e-9);
}

#[test]
fn aes_128_segments_give_the_clear_packets() {
    let s = fixtures_server();
    let clear = hls_packets(&s.url("/a/index.m3u8"), None).unwrap().0;
    // the IV in the playlist (FFmpeg's encryption)
    let (enc, _) = hls_packets(&s.url("/e/index.m3u8"), None).unwrap();
    assert!(same_packets(&enc, &clear));
    // the IV from each segment's sequence number
    let (msn, _) = hls_packets(&s.url("/m/index.m3u8"), None).unwrap();
    assert!(same_packets(&msn, &clear));
    // control: a wrong key is an error, never the clear pictures
    match hls_packets(&s.url("/w/index.m3u8"), None) {
        Err(e) => assert!(e.contains("AES") || e.contains("decrypt"), "{e}"),
        Ok((p, _)) => assert!(!same_packets(&p, &clear)),
    }
}

#[test]
fn fragmented_mp4_segments_give_the_packets_of_the_file_joined() {
    let s = fixtures_server();
    let mut whole = fx("f/init.mp4").unwrap();
    for i in 0..3 {
        whole.extend(fx(&format!("f/seg{i}.m4s")).unwrap());
    }
    let joined = file_packets(whole);
    assert_eq!(joined.len(), 90);
    let (web, _) = hls_packets(&s.url("/f/index.m3u8"), None).unwrap();
    assert!(same_packets(&web, &joined), "{} vs {}", web.len(), joined.len());
    assert_eq!(web.iter().filter(|p| p.1).count(), 3);
}

/// Which reader is first, the pictures' or the sound's, is a race: the list's times are the same either way.
#[test]
fn the_time_line_is_the_same_when_the_sound_is_read_first() {
    // the first segment's sound starts half a second after its pictures
    let x = extras();
    let s = serve(move |p| {
        let p = p.trim_start_matches('/');
        let whole = x.get(p).cloned().or_else(|| fx(p))?;
        if p != "a/seg0.ts" {
            return Some(whole);
        }
        let sound = |p: &[u8]| (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]) == 0x101;
        let packets: Vec<&[u8]> = whole.chunks(188).collect();
        let half = packets.iter().filter(|p| sound(p)).count() / 2;
        let mut n = 0;
        Some(packets.into_iter().filter(|p| { n += usize::from(sound(p)); !sound(p) || n > half }).flatten().copied().collect())
    });
    let url = s.url("/disc.m3u8");
    let mut sound = Sound::open(Path::new(&url), None).unwrap();
    let first = sound.next().unwrap().unwrap().0;
    assert!(first > 48_000 / 3, "{first}");
    let (_, splits) = hls_packets(&url, None).unwrap();
    drop(sound);
    assert!(splits.len() == 1 && (splits[0] - 2.0).abs() < 1e-6, "{splits:?}");
    // a live transport stream: a segment's sound may be from long before its pictures (it is in the segment it ends in)
    for sound_first in [true, false] {
        let (url, _, stop, sender) = crate::tslive::tests::send_udp(crate::tslive::tests::fixture());
        let path = Path::new(&url);
        let (mut sound, video) = if sound_first {
            let sound = Sound::open(path, None).unwrap();
            (sound, Video::open(path, None).unwrap().0)
        } else {
            let video = Video::open(path, None).unwrap().0;
            (Sound::open(path, None).unwrap(), video)
        };
        // each segment is where its own pictures' time stamps put it; the film (6 s) is sent over and over, so those of
        // another round are whole films away from the round the pictures were opened in (on Linux it is soon the second)
        let off = |sound: &Sound| -> Vec<f64> {
            let (feed, st) = (sound.session.ts.as_ref().unwrap(), sound.session.lock());
            let times = &st.lists[&video.session.variants[0].uri].times;
            times.iter().filter_map(|(&msn, t)| Some(video.run.place(feed.base(msn)?) - t)).map(|d| d - (d / 6.0).round() * 6.0).collect()
        };
        // the sound is read on until two segments of its list are still held
        let since = std::time::Instant::now();
        while off(&sound).len() < 2 && since.elapsed().as_secs() < 20 {
            sound.next().unwrap();
        }
        let off = off(&sound);
        stop.store(true, Ordering::Release);
        sender.join().unwrap();
        assert!(off.len() > 1 && off.iter().all(|d| d.abs() < 1e-3), "the sound first: {sound_first}, {off:?}");
    }
}

#[test]
fn a_discontinuity_continues_the_time_line_with_a_new_reader() {
    let s = fixtures_server();
    let (p, splits) = hls_packets(&s.url("/disc.m3u8"), None).unwrap();
    assert_eq!(p.len(), 120, "two segments of a/ and two of b/, 30 frames each");
    assert_eq!(splits.len(), 1);
    assert!((splits[0] - 2.0).abs() < 1e-6, "the run after the discontinuity starts where the list puts it: {}", splits[0]);
    // the frames after it are b/'s from its start, placed from 2 s on
    let b = file_packets((0..2).map(|i| seg("b", i)).collect::<Vec<_>>().concat());
    assert!(same_packets(&p[60..], &b), "{} {}", p.len() - 60, b.len());
    let a = file_packets((0..2).map(|i| seg("a", i)).collect::<Vec<_>>().concat());
    assert!(same_packets(&p[..60], &a));
    let first_after = p[60..].iter().map(|x| x.0).min().unwrap();
    let first = p[..60].iter().map(|x| x.0).min().unwrap();
    assert!((first_after - first - 2_000_000_000).abs() < 1_000_000, "{first} {first_after}");
}

#[test]
fn sound_comes_from_the_segments_on_the_time_line() {
    let s = fixtures_server();
    let frames = |url: &str| -> Vec<(i64, u64)> {
        let mut snd = Sound::open(Path::new(url), None).unwrap();
        let mut out = Vec::new();
        while let Some((pos, data)) = snd.next().unwrap() {
            out.push((pos, fnv(&data)));
        }
        out
    };
    let clear = frames(&s.url("/a/index.m3u8"));
    // 3 s at 48 kHz in frames of 1024 samples
    assert!((139..=143).contains(&clear.len()), "{}", clear.len());
    assert!(clear.windows(2).all(|w| (w[1].0 - w[0].0 - 1024).abs() <= 1), "positions follow on");
    assert_eq!(frames(&s.url("/e/index.m3u8")), clear);
    let mut snd = Sound::open(Path::new(&s.url("/a/index.m3u8")), None).unwrap();
    snd.seek(2.0, 0).unwrap();
    let (pos, _) = snd.next().unwrap().unwrap();
    assert!((pos - 96_000).abs() <= 2048, "{pos}");
}

#[test]
fn subtitles_are_placed_by_their_timestamp_map() {
    let s = fixtures_server();
    let url = s.url("/master.m3u8");
    let (_v, _) = Video::open(Path::new(&url), None).unwrap();
    let t = subtitle_track(Path::new(&url), 201).unwrap();
    let got: Vec<(i64, &str)> = t.cues.iter().map(|c| (c.start_ms.round() as i64, c.text.as_str())).collect();
    // s0's map: MPEGTS is the start (0.5 s stays 0.5 s); s1's: a second later (0.7 s is 1.7 s)
    assert_eq!(got, vec![(500, "first"), (1700, "second")]);
    assert!(subtitle_track(Path::new(&url), 202).is_err());
}

#[test]
fn the_probe_lists_variants_sound_and_subtitles() {
    use crate::media::Kind as K;
    let s = fixtures_server();
    let m = probe(Path::new(&s.url("/master.m3u8"))).unwrap();
    assert_eq!(m.container, "HLS");
    assert!((m.duration - 3.0).abs() < 1e-9);
    let ids = |k: K| m.tracks.iter().filter(|t| t.kind == k).map(|t| t.id).collect::<Vec<_>>();
    assert_eq!(ids(K::Video), vec![1, 2]);
    assert_eq!(ids(K::Subtitle), vec![201]);
    assert!(!ids(K::Sound).is_empty());
    let v1 = m.tracks.iter().find(|t| t.kind == K::Video && t.id == 1).unwrap();
    assert!(v1.playable && v1.codec == "H.264" && (v1.width, v1.height) == (96, 64), "{v1:?}");
    // a wrong key: the open's own reason, no FFmpeg hint (FFmpeg is never asked about HLS)
    let w = crate::ffmpeg::probe_media(Path::new(&s.url("/w/index.m3u8"))).unwrap();
    let v = w.tracks.iter().find(|t| t.kind == K::Video).unwrap();
    assert!(!v.playable && v.why.contains("AES") && !v.why.contains("FFmpeg"), "{}", v.why);
    assert!(!sound_only(Path::new(&s.url("/a/index.m3u8"))));
}

/// A live stream on the clock: a/'s three segments over and over (a discontinuity at each loop), a window of 6, one
/// more segment a second.
fn live_server() -> Server {
    let t0 = Instant::now();
    serve(move |p| {
        let p = p.trim_start_matches('/');
        if p == "live.m3u8" {
            let out = 6 + t0.elapsed().as_secs();
            let first = out - 6;
            let mut s = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-DISCONTINUITY-SEQUENCE:{}\n", first / 3);
            for k in first..out {
                if k > first && k % 3 == 0 {
                    s += "#EXT-X-DISCONTINUITY\n";
                }
                s += &format!("#EXTINF:1.000000,\na/seg{}.ts\n", k % 3);
            }
            return Some(s.into_bytes());
        }
        fx(p)
    })
}

#[test]
fn live_starts_near_the_edge_reloads_and_keeps_to_the_window() {
    let s = live_server();
    let url = s.url("/live.m3u8");
    let (mut v, _) = Video::open(Path::new(&url), None).unwrap();
    let (ws, we) = v.live_window().unwrap();
    assert!((we - ws - 6.0).abs() < 0.01, "{ws} {we}");
    let mut buf = Vec::new();
    let first = v.next(&mut buf).unwrap().unwrap();
    let start = first.pts as f64 / 1e9;
    // 3 target durations from the end (a frame's slack)
    assert!((we - start - 3.0).abs() < 0.05, "starts {start}, the edge {we}");
    // play on past the first window's end: the list is reloaded and the reader waits for new segments
    let t0 = Instant::now();
    let mut last = start;
    let mut splits = 0;
    while last < we + 1.5 && t0.elapsed() < Duration::from_secs(10) {
        match v.next(&mut buf).unwrap() {
            Some(p) => last = last.max(p.pts as f64 / 1e9),
            None => {
                let (nv, _, at) = v.split().unwrap().expect("a live stream goes on after a discontinuity");
                assert!(at > last - 1.0, "the run after the loop goes on from {last}: {at}");
                v = nv;
                splits += 1;
            }
        }
    }
    assert!(last >= we + 1.5, "reached {last}, the first window ended at {we}");
    assert!(splits >= 1, "the stream loops a/ behind a discontinuity");
    // no seeking past the window, nor before it
    let (ws2, we2) = v.live_window().unwrap();
    assert!(ws2 > ws, "the window slid: {ws} -> {ws2}");
    let far = v.seek(1e6).unwrap();
    assert!(far <= we2 + 1.05 && far >= we2 - 1.1, "{far} in ({ws2}, {we2})");
    let early = v.seek(-50.0).unwrap();
    assert!(early >= ws2 - 0.05 && early < ws2 + 2.0, "{early} in ({ws2}, {we2})");
    let st = counters(Path::new(&url)).unwrap();
    assert!(st.segments >= 4, "{}", st.segments);
}

// ---- the mutation loop ----------------------------------------------------------------------------------------------------
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Where a case starts: plain TS, a master, AES-128 (IV given, IV from the sequence number), fMP4, byte ranges, a
/// discontinuity.
const ENTRIES: [&str; 7] = ["a/index.m3u8", "master.m3u8", "e/index.m3u8", "m/index.m3u8", "f/index.m3u8", "range.m3u8", "disc.m3u8"];

const TAGS: [&str; 24] = [
    "#EXT-X-ENDLIST",
    "#EXT-X-DISCONTINUITY",
    "#EXT-X-GAP",
    "#EXT-X-KEY:METHOD=AES-128,URI=\"e/key.bin\"",
    "#EXT-X-KEY:METHOD=AES-128,URI=\"a/seg0.ts\",IV=0x1",
    "#EXT-X-KEY:METHOD=NONE",
    "#EXT-X-KEY:METHOD=AES-128,URI=\"nokey.bin\",IV=0xZZ",
    "#EXT-X-MAP:URI=\"f/init.mp4\"",
    "#EXT-X-MAP:URI=\"a/seg0.ts\",BYTERANGE=\"99999999@0\"",
    "#EXT-X-BYTERANGE:100@5",
    "#EXT-X-BYTERANGE:99999999999",
    "#EXT-X-MEDIA-SEQUENCE:18446744073709551615",
    "#EXT-X-TARGETDURATION:0",
    "#EXTINF:0,",
    "#EXTINF:-1,",
    "#EXTINF:1e308,",
    "#EXT-X-STREAM-INF:BANDWIDTH=1",
    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"g\",NAME=\"x\",DEFAULT=YES,URI=\"a/index.m3u8\"",
    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",URI=\"a/seg1.ts\"",
    "#EXT-X-DISCONTINUITY-SEQUENCE:5",
    "#EXT-X-PLAYLIST-TYPE:EVENT",
    "a/seg1.ts",
    "../../../x.ts",
    "file:///c:/windows/win.ini",
];

const NUMBERS: [&str; 10] = ["0", "1", "-1", "18446744073709551615", "99999999999", "0.0001", "nan", "1e308", "", "abc"];

/// Changes a playlist: lines dropped, doubled, swapped, cut or with an octet changed; numbers swapped for odd ones;
/// tags put in; the end taken away (live). Never a line that could lead off 127.0.0.1 ("//" goes, but for the
/// file: address, which a web playlist refuses).
fn mutate_playlist(text: &str, rng: &mut Rng) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    for _ in 0..1 + rng.below(4) {
        let n = lines.len();
        let i = rng.below(n.max(1));
        match rng.below(9) {
            0 if n > 0 => {
                lines.remove(i);
            }
            1 if n > 0 => {
                let l = lines[i].clone();
                lines.insert(i, l);
            }
            2 if n > 1 => {
                let j = rng.below(n);
                lines.swap(i, j);
            }
            3 if n > 0 => {
                let l = lines[i].clone();
                let b = l.as_bytes();
                let mut runs = Vec::new();
                let mut j = 0;
                while j < b.len() {
                    if b[j].is_ascii_digit() {
                        let s = j;
                        while j < b.len() && b[j].is_ascii_digit() {
                            j += 1;
                        }
                        runs.push((s, j));
                    } else {
                        j += 1;
                    }
                }
                if !runs.is_empty() {
                    let (a, e) = runs[rng.below(runs.len())];
                    lines[i] = format!("{}{}{}", &l[..a], NUMBERS[rng.below(NUMBERS.len())], &l[e..]);
                }
            }
            4 => {
                let at = rng.below(n + 1);
                lines.insert(at, TAGS[rng.below(TAGS.len())].to_string());
            }
            5 => lines.retain(|l| l != "#EXT-X-ENDLIST" && l != "#EXT-X-PLAYLIST-TYPE:VOD"),
            6 if n > 0 => {
                let l = lines[i].clone();
                let cuts: Vec<usize> = (0..=l.len()).filter(|&c| l.is_char_boundary(c)).collect();
                lines[i] = l[..cuts[rng.below(cuts.len())]].to_string();
            }
            7 if n > 0 && !lines[i].is_empty() => {
                let mut b = lines[i].clone().into_bytes();
                let at = rng.below(b.len());
                b[at] = 0x20 + rng.below(0x5f) as u8;
                lines[i] = String::from_utf8_lossy(&b).into_owned();
            }
            _ => {
                if n > 0 {
                    let keep = rng.below(n) + 1;
                    lines.truncate(keep);
                }
            }
        }
    }
    lines.into_iter().map(|l| if l.contains("//") && !l.starts_with("file:///") { "#X".to_string() } else { l }).collect::<Vec<_>>().join("\n")
}

/// A damaged segment or key: gone (404), cut, octets changed, zeroed, another segment's octets, or as it is.
fn damage(data: Vec<u8>, rng: &mut Rng) -> Option<Vec<u8>> {
    let mut d = data;
    match rng.below(7) {
        0 => return None,
        1 => {
            let keep = rng.below(d.len() + 1);
            d.truncate(keep);
        }
        2 => {
            for _ in 0..1 + rng.below(20) {
                if !d.is_empty() {
                    let at = rng.below(d.len());
                    d[at] = rng.next() as u8;
                }
            }
        }
        3 if !d.is_empty() => {
            let at = rng.below(d.len());
            let n = rng.below(4000).min(d.len() - at);
            d[at..at + n].fill(0);
        }
        4 => return fx("b/seg1.ts"),
        _ => {}
    }
    Some(d)
}

/// The answer to "/c/<case>/<file>" (mutated) or "/p/<case>/<file>" (the control: as it is, the entry playlist
/// carrying the planted panic's tag).
fn mutation_route(path: &str, x: &HashMap<String, Vec<u8>>) -> Option<Vec<u8>> {
    let path = path.split('?').next().unwrap_or("");
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let (mode, n, file) = (parts.next()?, parts.next()?.parse::<u64>().ok()?, parts.next()?);
    let base = x.get(file).cloned().or_else(|| fx(file))?;
    let entry = ENTRIES[(n % ENTRIES.len() as u64) as usize];
    if mode == "p" {
        if file == entry {
            let mut b = base;
            b.extend_from_slice(b"\n#EXT-X-PLANTED-PANIC\n");
            return Some(b);
        }
        return Some(base);
    }
    let mut rng = Rng((n.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ fnv(file.as_bytes())) | 1);
    if file.ends_with(".m3u8") {
        // the entry always; the others in a third of the cases
        if file == entry || rng.below(3) == 0 {
            return Some(mutate_playlist(&String::from_utf8_lossy(&base), &mut rng).into_bytes());
        }
        return Some(base);
    }
    // segments, keys and subtitles in a third of the cases, then half of them
    if n % 3 == 0 && rng.below(2) == 0 {
        return damage(base, &mut rng);
    }
    Some(base)
}

/// One case: probe, play the video on (readers after boundaries too), seek, play on; the sound; the subtitles. Ok or
/// an error, never a panic.
pub(crate) fn mutation_case(url: &str, seed: u64) -> std::result::Result<(), String> {
    let path = Path::new(url);
    let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let _ = probe(path);
    if let Ok((mut v, _)) = Video::open(path, None) {
        let mut buf = Vec::new();
        let (mut n, mut seeked) = (0, false);
        while n < 400 {
            match v.next(&mut buf)? {
                Some(_) => n += 1,
                None => match v.split()? {
                    Some((nv, _, _)) => v = nv,
                    None => break,
                },
            }
            if n >= 40 && !seeked {
                seeked = true;
                v.seek(rng.below(8000) as f64 / 1000.0 - 1.0)?;
            }
        }
        let _ = (v.duration(), v.live_window(), v.describe());
    }
    if let Ok(mut s) = Sound::open(path, None) {
        for _ in 0..200 {
            if s.next()?.is_none() {
                break;
            }
        }
        s.seek(1.5, 0)?;
        let _ = s.next()?;
    }
    let _ = subtitle_track(path, 201);
    let _ = sound_only(path);
    let _ = stats_json(path, 0.0);
    Ok(())
}

/// The HLS and DASH mutation loops take turns (each counts the fetch threads' panics).
pub(crate) static LOOP_TURN: Mutex<()> = Mutex::new(());

thread_local! {
    static QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
static HOOK: std::sync::Once = std::sync::Once::new();

/// Panics on this thread print nothing from now on (a mutation case's, caught and counted); other threads' print as
/// before, so another test's failure is still told.
pub(crate) fn quiet_panics() {
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |i| {
            if !QUIET.with(|q| q.get()) {
                prev(i)
            }
        }));
    });
    QUIET.with(|q| q.set(true));
}

struct LoopResult {
    cases: u64,
    panics: u64,
    fetch_panics: u64,
    hangs: u64,
    errors: u64,
    requests: u64,
}

/// `cases` cases from case `first`, 12 at a time; each is told to stop (as a closed player is) after 3 s, and hangs if
/// it hasn't returned 20 s after that.
fn mutation_loop(cases: u64, plant: bool, first: u64) -> LoopResult {
    let x = extras();
    let s = serve(move |p| mutation_route(p, &x));
    let before = FETCH_PANICS.load(Ordering::Relaxed);
    let (mut panics, mut hangs, mut errors) = (0, 0, 0);
    for batch in (first..first + cases).collect::<Vec<_>>().chunks(12) {
        let runs: Vec<_> = batch
            .iter()
            .map(|&n| {
                let (tx, rx) = std::sync::mpsc::channel();
                let entry = ENTRIES[(n % ENTRIES.len() as u64) as usize];
                let url = s.url(&format!("/{}/{n}/{entry}", if plant { "p" } else { "c" }));
                let stop = Arc::new(AtomicBool::new(false));
                let st = stop.clone();
                std::thread::spawn(move || {
                    quiet_panics();
                    set_cancel(Some(st.clone()));
                    crate::net::set_cancel(Some(st));
                    let r = std::panic::catch_unwind(|| mutation_case(&url, n));
                    let _ = tx.send(r);
                });
                (rx, stop)
            })
            .collect();
        let started = Instant::now();
        for (rx, stop) in runs {
            let left = Duration::from_secs(3).saturating_sub(started.elapsed());
            let got = match rx.recv_timeout(left) {
                Ok(r) => Some(r),
                Err(_) => {
                    stop.store(true, Ordering::Release);
                    rx.recv_timeout(Duration::from_secs(20)).ok()
                }
            };
            stop.store(true, Ordering::Release);
            match got {
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(_))) => errors += 1,
                Some(Err(_)) => panics += 1,
                None => hangs += 1,
            }
        }
    }
    LoopResult { cases, panics, fetch_panics: FETCH_PANICS.load(Ordering::Relaxed) - before, hangs, errors, requests: s.hits.load(Ordering::Relaxed) }
}

/// The mutation loop over playlists (tags, durations, sequence numbers, byte ranges, keys, the end taken away) and
/// segments and keys (gone, cut, changed, swapped): 0 panics and 0 hangs. Control: the planted panic on a tag in the
/// entry playlist is found in every case.
#[test]
fn mutation_loop_over_playlists_and_segments_never_panics_or_hangs() {
    let _turn = LOOP_TURN.lock().unwrap_or_else(|e| e.into_inner());
    let r = mutation_loop(420, false, 0);
    let c = mutation_loop(14, true, 1000);
    println!(
        "hls mutation loop: {} cases, {} panics (+{} on fetch threads), {} hangs, {} ended in an error, {} requests; control (planted panic): {} panics of {}, {} hangs",
        r.cases, r.panics, r.fetch_panics, r.hangs, r.errors, r.requests, c.panics, c.cases, c.hangs
    );
    assert_eq!((r.panics, r.fetch_panics, r.hangs), (0, 0, 0));
    assert_eq!(c.panics, c.cases, "the planted panic must be found in every case");
    assert!(r.errors > 0 && r.errors < r.cases, "the mutations reach both outcomes");
}



/// Segments that left a live playlist's window leave the cache too, unless a reader has still to come to them; one with
/// an end keeps them.
#[test]
fn a_live_streams_old_segments_leave_the_cache_when_no_reader_needs_them() {
    let msns = |st: &St| st.cache.iter().map(|c| c.msn).collect::<Vec<_>>();
    let mut st = St::default();
    for msn in 0..10 {
        st.cache.push(Seg { list: "u".into(), msn, variant: Some(0), data: Arc::new(vec![0; 100]), disc: 0, used: Instant::now() });
        st.cached += 100;
    }
    let at = |msn| Pos { line: Some(Line::Video { prefer: 0, switch: false }), msn };
    st.readers.insert(1, at(9));
    st.readers.insert(2, Pos { line: None, msn: 0 }); // holds the session, reads nothing
    let window = |st: &mut St, first_msn, ended| {
        st.lists.entry("u".into()).or_default().media = Some(Arc::new(Media { first_msn, ended, ..Default::default() }));
        let_go(st);
    };
    window(&mut st, 4, true);
    assert_eq!(st.cached, 1000, "a stream with an end: any of it may be gone back to");
    window(&mut st, 4, false);
    assert_eq!((msns(&st), st.cached), ((4..10).collect(), 600));
    st.readers.insert(3, at(6)); // paused there while the feed went on
    window(&mut st, 8, false);
    assert_eq!((msns(&st), st.cached), ((6..10).collect(), 400));
    st.readers.remove(&3);
    window(&mut st, 8, false);
    assert_eq!((msns(&st), st.cached), (vec![8, 9], 200));
}
