//! DASH against the test server of hls/tests.rs (127.0.0.1 only; a test build of net.rs reaches nothing else), with
//! the fixtures in fixtures/hls (f/: fragmented MP4) and fixtures/dash (s/: picture and sound in separate sets,
//! tools/dash_fixtures.py) and MPDs written here around them: durations, times and templates; BaseURLs at every
//! level; segments by $Number$, $Time$ with a SegmentTimeline, SegmentList (files and byte ranges) and SegmentBase
//! (an index of our own); the same packets as the segments joined; seeking; Periods as boundaries; text placed by its
//! Period; separate sound on the picture's time line; refusals by name; a live stream on a clock of its own; the probe
//! and the stats; and the mutation loop over MPDs and segments with its planted-panic control.

use super::*;
use crate::hls::tests::{file_packets, fnv, hls_packets, mutation_case, quiet_panics, same_packets, serve, Rng, Server, LOOP_TURN};
use crate::hls::{probe, set_cancel, stats_json, subtitle_track, Sound, Video, FETCH_PANICS};
use std::io::Cursor;
use std::sync::atomic::Ordering;
use std::time::Duration;

// ---- fixtures and MPDs ------------------------------------------------------------------------------------------------
/// A fixture under fixtures/hls or fixtures/dash ("hls/f/seg0.m4s").
fn fixture(rel: &str) -> Option<Vec<u8>> {
    if rel.contains("..") || rel.contains(':') || !(rel.starts_with("hls/") || rel.starts_with("dash/")) {
        return None;
    }
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(rel)).ok()
}

fn f(name: &str) -> Vec<u8> {
    fixture(&format!("hls/f/{name}")).unwrap()
}

/// f/'s three segments joined, its init section first.
fn f_joined() -> Vec<u8> {
    [f("init.mp4"), f("seg0.m4s"), f("seg1.m4s"), f("seg2.m4s")].concat()
}

/// A sidx box: version, timescale, earliest presentation time, first offset, references (size, duration, an index).
fn sidx_box(version: u8, timescale: u32, ept: u64, first: u64, refs: &[(u32, u32, bool)]) -> Vec<u8> {
    let mut b = vec![version, 0, 0, 0];
    b.extend(1u32.to_be_bytes());
    b.extend(timescale.to_be_bytes());
    if version == 0 {
        b.extend((ept as u32).to_be_bytes());
        b.extend((first as u32).to_be_bytes());
    } else {
        b.extend(ept.to_be_bytes());
        b.extend(first.to_be_bytes());
    }
    b.extend([0, 0]);
    b.extend((refs.len() as u16).to_be_bytes());
    for &(size, d, index) in refs {
        b.extend(((index as u32) << 31 | size).to_be_bytes());
        b.extend(d.to_be_bytes());
        b.extend((1u32 << 31).to_be_bytes());
    }
    let mut out = ((b.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend(b"sidx");
    out.extend(b);
    out
}

/// f/ as one file for a SegmentBase: init, an index (timescale 1000, 1 s each), the three segments; and the index's
/// range.
fn base_file() -> (Vec<u8>, (usize, usize)) {
    let segs = [f("seg0.m4s"), f("seg1.m4s"), f("seg2.m4s")];
    let sidx = sidx_box(1, 1000, 0, 0, &segs.iter().map(|s| (s.len() as u32, 1000, false)).collect::<Vec<_>>());
    let init = f("init.mp4");
    let at = init.len();
    let mut file = init;
    file.extend(&sidx);
    for s in &segs {
        file.extend(s);
    }
    (file, (at, at + sidx.len() - 1))
}

fn mpd(attrs: &str, body: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" profiles=\"urn:mpeg:dash:profile:isoff-live:2011\" {attrs}>\n{body}\n</MPD>\n")
}

const VOD: &str = "type=\"static\" mediaPresentationDuration=\"PT3S\" minBufferTime=\"PT1S\"";

/// f/ by $Number$ (BaseURLs at the MPD and the Representation), and b/ (another picture, MPEG-TS) beside it.
fn num_mpd(set_extra: &str) -> String {
    mpd(
        VOD,
        &format!(
            "<BaseURL>hls/</BaseURL>
<Period id=\"p0\">
 <AdaptationSet contentType=\"video\" codecs=\"avc1.64000a\" frameRate=\"30\">{set_extra}
  <Representation id=\"f\" mimeType=\"video/mp4\" bandwidth=\"200000\" width=\"64\" height=\"48\">
   <BaseURL>f/</BaseURL>
   <SegmentTemplate timescale=\"1000\" duration=\"1000\" startNumber=\"0\" initialization=\"init.mp4\" media=\"seg$Number$.m4s\"/>
  </Representation>
  <Representation id=\"b\" mimeType=\"video/mp2t\" bandwidth=\"300000\" width=\"96\" height=\"64\">
   <BaseURL>b/</BaseURL>
   <SegmentTemplate timescale=\"1000\" duration=\"1000\" startNumber=\"0\" media=\"seg$Number$.ts\"/>
  </Representation>
 </AdaptationSet>
</Period>"
        ),
    )
}

/// f/ by $Time$ with a timeline repeating to the Period's end (BaseURLs at the Period and the set, a "../").
fn time_mpd() -> String {
    mpd(
        "type=\"static\" minBufferTime=\"PT1S\"",
        "<Period id=\"p0\" duration=\"PT3S\">
 <BaseURL>hls/</BaseURL>
 <AdaptationSet mimeType=\"video/mp4\">
  <BaseURL>f/</BaseURL>
  <SegmentTemplate timescale=\"15360\" initialization=\"init.mp4\" media=\"../../t/$Time$.m4s\">
   <SegmentTimeline><S t=\"0\" d=\"15360\" r=\"-1\"/></SegmentTimeline>
  </SegmentTemplate>
  <Representation id=\"v\" bandwidth=\"200000\"/>
 </AdaptationSet>
</Period>",
    )
}

fn list_mpd() -> String {
    mpd(
        VOD,
        "<Period>
 <AdaptationSet mimeType=\"video/mp4\">
  <Representation id=\"l\" bandwidth=\"1\">
   <BaseURL>hls/f/</BaseURL>
   <SegmentList timescale=\"1\" duration=\"1\">
    <Initialization sourceURL=\"init.mp4\"/>
    <SegmentURL media=\"seg0.m4s\"/><SegmentURL media=\"seg1.m4s\"/><SegmentURL media=\"seg2.m4s\"/>
   </SegmentList>
  </Representation>
 </AdaptationSet>
</Period>",
    )
}

/// f/'s segments as byte ranges of one file (all.m4s), its init section by its own address.
fn ranges_mpd() -> String {
    let segs = [f("seg0.m4s"), f("seg1.m4s"), f("seg2.m4s")];
    let mut urls = String::new();
    let mut at = 0;
    for s in &segs {
        urls += &format!("<SegmentURL mediaRange=\"{}-{}\"/>", at, at + s.len() - 1);
        at += s.len();
    }
    mpd(
        VOD,
        &format!(
            "<Period>
 <AdaptationSet mimeType=\"video/mp4\">
  <Representation id=\"r\" bandwidth=\"1\">
   <BaseURL>all.m4s</BaseURL>
   <SegmentList timescale=\"1000\" duration=\"1000\"><Initialization sourceURL=\"hls/f/init.mp4\"/>{urls}</SegmentList>
  </Representation>
 </AdaptationSet>
</Period>"
        ),
    )
}

fn base_mpd() -> String {
    let (file, (a, b)) = base_file();
    let init = f("init.mp4").len();
    assert!(file.len() > b);
    mpd(
        VOD,
        &format!(
            "<Period>
 <AdaptationSet mimeType=\"video/mp4\">
  <Representation id=\"s\" bandwidth=\"1\">
   <BaseURL>base.mp4</BaseURL>
   <SegmentBase indexRange=\"{a}-{b}\"><Initialization range=\"0-{}\"/></SegmentBase>
  </Representation>
 </AdaptationSet>
</Period>",
            init - 1
        ),
    )
}

/// Two Periods of f/ (the second's start from the first's end), each with a WebVTT file.
fn periods_mpd() -> String {
    let period = |id: &str, sub: &str| {
        format!(
            "<Period id=\"{id}\" duration=\"PT3S\">
 <AdaptationSet mimeType=\"video/mp4\">
  <Representation id=\"f\" bandwidth=\"200000\" width=\"64\" height=\"48\">
   <BaseURL>hls/f/</BaseURL>
   <SegmentTemplate timescale=\"1000\" duration=\"1000\" startNumber=\"0\" initialization=\"init.mp4\" media=\"seg$Number$.m4s\"/>
  </Representation>
 </AdaptationSet>
 <AdaptationSet mimeType=\"text/vtt\" lang=\"en\"><Label>English</Label>
  <Representation id=\"t\" bandwidth=\"100\"><BaseURL>{sub}</BaseURL></Representation>
 </AdaptationSet>
</Period>"
        )
    };
    mpd("type=\"static\" mediaPresentationDuration=\"PT6S\"", &(period("one", "sub1.vtt") + "\n" + &period("two", "sub2.vtt")))
}

/// s/: the picture and the sound in sets of their own (FFmpeg's names), $Number$ from 1.
fn sound_mpd() -> String {
    mpd(
        VOD,
        "<BaseURL>dash/s/</BaseURL>
<Period id=\"0\" start=\"PT0.0S\">
 <AdaptationSet id=\"0\" contentType=\"video\" frameRate=\"30/1\">
  <Representation id=\"0\" mimeType=\"video/mp4\" codecs=\"avc1.64000a\" bandwidth=\"17600\" width=\"64\" height=\"48\">
   <SegmentTemplate timescale=\"1000000\" duration=\"1000000\" initialization=\"init-$RepresentationID$.m4s\" media=\"seg-$RepresentationID$-$Number$.m4s\" startNumber=\"1\"/>
  </Representation>
 </AdaptationSet>
 <AdaptationSet id=\"1\" contentType=\"audio\" lang=\"en\"><Label>English</Label><Role schemeIdUri=\"urn:mpeg:dash:role:2011\" value=\"main\"/>
  <Representation id=\"1\" mimeType=\"audio/mp4\" codecs=\"mp4a.40.2\" bandwidth=\"48000\" audioSamplingRate=\"48000\">
   <SegmentTemplate timescale=\"1000000\" duration=\"1000000\" initialization=\"init-$RepresentationID$.m4s\" media=\"seg-$RepresentationID$-$Number$.m4s\" startNumber=\"1\"/>
  </Representation>
 </AdaptationSet>
</Period>",
    )
}

const WIDEVINE: &str = "<ContentProtection schemeIdUri=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"/>";
const PLAYREADY: &str = "<ContentProtection schemeIdUri=\"urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95\"/>";
const CENC: &str = "<ContentProtection schemeIdUri=\"urn:mpeg:dash:mp4protection:2011\" value=\"cenc\"/>";

/// The MPDs and files the tests serve beside the fixtures.
fn extras() -> HashMap<String, Vec<u8>> {
    let mut x: HashMap<String, Vec<u8>> = HashMap::new();
    x.insert("num.mpd".into(), num_mpd("").into());
    x.insert("time.mpd".into(), time_mpd().into());
    x.insert("list.mpd".into(), list_mpd().into());
    x.insert("ranges.mpd".into(), ranges_mpd().into());
    x.insert("base.mpd".into(), base_mpd().into());
    x.insert("periods.mpd".into(), periods_mpd().into());
    x.insert("sound.mpd".into(), sound_mpd().into());
    x.insert("all.m4s".into(), [f("seg0.m4s"), f("seg1.m4s"), f("seg2.m4s")].concat());
    x.insert("base.mp4".into(), base_file().0);
    for i in 0..3 {
        x.insert(format!("t/{}.m4s", i * 15360), f(&format!("seg{i}.m4s")));
    }
    x.insert("sub1.vtt".into(), b"WEBVTT\n\n00:00:00.500 --> 00:00:01.000\nfirst\n".to_vec());
    x.insert("sub2.vtt".into(), b"WEBVTT\n\n00:00:00.700 --> 00:00:01.200\nsecond\n".to_vec());
    // refusals and their controls
    x.insert("drm.mpd".into(), num_mpd(&format!("{CENC}{WIDEVINE}{PLAYREADY}")).into());
    x.insert("partdrm.mpd".into(), num_mpd("").replacen("<BaseURL>b/</BaseURL>", &format!("<BaseURL>b/</BaseURL>{WIDEVINE}"), 1).into());
    let remote = "<Period xlink:href=\"http://127.0.0.1:9/remote.mpd\" xlink:actuate=\"onLoad\"/>\n";
    x.insert("xlink.mpd".into(), num_mpd("").replacen("<Period id=\"p0\">", &format!("{remote}<Period id=\"p0\">"), 1).into());
    let zero = "<Period xlink:href=\"urn:mpeg:dash:resolve-to-zero:2013\"/>\n";
    x.insert("zero.mpd".into(), num_mpd("").replacen("<Period id=\"p0\">", &format!("{zero}<Period id=\"p0\">"), 1).into());
    x.insert("subnum.mpd".into(), num_mpd("").replacen("seg$Number$.m4s", "seg$SubNumber$.m4s", 1).into());
    x.insert("html.mpd".into(), b"<html><body>not a manifest</body></html>".to_vec());
    x.insert("dtd.mpd".into(), b"<?xml version=\"1.0\"?><!DOCTYPE MPD [<!ENTITY a \"aaaa\">]><MPD>&a;</MPD>".to_vec());
    x.insert("trick.mpd".into(), num_mpd("<EssentialProperty schemeIdUri=\"http://dashif.org/guidelines/trickmode\" value=\"1\"/>").into());
    x
}

fn route_of(x: &HashMap<String, Vec<u8>>, p: &str) -> Option<Vec<u8>> {
    let p = p.split('?').next().unwrap_or("").trim_start_matches('/');
    x.get(p).cloned().or_else(|| fixture(p))
}

fn fixtures_server() -> Server {
    let x = extras();
    serve(move |p| route_of(&x, p))
}

fn err_of<T>(r: std::result::Result<T, String>) -> String {
    match r {
        Ok(_) => "(it opened)".into(),
        Err(e) => e,
    }
}

// ---- durations, times, templates ---------------------------------------------------------------------------------------
#[test]
fn durations_times_and_templates_are_read_as_iso_8601_and_dash_say() {
    for (s, want) in [("PT1M0.5S", 60.5), ("P1DT2H", 93_600.0), ("PT0.04S", 0.04), ("P1Y", 365.0 * 86400.0), ("PT1H2M3.5S", 3723.5), ("P2W", 14.0 * 86400.0), ("PT0S", 0.0), (" PT3S ", 3.0)] {
        assert!((duration(s).unwrap() - want).abs() < 1e-9, "{s}");
    }
    for bad in ["", "P", "PT", "1S", "PT1S2M", "-PT1S", "PT1.2.3S", "PTS", "P1H", "PT1e3S", "PT1M2", "P1DT", "PT-1S", "QT1S"] {
        assert!(duration(bad).is_err(), "{bad:?} must be refused");
    }
    assert_eq!(date_time("1970-01-01T00:00:00Z").unwrap(), 0.0);
    let t = date_time("2026-12-01T06:12:34.5Z").unwrap();
    assert_eq!(t, 1_796_105_554.5);
    assert_eq!(date_time("2026-12-01T07:12:34.5+01:00").unwrap(), t);
    assert_eq!(date_time("2026-12-01T06:12:34.5").unwrap(), t, "no zone: UTC");
    assert_eq!(date_time("2026-12-01T01:12:34.5-05:00").unwrap(), t);
    assert_eq!(date_time("2024-02-29T00:00:00Z").unwrap(), 1_709_164_800.0, "a leap day");
    for bad in ["2026-13-01T00:00:00Z", "2026-12-01", "x", "2026-12-01T25:00:00Z", "2026-12-01T00:61:00Z", "2026-12-32T00:00:00Z", "99999-01-01T00:00:00Z"] {
        assert!(date_time(bad).is_err(), "{bad}");
    }
    assert_eq!(http_date("Tue, 01 Dec 2026 06:12:34 GMT"), Some(1_796_105_554.0));
    assert_eq!(http_date("Tue, 01 Foo 2026 06:12:34 GMT"), None);
    assert_eq!(http_date("garbage"), None);
    assert_eq!(fill("seg-$RepresentationID$-$Number%05d$.m4s", "v1", 42, 9, 0).unwrap(), "seg-v1-00042.m4s");
    assert_eq!(fill("$Time$_$Bandwidth$_$$_$Number$", "x", 3, 128_000, 90_000).unwrap(), "90000_128000_$_3");
    assert_eq!(fill("$Number%3d$", "x", 1234, 0, 0).unwrap(), "1234", "a width is a least");
    assert!(fill("seg$SubNumber$.m4s", "x", 1, 1, 1).unwrap_err().contains("SubNumber"));
    assert!(fill("seg$Foo$.m4s", "x", 1, 1, 1).unwrap_err().contains("$Foo$"));
    assert!(fill("seg$Number.m4s", "x", 1, 1, 1).is_err());
    assert!(fill("$Number%x$", "x", 1, 1, 1).is_err());
}

#[test]
fn base_urls_are_resolved_at_every_level() {
    let text = mpd(
        VOD,
        "<BaseURL>m/</BaseURL>
<Period><BaseURL>p/</BaseURL>
 <AdaptationSet mimeType=\"video/mp4\"><BaseURL>s/</BaseURL>
  <SegmentTemplate duration=\"1\" media=\"seg$Number$.m4s\" initialization=\"init.mp4\"/>
  <Representation id=\"a\" bandwidth=\"1\"><BaseURL>r/</BaseURL></Representation>
  <Representation id=\"b\" bandwidth=\"2\"><BaseURL>../up/</BaseURL></Representation>
  <Representation id=\"c\" bandwidth=\"3\"><BaseURL>http://127.0.0.1:9/other/</BaseURL></Representation>
  <Representation id=\"d\" bandwidth=\"4\"/>
 </AdaptationSet>
</Period>",
    );
    let m = parse(&text, "http://127.0.0.1:9/a/b/x.mpd?k=1").unwrap();
    let reps = &m.periods[0].sets[0].reps;
    let bases: Vec<&str> = reps.iter().map(|r| r.base.as_str()).collect();
    assert_eq!(bases, ["http://127.0.0.1:9/a/b/m/p/s/r/", "http://127.0.0.1:9/a/b/m/p/up/", "http://127.0.0.1:9/other/", "http://127.0.0.1:9/a/b/m/p/s/"]);
    let (map, segs) = segments(&m, &m.periods[0], &reps[0], None, None).unwrap();
    assert_eq!(map.unwrap().uri, "http://127.0.0.1:9/a/b/m/p/s/r/init.mp4");
    assert_eq!(segs.iter().map(|s| s.uri.rsplit('/').next().unwrap()).collect::<Vec<_>>(), ["seg1.m4s", "seg2.m4s", "seg3.m4s"]);
    assert_eq!(segs[0].uri, "http://127.0.0.1:9/a/b/m/p/s/r/seg1.m4s");
    // a file's BaseURL (no '/') is the segments' file; a web MPD's addresses stay on the web
    assert!(resolve("http://127.0.0.1:9/a/x.mpd", "file:///c:/windows/win.ini").map_or(true, |u| !u.starts_with("file")));
}

// ---- segments by every addressing mode ----------------------------------------------------------------------------------
#[test]
fn segments_by_number_time_list_and_base_with_their_times() {
    let rep = |body: &str, period: &str| -> (Mpd, Vec<SegInfo>, Option<Map>) {
        let text = mpd("type=\"static\"", &format!("<Period {period}><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\" bandwidth=\"5\">{body}</Representation></AdaptationSet></Period>"));
        let m = parse(&text, "http://127.0.0.1:9/x.mpd").unwrap();
        let (map, segs) = segments(&m, &m.periods[0], &m.periods[0].sets[0].reps[0], None, None).unwrap();
        (m, segs, map)
    };
    let starts = |s: &[SegInfo]| s.iter().map(|x| (x.number, (x.start * 1000.0).round() as i64, (x.duration * 1000.0).round() as i64)).collect::<Vec<_>>();
    // $Number$ by a duration: the last segment cut at the Period's end
    let (_, s, map) = rep("<SegmentTemplate timescale=\"10\" duration=\"10\" startNumber=\"5\" media=\"$Number%03d$.m4s\" initialization=\"i-$RepresentationID$.mp4\"/>", "duration=\"PT2.5S\"");
    assert_eq!(starts(&s), [(5, 0, 1000), (6, 1000, 1000), (7, 2000, 500)]);
    assert!(s[0].uri.ends_with("/005.m4s"), "{}", s[0].uri);
    assert!(map.unwrap().uri.ends_with("/i-v.mp4"));
    // $Time$ with a timeline: t given, repeats, a gap, the presentationTimeOffset taken off
    let (_, s, _) = rep("<SegmentTemplate timescale=\"10\" presentationTimeOffset=\"100\" media=\"$Time$.m4s\"><SegmentTimeline><S t=\"100\" d=\"50\" r=\"1\"/><S t=\"220\" d=\"30\"/></SegmentTimeline></SegmentTemplate>", "duration=\"PT20S\"");
    assert_eq!(starts(&s), [(1, 0, 5000), (2, 5000, 5000), (3, 12_000, 3000)]);
    assert_eq!(s.iter().map(|x| x.uri.rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>(), ["100.m4s", "150.m4s", "220.m4s"]);
    // r="-1": up to the Period's end
    let (_, s, _) = rep("<SegmentTemplate timescale=\"1\" media=\"$Number$.m4s\"><SegmentTimeline><S t=\"0\" d=\"2\" r=\"-1\"/></SegmentTimeline></SegmentTemplate>", "duration=\"PT7S\"");
    assert_eq!(starts(&s), [(1, 0, 2000), (2, 2000, 2000), (3, 4000, 2000), (4, 6000, 2000)]);
    // SegmentList: files and byte ranges, an init section by range
    let (_, s, map) = rep("<SegmentList timescale=\"2\" duration=\"3\"><Initialization sourceURL=\"init.mp4\" range=\"0-99\"/><SegmentURL media=\"a.m4s\"/><SegmentURL media=\"b.m4s\" mediaRange=\"100-199\"/></SegmentList>", "duration=\"PT9S\"");
    assert_eq!(starts(&s), [(1, 0, 1500), (2, 1500, 1500)]);
    assert_eq!((s[0].range, s[1].range), (None, Some((100, 100))));
    let map = map.unwrap();
    assert_eq!((map.uri.rsplit('/').next().unwrap(), map.range), ("init.mp4", Some((0, 100))));
    // SegmentBase: the index's references, the init section before the index
    let (file, (a, b)) = base_file();
    let text = mpd("type=\"static\"", &format!("<Period duration=\"PT3S\"><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\" bandwidth=\"5\"><BaseURL>base.mp4</BaseURL><SegmentBase timescale=\"1000\" indexRange=\"{a}-{b}\"/></Representation></AdaptationSet></Period>"));
    let m = parse(&text, "http://127.0.0.1:9/x.mpd").unwrap();
    assert!(segments(&m, &m.periods[0], &m.periods[0].sets[0].reps[0], None, None).unwrap_err().contains("index"), "the index is read first");
    let sidx = read_sidx(&file[a..=b], a as u64).unwrap();
    let (map, s) = segments(&m, &m.periods[0], &m.periods[0].sets[0].reps[0], None, Some(&sidx)).unwrap();
    assert_eq!(starts(&s), [(0, 0, 1000), (1, 1000, 1000), (2, 2000, 1000)]);
    assert_eq!(map.unwrap().range, Some((0, a as u64)));
    assert_eq!(s[0].range, Some((b as u64 + 1, f("seg0.m4s").len() as u64)));
    assert_eq!(s[2].range.map(|r| r.0 + r.1), Some(file.len() as u64), "the last reference ends at the file's end");
    // live: the segments out at `now` (their ends passed, not older than timeShiftBufferDepth)
    let text = mpd(
        "type=\"dynamic\" availabilityStartTime=\"2026-12-01T00:00:00Z\" timeShiftBufferDepth=\"PT6S\" minimumUpdatePeriod=\"PT2S\"",
        "<Period start=\"PT0S\"><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\" bandwidth=\"5\"><SegmentTemplate timescale=\"1\" duration=\"2\" startNumber=\"10\" media=\"$Number$.m4s\"/></Representation></AdaptationSet></Period>",
    );
    let m = parse(&text, "http://127.0.0.1:9/x.mpd").unwrap();
    assert!(m.dynamic && m.ast == Some(1_796_083_200.0));
    let (_, s) = segments(&m, &m.periods[0], &m.periods[0].sets[0].reps[0], Some(20.5), None).unwrap();
    assert_eq!(starts(&s), [(17, 14_000, 2000), (18, 16_000, 2000), (19, 18_000, 2000)]);
    // a little later the window has slid by a segment
    let (_, s) = segments(&m, &m.periods[0], &m.periods[0].sets[0].reps[0], Some(22.0), None).unwrap();
    assert_eq!((s[0].number, s.last().unwrap().number), (17, 20));
    // refused: no media template, no duration nor timeline, a zero timescale, $SubNumber$
    let bad = |body: &str| {
        let text = mpd("type=\"static\"", &format!("<Period duration=\"PT3S\"><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\" bandwidth=\"5\">{body}</Representation></AdaptationSet></Period>"));
        parse(&text, "http://127.0.0.1:9/x.mpd").and_then(|m| segments(&m, &m.periods[0], &m.periods[0].sets[0].reps[0], None, None).map(|_| ())).unwrap_err()
    };
    assert!(bad("<SegmentTemplate duration=\"1\"/>").contains("no media"));
    assert!(bad("<SegmentTemplate media=\"$Number$.m4s\"/>").contains("neither"));
    assert!(bad("<SegmentTemplate timescale=\"0\" duration=\"1\" media=\"x\"/>").contains("timescale"));
    assert!(bad("<SegmentTemplate duration=\"1\" media=\"$SubNumber$\"/>").contains("SubNumber"));
    assert!(bad("<SegmentTemplate media=\"x\"><SegmentTimeline><S d=\"0\"/></SegmentTimeline></SegmentTemplate>").contains("duration of 0"));
    assert!(bad("<SegmentList duration=\"1\"><SegmentURL mediaRange=\"9-1\"/></SegmentList>").contains("range"));
    // a timeline of a hundred million repeats is refused, fast
    let t0 = Instant::now();
    assert!(bad("<SegmentTemplate media=\"$Number$\"><SegmentTimeline><S t=\"0\" d=\"1\" r=\"100000000\"/></SegmentTimeline></SegmentTemplate>").contains("more than"));
    assert!(t0.elapsed() < Duration::from_secs(2));
}

#[test]
fn sidx_boxes_are_read_and_damaged_ones_refused() {
    let v0 = sidx_box(0, 90_000, 900, 10, &[(100, 90_000, false), (200, 45_000, false)]);
    let (ts, refs) = read_sidx(&v0, 1000).unwrap();
    assert_eq!(ts, 90_000);
    let end = 1000 + v0.len() as u64 + 10;
    assert_eq!(refs, [(end, 100, 900, 90_000), (end + 100, 200, 90_900, 45_000)]);
    // version 1 (64-bit times), after another box
    let mut styp = vec![0, 0, 0, 16];
    styp.extend(b"stypmsdh");
    styp.extend([0, 0, 0, 0]);
    let v1 = sidx_box(1, 1000, 1 << 40, 0, &[(5, 1000, false)]);
    let (_, refs) = read_sidx(&[styp.clone(), v1.clone()].concat(), 0).unwrap();
    assert_eq!(refs, [((styp.len() + v1.len()) as u64, 5, 1 << 40, 1000)]);
    // refused: an index of indexes, a zero timescale, cut short, no sidx, a box size below its header
    assert!(read_sidx(&sidx_box(0, 1000, 0, 0, &[(5, 1, true)]), 0).unwrap_err().contains("hierarchical"));
    assert!(read_sidx(&sidx_box(0, 0, 0, 0, &[(5, 1, false)]), 0).unwrap_err().contains("timescale"));
    for cut in [8, 20, v0.len() - 1] {
        assert!(read_sidx(&v0[..cut], 0).is_err(), "cut at {cut}");
    }
    assert!(read_sidx(&styp, 0).is_err());
    assert!(read_sidx(&[0, 0, 0, 3, b's', b'i', b'd', b'x'], 0).is_err());
    // a count far past the box: refused, not read past the end
    let mut lying = v0.clone();
    let k = lying.len() - 2 * 12 - 2;
    lying[k..k + 2].copy_from_slice(&60_000u16.to_be_bytes());
    assert!(read_sidx(&lying, 0).is_err());
}

// ---- playing ----------------------------------------------------------------------------------------------------------
#[test]
fn vod_gives_the_packets_of_its_segments_joined_in_every_addressing() {
    let s = fixtures_server();
    let joined = file_packets(f_joined());
    assert_eq!(joined.len(), 90);
    let (pinned, splits) = hls_packets(&s.url("/num.mpd"), Some(1)).unwrap();
    assert!(splits.is_empty());
    assert!(same_packets(&pinned, &joined), "{} vs {}", pinned.len(), joined.len());
    for name in ["time", "list", "ranges", "base"] {
        let (p, _) = hls_packets(&s.url(&format!("/{name}.mpd")), None).unwrap();
        assert!(same_packets(&p, &joined), "{name}: {} vs {}", p.len(), joined.len());
        assert_eq!(p.iter().filter(|x| x.1).count(), 3, "{name}");
    }
    // the control: representation 2 (b/, another picture) is not f/'s
    let (other, _) = hls_packets(&s.url("/num.mpd"), Some(2)).unwrap();
    assert_eq!(other.len(), 90);
    assert!(!same_packets(&other, &joined));
    // a local MPD (FFmpeg's, s/) gives its picture segments joined
    let local = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join("dash").join("s").join("manifest.mpd");
    assert!(is_dash(&local) && is_dash(Path::new("http://127.0.0.1:9/x.MPD?a=b")) && !is_dash(Path::new("http://127.0.0.1:9/x.m3u8")));
    let s_joined = file_packets((0..4).map(|i| fixture(&if i == 0 { "dash/s/init-0.m4s".to_string() } else { format!("dash/s/seg-0-{i}.m4s") }).unwrap()).collect::<Vec<_>>().concat());
    let (lp, _) = hls_packets(&local.to_string_lossy(), None).unwrap();
    assert!(same_packets(&lp, &s_joined), "{} vs {}", lp.len(), s_joined.len());
}

#[test]
fn seeking_lands_on_the_keyframe_and_goes_on_as_the_file_does() {
    let s = fixtures_server();
    let joined = file_packets(f_joined());
    let key_at: Vec<usize> = (0..joined.len()).filter(|&i| joined[i].1).collect();
    let base = joined[0].0;
    for name in ["num", "base", "time"] {
        let (mut v, _) = Video::open(Path::new(&s.url(&format!("/{name}.mpd"))), None).unwrap();
        let mut buf = Vec::new();
        let first = v.next(&mut buf).unwrap().unwrap().pts;
        for want in [2.5, 0.2, 1.0, 2.0, 0.0, 1.5, 2.99] {
            let key = v.seek(want).unwrap();
            buf.clear();
            let p = v.next(&mut buf).unwrap().unwrap();
            assert!(p.key && (p.pts - (key * 1e9).round() as i64).abs() <= 1000, "{name} {want}: {} {key}", p.pts);
            // the keyframe of the segment holding `want`, and from it the file's packets in its order
            let k = key_at.iter().rev().find(|&&i| (joined[i].0 - base + first) as f64 / 1e9 <= want + 0.02).copied().unwrap_or(0);
            assert_eq!(fnv(&buf), joined[k].2, "{name} seek {want} -> {key}");
            for (j, want_pk) in joined.iter().enumerate().take(k + 20).skip(k + 1) {
                buf.clear();
                let p = v.next(&mut buf).unwrap().unwrap();
                assert_eq!((p.key, fnv(&buf)), (want_pk.1, want_pk.2), "{name} {want} +{}", j - k);
            }
        }
        assert!((v.duration() - 3.0).abs() < 1e-9);
    }
}

#[test]
fn periods_are_boundaries_and_text_is_placed_by_its_period() {
    let s = fixtures_server();
    let url = s.url("/periods.mpd");
    let (p, splits) = hls_packets(&url, None).unwrap();
    assert_eq!(p.len(), 180, "two Periods of 90 frames");
    assert_eq!(splits.len(), 1);
    assert!((splits[0] - 3.0).abs() < 1e-6, "the second Period starts where the first ends: {}", splits[0]);
    let joined = file_packets(f_joined());
    assert!(same_packets(&p[..90], &joined) && same_packets(&p[90..], &joined));
    let first = p[..90].iter().map(|x| x.0).min().unwrap();
    let first_after = p[90..].iter().map(|x| x.0).min().unwrap();
    assert!((first_after - first - 3_000_000_000).abs() < 1_000_000, "{first} {first_after}");
    // the control: one Period's frames are not two Periods'
    assert!(!same_packets(&p, &joined));
    let (_v, _) = Video::open(Path::new(&url), None).unwrap();
    let t = subtitle_track(Path::new(&url), 201).unwrap();
    let got: Vec<(i64, &str)> = t.cues.iter().map(|c| (c.start_ms.round() as i64, c.text.as_str())).collect();
    assert_eq!(got, vec![(500, "first"), (3700, "second")], "the second file's 0.7 s is 3.7 s");
    assert!(subtitle_track(Path::new(&url), 202).is_err());
    let m = probe(Path::new(&url)).unwrap();
    assert!(m.note.contains("2 Periods"), "{}", m.note);
}

#[test]
fn separate_sound_is_on_the_pictures_time_line_and_seeks_within_one_frame() {
    let s = fixtures_server();
    let url = s.url("/sound.mpd");
    // the file's sound and pictures: the sound's first sample's time less the first picture's
    let first_of = |files: &[&str], handler: &[u8; 4]| -> (f64, Vec<u64>) {
        let data: Vec<u8> = files.iter().map(|n| fixture(&format!("dash/s/{n}")).unwrap()).collect::<Vec<_>>().concat();
        let mut cur = Cursor::new(data);
        let m = crate::mp4::read_raw(&mut cur).unwrap();
        let t = m.tracks.iter().find(|t| &t.handler == handler).unwrap();
        let first = t.samples.iter().map(|x| x.pts).min().unwrap() as f64 / t.timescale as f64;
        let mut b = Vec::new();
        (first, t.samples.iter().map(|x| {
            crate::mp4::read_sample(&mut cur, x, &mut b).unwrap();
            fnv(&b)
        }).collect())
    };
    let (v0, _) = first_of(&["init-0.m4s", "seg-0-1.m4s"], b"vide");
    let (a0, file_frames) = first_of(&["init-1.m4s", "seg-1-1.m4s", "seg-1-2.m4s", "seg-1-3.m4s"], b"soun");
    let (mut v, _) = Video::open(Path::new(&url), None).unwrap();
    let mut buf = Vec::new();
    let pic = v.next(&mut buf).unwrap().unwrap().pts as f64 / 1e9;
    let mut snd = Sound::open(Path::new(&url), None).unwrap();
    assert_eq!((snd.rate, snd.channels), (48_000, 1));
    let mut frames = Vec::new();
    while let Some((pos, data)) = snd.next().unwrap() {
        frames.push((pos, fnv(&data)));
    }
    assert_eq!(frames.iter().map(|f| f.1).collect::<Vec<_>>(), file_frames, "the sound set's frames, as its segments joined");
    assert!(frames.windows(2).all(|w| w[1].0 - w[0].0 == 1024), "positions follow on");
    // the sound's start against the picture's, as in the file (to a sample's rounding)
    let lead = frames[0].0 as f64 / 48_000.0 - pic;
    assert!((lead - (a0 - v0)).abs() < 0.001, "sound - picture {lead:.4} s, the file's {:.4} s", a0 - v0);
    assert!((a0 - v0).abs() > 0.005, "the control: the file's sound and picture start apart, so placing each by its own start fails");
    // seeks: the first frame holds the asked time (within one frame: 1024 samples)
    for want in [0.5, 1.0, 2.0, 2.7, 0.0, 1.49] {
        v.seek(want).unwrap();
        snd.seek(want, 0).unwrap();
        let (pos, _) = snd.next().unwrap().unwrap();
        let at = want * 48_000.0;
        assert!(pos as f64 <= at + 1.0 && pos as f64 > at - 1024.0 - 1.0, "seek {want}: the sound starts at {pos} ({:.4} s)", pos as f64 / 48_000.0);
    }
    // the control: without the seek the sound is elsewhere
    let mut fresh = Sound::open(Path::new(&url), None).unwrap();
    let (pos, _) = fresh.next().unwrap().unwrap();
    assert!((pos as f64 - 2.0 * 48_000.0).abs() > 1024.0);
    // the probe: a picture, a separate sound set (named), no muxed sound
    let m = probe(Path::new(&url)).unwrap();
    let kinds: Vec<(crate::media::Kind, u64, &str, bool)> = m.tracks.iter().map(|t| (t.kind, t.id, t.name.as_str(), t.playable)).collect();
    assert_eq!(kinds, vec![(crate::media::Kind::Video, 1, "", true), (crate::media::Kind::Sound, 101, "English", true)]);
    assert_eq!(m.container, "DASH");
}

#[test]
fn drm_xlink_and_what_isnt_read_are_refused_by_name() {
    let s = fixtures_server();
    let open = |name: &str| Video::open(Path::new(&s.url(&format!("/{name}.mpd"))), None).map(|_| ());
    let e = err_of(open("drm"));
    assert!(e.contains("Widevine and PlayReady (DRM)"), "{e}");
    assert!(err_of(open("xlink")).contains("XLink"));
    assert!(err_of(open("subnum")).contains("SubNumber"));
    assert!(err_of(open("html")).contains("not a DASH manifest"));
    assert!(err_of(open("dtd")).contains("DOCTYPE"));
    // controls: the same MPD clear plays; resolve-to-zero is no Period; a trick-mode set is left alone
    assert!(open("num").is_ok());
    assert!(open("zero").is_ok());
    assert!(err_of(open("trick")).contains("no video or sound"));
    // one representation protected: the clear one plays, the other is not offered
    let part = s.url("/partdrm.mpd");
    assert!(Video::open(Path::new(&part), Some(1)).is_ok());
    assert!(Video::open(Path::new(&part), Some(2)).is_err());
    assert_eq!(probe(Path::new(&part)).unwrap().tracks.iter().filter(|t| t.kind == crate::media::Kind::Video).count(), 1);
}

#[test]
fn probe_describe_and_stats_name_dash() {
    let s = fixtures_server();
    let url = s.url("/num.mpd");
    let (mut v, info) = Video::open(Path::new(&url), Some(1)).unwrap();
    assert_eq!(info.container, "DASH (fMP4)");
    assert!(v.describe().starts_with("DASH (fMP4 segments, on demand), representation 1 of 2: "), "{}", v.describe());
    let mut buf = Vec::new();
    for _ in 0..40 {
        v.next(&mut buf).unwrap();
    }
    let st = stats_json(Path::new(&url), 1.0);
    assert!(st.starts_with(",\"dash\":{\"protocol\":\"DASH\""), "{st}");
    assert!(st.contains("\"segments\":") && st.contains("\"clock\":\"\""), "{st}");
    let m = probe(Path::new(&url)).unwrap();
    assert_eq!(m.note, "DASH: 2 representations");
    assert!((m.duration - 3.0).abs() < 1e-9);
    // the control: an HLS address's stats are HLS's
    let hls_url = s.url("/hls/f/index.m3u8");
    let (_h, _) = Video::open(Path::new(&hls_url), None).unwrap();
    assert!(stats_json(Path::new(&hls_url), 0.0).starts_with(",\"hls\":{\"protocol\":\"HLS\""));
}

// ---- live -------------------------------------------------------------------------------------------------------------
/// Seconds since 1970 as an xs:dateTime (UTC, milliseconds).
fn iso(t: f64) -> String {
    let secs = t.floor() as i64;
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil from days (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rest / 3600, rest / 60 % 60, rest % 60, ((t - secs as f64) * 1000.0) as i64)
}

/// The fMP4 segment with its tfdt moved on by `by` (its own timescale's units).
fn shift_tfdt(mut d: Vec<u8>, by: u64) -> Vec<u8> {
    let k = d.windows(4).position(|w| w == b"tfdt").expect("a tfdt");
    if d[k + 4] == 1 {
        let v = u64::from_be_bytes(d[k + 8..k + 16].try_into().unwrap()) + by;
        d[k + 8..k + 16].copy_from_slice(&v.to_be_bytes());
    } else {
        let v = u32::from_be_bytes(d[k + 8..k + 12].try_into().unwrap()) as u64 + by;
        d[k + 8..k + 12].copy_from_slice(&(v as u32).to_be_bytes());
    }
    d
}

fn tfdt(d: &[u8]) -> u64 {
    let k = d.windows(4).position(|w| w == b"tfdt").unwrap();
    if d[k + 4] == 1 {
        u64::from_be_bytes(d[k + 8..k + 16].try_into().unwrap())
    } else {
        u32::from_be_bytes(d[k + 8..k + 12].try_into().unwrap()) as u64
    }
}

/// A live stream on a server whose clock is SKEW seconds behind this computer's: s/'s three picture segments over
/// and over (their times moved on each loop), one more each second, 10 out at the start, a 6 s window; UTCTiming
/// (direct: the server's time in the MPD) in live.mpd, none in live-noutc.mpd (and no Date header: the control).
const SKEW: f64 = -100.0;

fn live_server() -> (Server, f64) {
    let wall = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    let ast = wall() + SKEW - 10.0;
    let segs: Vec<Vec<u8>> = (1..=3).map(|i| fixture(&format!("dash/s/seg-0-{i}.m4s")).unwrap()).collect();
    let step = tfdt(&segs[1]) - tfdt(&segs[0]);
    let init = fixture("dash/s/init-0.m4s").unwrap();
    let s = serve(move |p| {
        let p = p.split('?').next().unwrap_or("").trim_start_matches('/');
        let now = wall() + SKEW;
        if p == "live.mpd" || p == "live-noutc.mpd" {
            let utc = if p == "live.mpd" { format!("<UTCTiming schemeIdUri=\"urn:mpeg:dash:utc:direct:2014\" value=\"{}\"/>", iso(now)) } else { String::new() };
            return Some(
                mpd(
                    &format!("type=\"dynamic\" availabilityStartTime=\"{}\" publishTime=\"{}\" minimumUpdatePeriod=\"PT1S\" timeShiftBufferDepth=\"PT6S\" minBufferTime=\"PT1S\"", iso(ast), iso(now)),
                    &format!("<Period id=\"live\" start=\"PT0S\">
 <AdaptationSet contentType=\"video\" mimeType=\"video/mp4\" codecs=\"avc1.64000a\">
  <SegmentTemplate timescale=\"1000\" duration=\"1000\" startNumber=\"1\" initialization=\"init.m4s\" media=\"l/$Number$.m4s\"/>
  <Representation id=\"v\" bandwidth=\"17600\" width=\"64\" height=\"48\"/>
 </AdaptationSet>
</Period>{utc}"),
                )
                .into_bytes(),
            );
        }
        if p == "init.m4s" {
            return Some(init.clone());
        }
        let n: u64 = p.strip_prefix("l/")?.strip_suffix(".m4s")?.parse().ok()?;
        // segment n (from 1) is out once its end has passed on the server's clock
        if n == 0 || (n as f64) > now - ast {
            return None;
        }
        let k = (n - 1) as usize;
        Some(shift_tfdt(segs[k % 3].clone(), (k / 3) as u64 * 3 * step))
    });
    (s, ast)
}

#[test]
fn live_takes_the_servers_clock_starts_near_the_edge_and_keeps_to_the_window() {
    let (s, _ast) = live_server();
    let url = s.url("/live.mpd");
    // the clock: from UTCTiming the server's (100 s behind); without it (and no Date) this computer's: the control,
    // which lists segments the server hasn't made
    let (man, master) = Manifest::open(&url).unwrap();
    assert!((man.clock_offset() - SKEW).abs() < 0.5, "{}", man.clock_offset());
    assert_eq!(man.clock_source(), "UTCTiming direct");
    let media = man.media(&master.variants[0].uri, None).unwrap();
    let last = media.segments.last().unwrap().msn;
    let (ctl, cm) = Manifest::open(&s.url("/live-noutc.mpd")).unwrap();
    assert_eq!(ctl.clock_source(), "this computer's clock");
    let ctl_last = ctl.media(&cm.variants[0].uri, None).unwrap().segments.last().unwrap().msn;
    assert!(ctl_last >= last + 95, "the control lists segments 100 s ahead: {ctl_last} against {last}");
    assert!(media.live() && media.segments.len() >= 6 && media.segments.len() <= 8, "{}", media.segments.len());
    // the session: the window, the start a few segments from its end, on past the first window, no seeking out of it
    let (mut v, info) = Video::open(Path::new(&url), None).unwrap();
    assert_eq!(info.container, "DASH (fMP4)");
    let (ws, we) = v.live_window().unwrap();
    assert!((we - ws - 6.0).abs() < 1.01, "{ws} {we}");
    let mut buf = Vec::new();
    let start = v.next(&mut buf).unwrap().unwrap().pts as f64 / 1e9;
    assert!(we - start > 1.5 && we - start < 4.1, "starts {start}, the edge {we}");
    let t0 = Instant::now();
    let (mut last_t, mut n, mut back) = (start, 0, 0);
    while last_t < we + 2.5 && t0.elapsed() < Duration::from_secs(12) {
        match v.next(&mut buf).unwrap() {
            Some(p) => {
                let t = p.pts as f64 / 1e9;
                if t < last_t - 0.2 {
                    back += 1;
                }
                last_t = last_t.max(t);
                n += 1;
            }
            None => match v.split().unwrap() {
                Some((nv, _, _)) => v = nv,
                None => panic!("a live stream ended"),
            },
        }
    }
    assert!(last_t >= we + 2.5, "reached {last_t}, the first window ended at {we} ({n} frames)");
    assert_eq!(back, 0, "the loops' times go on");
    let (ws2, we2) = v.live_window().unwrap();
    assert!(ws2 > ws, "the window slid: {ws} -> {ws2}");
    let far = v.seek(1e6).unwrap();
    assert!(far <= we2 + 0.05 && far >= we2 - 4.1, "{far} in ({ws2}, {we2})");
    let early = v.seek(-50.0).unwrap();
    assert!(early >= ws2 - 1.05 && early < ws2 + 2.0, "{early} in ({ws2}, {we2})");
    let st = stats_json(Path::new(&url), last_t);
    assert!(st.contains("\"live\":true") && st.contains("\"clock\":\"UTCTiming direct\""), "{st}");
    assert!(probe(Path::new(&url)).unwrap().note.ends_with(", live"));
}

// ---- the mutation loop --------------------------------------------------------------------------------------------------
/// Where a case starts: $Number$ (two representations), $Time$, a list, byte ranges, SegmentBase, Periods with text,
/// separate sound.
const ENTRIES: [&str; 7] = ["num.mpd", "time.mpd", "list.mpd", "ranges.mpd", "base.mpd", "periods.mpd", "sound.mpd"];

const VALUES: [&str; 30] = [
    "0", "1", "-1", "18446744073709551615", "99999999999", "4294967296", "", "abc", "nan", "1e308",
    "PT0S", "PT", "P1Y", "PT-1S", "P99999999999999999999D", "PT1e308S", "PT0.000001S", "P",
    "0-0", "5-1", "0-99999999999", "18446744073709551615-18446744073709551615", "-",
    "$Number%099999d$", "$SubNumber$", "$", "$Time$$Number$", "../../../../x", "dynamic", "2026-12-01T00:00:00Z",
];

const SNIPPETS: [&str; 22] = [
    "<S t=\"0\" d=\"1\" r=\"-1\"/>",
    "<S d=\"0\"/>",
    "<S t=\"18446744073709551615\" d=\"18446744073709551615\" r=\"5\"/>",
    "<S d=\"1\" r=\"9999999\"/>",
    "<SegmentBase indexRange=\"0-10\"/>",
    "<SegmentBase indexRange=\"0-99999999\"><Initialization range=\"5-1\"/></SegmentBase>",
    "<SegmentList duration=\"1\"><SegmentURL media=\"x.m4s\" mediaRange=\"0-99999999999\"/></SegmentList>",
    "<SegmentTemplate media=\"$Number$\" duration=\"0\"/>",
    "<SegmentTemplate timescale=\"1\" media=\"$Time$\"><SegmentTimeline><S t=\"5\" d=\"1\" r=\"-1\"/></SegmentTimeline></SegmentTemplate>",
    "<BaseURL>../</BaseURL>",
    "<BaseURL>file:///c:/windows/win.ini</BaseURL>",
    "<BaseURL>base.mp4</BaseURL>",
    "<ContentProtection schemeIdUri=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"/>",
    "<Period xlink:href=\"urn:mpeg:dash:resolve-to-zero:2013\"/>",
    "<Period start=\"PT1000000000S\"/>",
    "<Period duration=\"PT0S\"><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"z\"/></AdaptationSet></Period>",
    "<AdaptationSet mimeType=\"audio/mp4\"><Representation id=\"a\" bandwidth=\"1\"><BaseURL>sub1.vtt</BaseURL></Representation></AdaptationSet>",
    "<AdaptationSet mimeType=\"text/vtt\"><Representation id=\"t\"><BaseURL>hls/f/seg1.m4s</BaseURL></Representation></AdaptationSet>",
    "<EssentialProperty schemeIdUri=\"x\"/>",
    "<UTCTiming schemeIdUri=\"urn:mpeg:dash:utc:direct:2014\" value=\"garbage\"/>",
    "<![CDATA[<MPD>]]>",
    "<!-- a comment -->",
];

/// Changes an MPD: an attribute's value swapped for an odd one, a line dropped, doubled, swapped, cut or with an octet
/// changed, a snippet put in, type made dynamic (with a start), the end taken off. Never an address off 127.0.0.1
/// ("//" goes).
fn mutate_mpd(text: &str, rng: &mut Rng) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    for _ in 0..1 + rng.below(4) {
        let n = lines.len();
        let i = rng.below(n.max(1));
        match rng.below(10) {
            0 | 1 if n > 0 => {
                // an attribute's value
                let l = lines[i].clone();
                let quotes: Vec<usize> = l.match_indices("=\"").map(|(k, _)| k + 2).collect();
                if !quotes.is_empty() {
                    let a = quotes[rng.below(quotes.len())];
                    if let Some(e) = l[a..].find('"') {
                        lines[i] = format!("{}{}{}", &l[..a], VALUES[rng.below(VALUES.len())], &l[a + e..]);
                    }
                }
            }
            2 if n > 0 => {
                lines.remove(i);
            }
            3 if n > 0 => {
                let l = lines[i].clone();
                lines.insert(i, l);
            }
            4 if n > 1 => {
                let j = rng.below(n);
                lines.swap(i, j);
            }
            5 => {
                let at = rng.below(n + 1);
                lines.insert(at, SNIPPETS[rng.below(SNIPPETS.len())].to_string());
            }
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
            8 => {
                for l in lines.iter_mut() {
                    if l.contains("type=\"static\"") {
                        *l = l.replace("type=\"static\"", "type=\"dynamic\" availabilityStartTime=\"2026-12-01T00:00:00Z\" minimumUpdatePeriod=\"PT0S\" timeShiftBufferDepth=\"PT10S\"");
                    }
                }
            }
            _ => {
                if n > 0 {
                    let keep = rng.below(n) + 1;
                    lines.truncate(keep);
                }
            }
        }
    }
    lines.join("\n").replace("//", "/")
}

/// A damaged segment, init section or index file: gone (404), cut, octets changed, zeroed, another file's octets,
/// or as it is. In the SegmentBase file, half of the changes fall in its index.
fn damage(data: Vec<u8>, rng: &mut Rng, index: Option<(usize, usize)>) -> Option<Vec<u8>> {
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
                    let at = match index {
                        Some((a, b)) if rng.below(2) == 0 && b < d.len() => a + rng.below(b - a + 1),
                        _ => rng.below(d.len()),
                    };
                    d[at] = rng.next() as u8;
                }
            }
        }
        3 if !d.is_empty() => {
            let at = rng.below(d.len());
            let n = rng.below(4000).min(d.len() - at);
            d[at..at + n].fill(0);
        }
        4 => return fixture("hls/b/seg1.ts"),
        _ => {}
    }
    Some(d)
}

/// "/c/<case>/<file>" (mutated) or "/p/<case>/<file>" (the control: as it is, the entry MPD carrying the planted
/// panic's element).
fn mutation_route(path: &str, x: &HashMap<String, Vec<u8>>, index: (usize, usize)) -> Option<Vec<u8>> {
    let path = path.split('?').next().unwrap_or("");
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let (mode, n, file) = (parts.next()?, parts.next()?.parse::<u64>().ok()?, parts.next()?);
    let base = route_of(x, file)?;
    let entry = ENTRIES[(n % ENTRIES.len() as u64) as usize];
    if mode == "p" {
        if file == entry {
            return Some(String::from_utf8_lossy(&base).replacen("</MPD>", "<PlantedPanic/></MPD>", 1).into_bytes());
        }
        return Some(base);
    }
    let mut rng = Rng((n.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ fnv(file.as_bytes())) | 1);
    if file.ends_with(".mpd") {
        return Some(mutate_mpd(&String::from_utf8_lossy(&base), &mut rng).into_bytes());
    }
    // segments, init sections, indexes and text in half of the cases, then half of them
    if n % 2 == 0 && rng.below(2) == 0 {
        return damage(base, &mut rng, (file == "base.mp4").then_some(index));
    }
    Some(base)
}

struct LoopResult {
    cases: u64,
    panics: u64,
    fetch_panics: u64,
    hangs: u64,
    errors: u64,
    requests: u64,
}

/// As hls/tests.rs' loop: `cases` cases from case `first`, 12 at a time, each told to stop after 3 s and a hang when
/// it hasn't returned 20 s after that.
fn mutation_loop(cases: u64, plant: bool, first: u64) -> LoopResult {
    let x = extras();
    let index = base_file().1;
    let s = serve(move |p| mutation_route(p, &x, index));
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

/// The mutation loop over MPDs (structure, attributes, durations, templates, timelines, byte ranges, live) and
/// segments, init sections and the SegmentBase index (gone, cut, changed, swapped): 0 panics and 0 hangs. Control:
/// the planted panic on an element in the entry MPD is found in every case.
#[test]
fn mutation_loop_over_mpds_and_segments_never_panics_or_hangs() {
    let _turn = LOOP_TURN.lock().unwrap_or_else(|e| e.into_inner());
    let r = mutation_loop(420, false, 0);
    let c = mutation_loop(14, true, 1000);
    println!(
        "dash mutation loop: {} cases, {} panics (+{} on fetch threads), {} hangs, {} ended in an error, {} requests; control (planted panic): {} panics of {}, {} hangs",
        r.cases, r.panics, r.fetch_panics, r.hangs, r.errors, r.requests, c.panics, c.cases, c.hangs
    );
    assert_eq!((r.panics, r.fetch_panics, r.hangs), (0, 0, 0));
    assert_eq!(c.panics, c.cases, "the planted panic must be found in every case");
    assert!(r.errors > 0 && r.errors < r.cases, "the mutations reach both outcomes");
}
