//! The lists stations hand out: PLS, ASX (XML in any letter case, the [Reference] form, bare addresses), XSPF and M3U
//! read with their titles; malformed ones and XML bombs refused by name; lists inside lists read in place and a list
//! that names itself stopped at the depth limit; and the mutation loop over all of them with its planted-panic
//! control.

use super::*;

const BASE: &str = "http://127.0.0.1:9/lists/x.pls";

fn urls(l: &List) -> Vec<&str> {
    l.entries.iter().map(|e| e.url.as_str()).collect()
}

fn titles(l: &List) -> Vec<&str> {
    l.entries.iter().map(|e| e.title.as_str()).collect()
}

#[test]
fn pls_entries_come_in_number_order_with_their_titles() {
    let text = "[playlist]\r\nNumberOfEntries=3\r\nfile2=http://127.0.0.1:9/b\r\nTitle2=Second\r\nFile1=http://127.0.0.1:9/a\r\nTitle1=First; with = sign\r\nLength1=-1\r\nFile3=../c.mp3\r\nLength3=215\r\nVersion=2\r\n";
    let l = parse(text.as_bytes(), BASE).unwrap();
    assert_eq!(l.kind, "PLS");
    assert_eq!(urls(&l), ["http://127.0.0.1:9/a", "http://127.0.0.1:9/b", "http://127.0.0.1:9/c.mp3"]);
    assert_eq!(titles(&l), ["First; with = sign", "Second", ""]);
    assert_eq!(l.entries[0].length, -1.0);
    assert_eq!(l.entries[2].length, 215.0);
    // Latin-1 titles (not UTF-8) are read as Latin-1
    let l = parse(b"[playlist]\nFile1=http://127.0.0.1:9/a\nTitle1=Bj\xF6rk\n", BASE).unwrap();
    assert_eq!(titles(&l), ["Björk"]);
    // the controls: no [playlist] section, and a section with no files
    let e = parse(b"[other]\nFile1=http://127.0.0.1:9/a\n", "x.pls").unwrap_err();
    assert!(e.contains("PLS") && e.contains("[playlist]"), "{e}");
    let e = parse(b"[playlist]\nNumberOfEntries=0\n", BASE).unwrap_err();
    assert!(e.contains("PLS") && e.contains("no entries"), "{e}");
}

#[test]
fn asx_reads_every_ref_in_any_letter_case_and_the_other_forms() {
    let text = r#"<ASX Version="3.0"><Title>The Station</Title>
        <Entry><TITLE>Main &amp; more</TITLE><Author>Pure Tech</Author><Ref HREF="http://127.0.0.1:9/a?x=1&amp;y=2"/><ref href="http://127.0.0.1:9/b"/></Entry>
        <entry><title>Second</title><REF href="c.aac"/><duration value="00:01:30.5"/></entry>
        <ENTRYREF HREF="http://127.0.0.1:9/more.asx"/>
        <entry><ref href="mms://127.0.0.1/old"/></entry></ASX>"#;
    let l = parse(text.as_bytes(), BASE).unwrap();
    assert_eq!(l.kind, "ASX");
    assert_eq!(l.title, "The Station");
    assert_eq!(urls(&l), ["http://127.0.0.1:9/a?x=1&y=2", "http://127.0.0.1:9/b", "http://127.0.0.1:9/lists/c.aac", "http://127.0.0.1:9/more.asx"]);
    assert_eq!(titles(&l), ["Main & more", "Main & more", "Second", ""]);
    assert_eq!(l.entries[0].creator, "Pure Tech");
    assert_eq!(l.entries[2].length, 90.5);
    assert_eq!(l.skipped, 1, "mms:// is left out and counted");
    // the [Reference] form and an .asx of bare addresses
    let l = parse(b"[Reference]\r\nRef2=http://127.0.0.1:9/two\r\nRef1=http://127.0.0.1:9/one\r\n", BASE).unwrap();
    assert_eq!((l.kind, urls(&l)), ("ASX", vec!["http://127.0.0.1:9/one", "http://127.0.0.1:9/two"]));
    let l = parse(b"http://127.0.0.1:9/one\r\n\r\nhttp://127.0.0.1:9/two\r\n", "http://127.0.0.1:9/x.asx").unwrap();
    assert_eq!(urls(&l), ["http://127.0.0.1:9/one", "http://127.0.0.1:9/two"]);
    // the controls: not well formed, and another root
    let e = parse(b"<asx><entry><ref href='http://127.0.0.1:9/a'></entry>", BASE).unwrap_err();
    assert!(e.contains("ASX") && !e.contains("DASH"), "{e}");
    let e = parse(b"<asx2><entry/></asx2>", "http://127.0.0.1:9/x.asx").unwrap_err();
    assert!(e.contains("ASX"), "{e}");
}

#[test]
fn xspf_and_m3u_give_their_tracks_and_an_hls_playlist_is_not_a_list() {
    let text = r#"<?xml version="1.0" encoding="UTF-8"?>
<playlist version="1" xmlns="http://xspf.org/ns/0/"><title>Lists</title><trackList>
<track><location>http://127.0.0.1:9/one</location><title>One</title><creator>Pure Tech</creator><duration>61500</duration></track>
<track><location>two.ogg</location><title>Tw&#xF6;</title></track>
<track><title>no location</title></track>
</trackList></playlist>"#;
    let l = parse(text.as_bytes(), "http://127.0.0.1:9/l/x.xspf").unwrap();
    assert_eq!((l.kind, l.title.as_str()), ("XSPF", "Lists"));
    assert_eq!(urls(&l), ["http://127.0.0.1:9/one", "http://127.0.0.1:9/l/two.ogg"]);
    assert_eq!(titles(&l), ["One", "Twö"]);
    assert_eq!((l.entries[0].creator.as_str(), l.entries[0].length), ("Pure Tech", 61.5));
    assert_eq!(l.skipped, 1);
    let l = parse(b"#EXTM3U\n#EXTINF:-1 tvg-name=\"x\",Station One\nhttp://127.0.0.1:9/one\n#EXTINF:5,Two\nhttp://127.0.0.1:9/two\n", "http://127.0.0.1:9/x.m3u").unwrap();
    assert_eq!((l.kind, titles(&l)), ("M3U", vec!["Station One", "Two"]));
    assert_eq!(l.entries[1].length, 5.0);
    // a comma inside a quoted attribute is not the one before the title (IPTV and station lists)
    let l = parse(b"#EXTM3U\n#EXTINF:-1 tvg-name=\"A, B\" group-title=\"News, Talk\",Channel One, East\nhttp://127.0.0.1:9/c1\n#EXTINF:-1 tvg-name=\"open,\nhttp://127.0.0.1:9/c2\n", "http://127.0.0.1:9/x.m3u").unwrap();
    assert_eq!(titles(&l), ["Channel One, East", ""]);
    // the control: an HLS playlist is one stream
    assert!(parse(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n", "http://127.0.0.1:9/x.m3u").is_err());
    assert_eq!(sniff(b"#EXTM3U\n#EXT-X-VERSION:3\n"), None);
}

#[test]
fn xml_bombs_and_outside_entities_are_refused_by_name_at_once() {
    let bomb = r#"<?xml version="1.0"?><!DOCTYPE asx [<!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;"><!ENTITY c "&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;">]><asx><entry><title>&c;</title><ref href="http://127.0.0.1:9/a"/></entry></asx>"#;
    let t0 = std::time::Instant::now();
    let e = parse(bomb.as_bytes(), "http://127.0.0.1:9/x.asx").unwrap_err();
    assert!(e.contains("ASX") && e.contains("DOCTYPE"), "{e}");
    let ext = r#"<?xml version="1.0"?><!DOCTYPE playlist SYSTEM "file:///C:/Windows/win.ini"><playlist xmlns="http://xspf.org/ns/0/"><trackList><track><location>http://127.0.0.1:9/a</location></track></trackList></playlist>"#;
    let e = parse(ext.as_bytes(), "http://127.0.0.1:9/x.xspf").unwrap_err();
    assert!(e.contains("XSPF") && e.contains("DOCTYPE"), "{e}");
    // an entity that isn't one of the five
    let e = parse(br#"<asx><entry><title>&evil;</title><ref href="http://127.0.0.1:9/a"/></entry></asx>"#, "http://127.0.0.1:9/x.asx").unwrap_err();
    assert!(e.contains("ASX"), "{e}");
    assert!(t0.elapsed() < std::time::Duration::from_millis(200), "{:?}", t0.elapsed());
    // the control: the same list without the DOCTYPE is read
    let fine = r#"<asx><entry><title>c</title><ref href="http://127.0.0.1:9/a"/></entry></asx>"#;
    assert_eq!(parse(fine.as_bytes(), "http://127.0.0.1:9/x.asx").unwrap().entries.len(), 1);
}

#[test]
fn content_is_told_by_its_first_octets() {
    assert_eq!(sniff(b"\xEF\xBB\xBF[playlist]\nFile1=a"), Some("PLS"));
    assert_eq!(sniff(b"  <ASX version=\"3\">"), Some("ASX"));
    assert_eq!(sniff(b"[Reference]\r\nRef1=http://a/"), Some("ASX"));
    assert_eq!(sniff(b"<?xml version=\"1.0\"?><playlist version=\"1\" xmlns=\"http://xspf.org/ns/0/\">"), Some("XSPF"));
    assert_eq!(sniff(b"http://127.0.0.1:9/a\nhttp://127.0.0.1:9/b\n"), Some("M3U"));
    // the controls: sound, HTML, another XML
    assert_eq!(sniff(b"\xFF\xFB\x90\x00junk"), None);
    assert_eq!(sniff(b"<html><body>hello</body></html>"), None);
    assert_eq!(sniff(b"<?xml version=\"1.0\"?><MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">"), None);
    assert!(is_list_name("http://127.0.0.1:9/a/station.PLS?x=1") && is_list_name("C:\\r\\x.xspf") && !is_list_name("http://127.0.0.1:9/a.mp3?f=.pls"));
    assert_eq!(kind_of_type("audio/x-scpls"), Some("PLS"));
    assert!(is_list_type("video/x-ms-asf") && kind_of_type("video/x-ms-asf").is_none() && !is_list_type("audio/mpeg"));
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("reelport-lists-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn lists_inside_lists_are_read_in_place_and_one_that_names_itself_stops_at_the_limit() {
    let d = temp_dir("nest");
    std::fs::write(d.join("inner.xspf"), r#"<playlist xmlns="http://xspf.org/ns/0/"><trackList><track><location>http://127.0.0.1:9/inner</location><title>Inner</title></track></trackList></playlist>"#).unwrap();
    std::fs::write(d.join("outer.pls"), "[playlist]\nFile1=http://127.0.0.1:9/first\nFile2=inner.xspf\nFile3=http://127.0.0.1:9/last\nFile4=gone.asx\n").unwrap();
    let l = read(&d.join("outer.pls").to_string_lossy()).unwrap();
    let gone = d.join("gone.asx").to_string_lossy().into_owned();
    assert_eq!(urls(&l), ["http://127.0.0.1:9/first", "http://127.0.0.1:9/inner", "http://127.0.0.1:9/last", gone.as_str()]);
    assert_eq!(l.entries[1].title, "Inner");
    assert!(!l.depth_limited);
    // a list that names itself: read MAX_DEPTH deep, then refused by name (no loop, no stack overflow)
    std::fs::write(d.join("self.pls"), "[playlist]\nFile1=self.pls\n").unwrap();
    let t0 = std::time::Instant::now();
    let e = read(&d.join("self.pls").to_string_lossy()).unwrap_err();
    assert!(e.contains("8 deep"), "{e}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    // the control: a chain shorter than the limit is read to its end
    for i in 0..5 {
        std::fs::write(d.join(format!("c{i}.pls")), format!("[playlist]\nFile1=c{}.pls\n", i + 1)).unwrap();
    }
    std::fs::write(d.join("c5.pls"), "[playlist]\nFile1=http://127.0.0.1:9/end\n").unwrap();
    let l = read(&d.join("c0.pls").to_string_lossy()).unwrap();
    assert_eq!((urls(&l), l.depth_limited), (vec!["http://127.0.0.1:9/end"], false));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_json_names_every_field() {
    let l = parse(b"[playlist]\nFile1=http://127.0.0.1:9/a\nTitle1=Say \"hi\"\n", BASE).unwrap();
    let j = l.json();
    assert_eq!(j, r#"{"kind":"PLS","title":"","entries":[{"url":"http://127.0.0.1:9/a","title":"Say \"hi\"","creator":"","length":-1}],"skipped":0,"depth_limited":false}"#);
}

/// One mutated list: a sample list with octets changed, cut, repeated or swapped (seeded).
fn mutated(seed: u64, plant: bool) -> Vec<u8> {
    let samples: [&[u8]; 5] = [
        b"[playlist]\nNumberOfEntries=2\nFile1=http://127.0.0.1:9/a\nTitle1=One\nLength1=-1\nFile2=b.mp3\nTitle2=Two\nVersion=2\n",
        br#"<asx version="3.0"><title>T</title><entry><title>A &amp; B</title><ref href="http://127.0.0.1:9/a"/><ref href="b"/></entry><entryref href="x.asx"/></asx>"#,
        br#"<?xml version="1.0"?><playlist version="1" xmlns="http://xspf.org/ns/0/"><trackList><track><location>http://127.0.0.1:9/a</location><title>&#x41;</title><duration>1000</duration></track></trackList></playlist>"#,
        b"#EXTM3U\n#EXTINF:-1,One\nhttp://127.0.0.1:9/a\n#EXTINF:3,Two\nb.aac\n",
        b"[Reference]\nRef1=http://127.0.0.1:9/a\nRef2=http://127.0.0.1:9/b\n",
    ];
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut d = samples[(rnd() % 5) as usize].to_vec();
    for _ in 0..1 + rnd() % 6 {
        if d.is_empty() {
            break;
        }
        let i = (rnd() % d.len() as u64) as usize;
        match rnd() % 6 {
            0 => d[i] = rnd() as u8,
            1 => d.truncate(i),
            2 => {
                let j = (i + (rnd() % 40) as usize).min(d.len());
                let part = d[i..j].to_vec();
                for _ in 0..1 + rnd() % 50 {
                    d.splice(i..i, part.iter().copied());
                }
            }
            3 => d.insert(i, b"<>&;\"'=[]\n\0\xFF"[(rnd() % 12) as usize]),
            4 => {
                let j = (rnd() % d.len() as u64) as usize;
                d.swap(i, j);
            }
            _ => {
                d.splice(i..i, b"<!DOCTYPE x [<!ENTITY a \"aa\">]>".iter().copied());
            }
        }
    }
    if plant {
        let mut p = b"[playlist]\nPLANTED PANIC".to_vec();
        p.extend_from_slice(&d);
        return p;
    }
    d
}

/// The mutation loop over PLS, ASX, XSPF, M3U and [Reference] lists: 0 panics, 0 hangs. Control: a planted panic in
/// the reader is found in every case of a second run.
#[test]
fn mutation_loop_over_lists_never_panics_or_hangs() {
    crate::hls::tests::quiet_panics();
    let run = |cases: u64, plant: bool| {
        let (mut panics, mut slow, mut errors) = (0u64, 0u64, 0u64);
        for n in 0..cases {
            let d = mutated(n, plant);
            let t0 = std::time::Instant::now();
            match std::panic::catch_unwind(|| parse(&d, "http://127.0.0.1:9/lists/x")) {
                Ok(Ok(l)) => {
                    let _ = l.json();
                }
                Ok(Err(_)) => errors += 1,
                Err(_) => panics += 1,
            }
            if t0.elapsed() > std::time::Duration::from_secs(1) {
                slow += 1;
            }
        }
        (panics, slow, errors)
    };
    let (panics, hangs, errors) = run(4000, false);
    let (cpanics, changs, _) = run(200, true);
    println!("list mutation loop: 4000 cases, {panics} panics, {hangs} over 1 s, {errors} refused; control (planted panic): {cpanics} panics of 200, {changs} over 1 s");
    assert_eq!((panics, hangs), (0, 0));
    assert_eq!(cpanics, 200, "the planted panic must be found in every case");
}

const IPTV: &str = "#EXTM3U x-tvg-url=\"http://127.0.0.1:9/guide.xml.gz\" url-tvg='http://127.0.0.1:9/g2.xml' tvg-shift=2\r\n\
#EXTINF:-1 tvg-id=\"one.uk\" tvg-name=\"One HD\" tvg-logo=\"http://127.0.0.1:9/logos/one.png\" tvg-chno=\"101\" group-title=\"News, World\" catchup=\"default\" catchup-days=\"7\",One HD, London\r\n\
#EXTVLCOPT:http-user-agent=Mozilla/5.0\r\n\
#KODIPROP:inputstream.adaptive.license_type=clearkey\r\n\
http://127.0.0.1:9/live/one.ts\r\n\
#EXTGRP:Sport\n\
#extinf:-1 tvg-id='two' tvg-name=\"Two's Own\",Two\n\
http://127.0.0.1:9/live/two.m3u8\n\
#EXTINF:0 tvg-name=bare group-title=Films,Three\r\
http://127.0.0.1:9/live/three.ts\r\
#EXTINF:-1,Four\n\
udp://@127.0.0.1:5004\n\
#EXTHTTP:{\"cookie\":\"x\"}\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n\
#EXTINF:-1 tvg-name=\"never closed,Five\n\
http://127.0.0.1:9/live/five.ts\n\
rtsp://127.0.0.1:9/six\n";

fn field<'a>(l: &'a List, f: impl Fn(&'a Entry) -> &'a String) -> Vec<&'a str> {
    l.entries.iter().map(|e| f(e).as_str()).collect()
}

/// Every field of an IPTV list as written, checked one by one (each assertion fails when one value is changed: the
/// control below changes one name and finds it).
#[test]
fn iptv_entries_keep_their_attributes_groups_titles_and_the_header() {
    let l = parse(IPTV.as_bytes(), "http://127.0.0.1:9/iptv/list.m3u8").unwrap();
    assert_eq!(l.kind, "M3U");
    // (13g: the rtsp:// entry is kept, as an IPTV list's camera)
    assert_eq!(urls(&l), ["http://127.0.0.1:9/live/one.ts", "http://127.0.0.1:9/live/two.m3u8", "http://127.0.0.1:9/live/three.ts", "udp://@127.0.0.1:5004", "http://127.0.0.1:9/live/five.ts", "rtsp://127.0.0.1:9/six"]);
    assert_eq!(titles(&l), ["One HD, London", "Two", "Three", "Four", "", ""]);
    assert_eq!(field(&l, |e| &e.tvg_id), ["one.uk", "two", "", "", "", ""]);
    assert_eq!(field(&l, |e| &e.tvg_name), ["One HD", "Two's Own", "bare", "", "never closed,Five", ""]);
    assert_eq!(field(&l, |e| &e.logo), ["http://127.0.0.1:9/logos/one.png", "", "", "", "", ""]);
    assert_eq!(field(&l, |e| &e.chno), ["101", "", "", "", "", ""]);
    // #EXTGRP holds for the entries after it; an entry's own group-title wins
    assert_eq!(field(&l, |e| &e.group), ["News, World", "Sport", "Films", "Sport", "Sport", "Sport"]);
    assert_eq!(l.entries[2].length, 0.0);
    assert_eq!(l.attributes, [("x-tvg-url".to_string(), "http://127.0.0.1:9/guide.xml.gz".to_string()), ("url-tvg".into(), "http://127.0.0.1:9/g2.xml".into()), ("tvg-shift".into(), "2".into())]);
    assert_eq!((l.options_ignored, l.skipped, l.local_left_out), (3, 0, 0));
    // the control: the same list with one name changed is told apart
    let changed = parse(IPTV.replace("Two's Own", "Two's 0wn").as_bytes(), "http://127.0.0.1:9/iptv/list.m3u8").unwrap();
    assert_ne!(changed.entries, l.entries);
    assert_eq!(changed.entries.iter().zip(&l.entries).filter(|(a, b)| a != b).count(), 1);
}

#[test]
fn utf16_and_latin1_lists_are_read() {
    let text = "#EXTM3U\n#EXTINF:-1 group-title=\"Musique\",Fréquence Été\nhttp://127.0.0.1:9/f\n";
    let mut le = vec![0xFF, 0xFE];
    le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    let mut be = vec![0xFE, 0xFF];
    be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
    for d in [le, be, format!("\u{FEFF}{text}").into_bytes(), text.chars().map(|c| c as u8).collect()] {
        let l = parse(&d, "http://127.0.0.1:9/x.m3u").unwrap();
        assert_eq!((titles(&l), l.entries[0].group.as_str()), (vec!["Fréquence Été"], "Musique"));
    }
    // the control: UTF-16 with no byte order mark is not a list (it is not text reelport reads)
    let raw: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert!(parse(&raw, "http://127.0.0.1:9/x").is_err());
}

/// The same on a Mac and on Linux, in a list written there and in one written on Windows (its folders named with \\).
#[cfg(not(windows))]
#[test]
fn a_file_name_in_a_list_on_disk_is_kept_whole_with_slashes() {
    let names = "/m/Track #1.mp3\nTrack #2.mp3\nmore/../Song #3?.mp3\nmore\\Song 4.mp3\nplain.mp3\nfile:///m/Track%20%235.mp3\nfile:///m/plain.mp3\nhttp://127.0.0.1:9/a.mp3#t=5\n";
    let want = ["/m/Track #1.mp3", "/lists/Track #2.mp3", "/lists/Song #3?.mp3", "/lists/more/Song 4.mp3", "/lists/plain.mp3", "/m/Track #5.mp3", "/m/plain.mp3", "http://127.0.0.1:9/a.mp3#t=5"];
    let l = parse(format!("#EXTM3U\n{names}").as_bytes(), "/lists/l.m3u").unwrap();
    assert_eq!(l.entries.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(), want);
}

/// A list from the web keeps network entries only (file, drive and share entries left out and counted); the same
/// list on disk keeps them all.
#[cfg(windows)]
#[test]
fn a_file_name_in_a_list_on_disk_is_kept_whole() {
    let names = "C:\\m\\Track #1.mp3\nTrack #2.mp3\nmore/../Song #3?.mp3\n\\\\?\\C:\\long\\a.mp3\nplain.mp3\nfile:///C:/m/Track%20%234.mp3\nhttp://127.0.0.1:9/a.mp3#t=5\n";
    let want = ["C:\\m\\Track #1.mp3", "C:\\lists\\Track #2.mp3", "C:\\lists\\Song #3?.mp3", "\\\\?\\C:\\long\\a.mp3", "C:\\lists\\plain.mp3", "C:\\m\\Track #4.mp3", "http://127.0.0.1:9/a.mp3#t=5"];
    let urls = |l: &List| l.entries.iter().map(|e| e.url.clone()).collect::<Vec<_>>();
    assert_eq!(urls(&parse(format!("#EXTM3U\n{names}").as_bytes(), "C:\\lists\\l.m3u").unwrap()), want);
    let pls: String = names.lines().enumerate().map(|(i, n)| format!("File{}={n}\n", i + 1)).collect();
    assert_eq!(urls(&parse(format!("[playlist]\n{pls}").as_bytes(), "C:\\lists\\l.pls").unwrap()), want);
    // a list from the web still names no file
    let web = parse(format!("#EXTM3U\n{names}").as_bytes(), "http://127.0.0.1:9/l.m3u").unwrap();
    assert!(urls(&web).iter().all(|u| u.starts_with("http://")), "{:?}", urls(&web));
}

#[test]
fn a_web_list_keeps_network_entries_only_and_the_same_list_on_disk_keeps_local_files() {
    let text = "#EXTM3U\n#EXTINF:-1,Web\nhttp://127.0.0.1:9/a.ts\n#EXTINF:-1,File\nfile:///C:/tv/b.ts\n#EXTINF:-1,Drive\nD:\\tv\\c.ts\n#EXTINF:-1,Slash drive\nE:/tv/d.ts\n#EXTINF:-1,Share\n\\\\127.0.0.1\\tv\\e.ts\n#EXTINF:-1,File share\nfile://127.0.0.1/tv/f.ts\n#EXTINF:-1,UDP\nudp://@127.0.0.1:5000\n";
    let web = parse(text.as_bytes(), "http://127.0.0.1:9/list.m3u").unwrap();
    assert_eq!(titles(&web), ["Web", "UDP"]);
    assert_eq!((web.local_left_out, web.skipped), (5, 5));
    let disk = parse(text.as_bytes(), "C:\\lists\\list.m3u").unwrap();
    assert_eq!(titles(&disk), ["Web", "File", "Drive", "Slash drive", "Share", "File share", "UDP"]);
    #[cfg(windows)]
    assert_eq!(urls(&disk)[1..6], ["C:\\tv\\b.ts", "D:\\tv\\c.ts", "E:\\tv\\d.ts", "\\\\127.0.0.1\\tv\\e.ts", "\\\\127.0.0.1\\tv\\f.ts"]);
    assert_eq!(disk.local_left_out, 0);
    assert!(web.json().contains("\"local_left_out\":5") && !disk.json().contains("local_left_out"));
}

#[test]
fn an_hls_tag_first_is_a_stream_and_one_further_down_an_iptv_list_is_a_comment() {
    let mid = "#EXTM3U\n#EXTINF:-1,One\nhttp://127.0.0.1:9/1.ts\n#EXT-X-ENDLIST\n#EXTINF:-1,Two\nhttp://127.0.0.1:9/2.ts\n";
    assert_eq!(sniff(mid.as_bytes()), Some("M3U"));
    assert_eq!(titles(&parse(mid.as_bytes(), "http://127.0.0.1:9/x.m3u8").unwrap()), ["One", "Two"]);
    // the control: the tag before the first entry
    let first = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,One\nhttp://127.0.0.1:9/1.ts\n";
    assert_eq!(sniff(first.as_bytes()), None);
    assert!(parse(first.as_bytes(), "http://127.0.0.1:9/x.m3u8").is_err());
}

#[test]
fn the_json_names_the_iptv_fields_when_given() {
    let l = parse(b"#EXTM3U x-tvg-url=\"g.xml\"\n#EXTVLCOPT:a=b\n#EXTINF:-1 tvg-id=\"i\" tvg-name=\"N \\\"q\\\"\" tvg-logo=\"l.png\" tvg-chno=7 group-title=\"G\",T\nhttp://127.0.0.1:9/a\n", BASE).unwrap();
    assert_eq!(
        l.json(),
        r#"{"kind":"M3U","title":"","entries":[{"url":"http://127.0.0.1:9/a","title":"T","creator":"","length":-1,"tvg_id":"i","tvg_name":"N \\","logo":"l.png","chno":"7","group":"G"}],"skipped":0,"depth_limited":false,"attributes":[["x-tvg-url","g.xml"]],"options_ignored":1}"#
    );
}

/// The largest lists: 50,000 entries in well under a second; 10^6 entries stop at MAX_ENTRIES.
#[test]
fn big_lists_are_read_fast_and_kept_to_the_most_entries() {
    let big = |n: usize| {
        let mut s = String::from("#EXTM3U\n");
        for i in 0..n {
            s.push_str(&format!("#EXTINF:-1 tvg-id=\"c{i}\" tvg-logo=\"http://127.0.0.1:9/l/{i}.png\" group-title=\"G{}\",Channel {i}\nhttp://127.0.0.1:9/c/{i}.ts\n", i % 40));
        }
        s
    };
    let t = big(50_000);
    let t0 = std::time::Instant::now();
    let l = parse(t.as_bytes(), BASE).unwrap();
    let took = t0.elapsed();
    assert_eq!(l.entries.len(), 50_000);
    assert_eq!(l.entries[49_999].title, "Channel 49999");
    println!("50,000 entries ({} octets) read in {:.1} ms", t.len(), took.as_secs_f64() * 1000.0);
    assert!(took < std::time::Duration::from_secs(1));
    let l = parse(big(MAX_ENTRIES + 10).as_bytes(), BASE).unwrap();
    assert_eq!(l.entries.len(), MAX_ENTRIES);
}

/// Hostile IPTV lists: one of each kind (unbalanced quotes, 1 MB lines, 10^6 entries, NULs, UTF-16 halves, #EXT-X-
/// in the middle, a list that names itself) and seeded mutations of IPTV: 0 panics, 0 hangs. Control: a planted
/// panic in the M3U reader is found in every case of a second run.
#[test]
fn iptv_mutation_loop_never_panics_or_hangs() {
    let mut hostile: Vec<Vec<u8>> = vec![
        b"#EXTM3U\n#EXTINF:-1 tvg-name=\"a group-title='b\" c=\"d,e\nhttp://127.0.0.1:9/a\n#EXTINF:-1 \"\"\"''',,\nhttp://127.0.0.1:9/b\n".to_vec(),
        format!("#EXTM3U\n#EXTINF:-1 tvg-name=\"{}\",{}\nhttp://127.0.0.1:9/{}\n", "x".repeat(1 << 20), "=\"".repeat(1 << 19), "y".repeat(1 << 20)).into_bytes(),
        format!("#EXTM3U\n{}", "#EXTINF:-1 group-title=\"G\",C\nhttp://127.0.0.1:9/c\n".repeat(1_000_000)).into_bytes(),
        b"#EXTM3U\n#EXTINF:-1 tvg\0-name=\"\0\",\0\nhttp://127.0.0.1:9/\0a\n\0\0\0\n".to_vec(),
        [&[0xFFu8, 0xFE][..], &IPTV.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>()[..777]].concat(),
        format!("{IPTV}\n#EXT-X-STREAM-INF:BANDWIDTH=1\nhttp://127.0.0.1:9/v.m3u8\n").into_bytes(),
        format!("#EXTM3U\n{}", "#EXTINF:-1 a=\"\n".repeat(200_000)).into_bytes(),
    ];
    let samples = [IPTV.as_bytes().to_vec(), hostile[0].clone()];
    let run = |cases: &[Vec<u8>], plant: bool| {
        let (mut panics, mut slow, mut errors, mut worst) = (0u64, 0u64, 0u64, 0f64);
        for d in cases {
            let d = if plant { [b"#EXTM3U PLANTED PANIC\n".as_slice(), d].concat() } else { d.clone() };
            let t0 = std::time::Instant::now();
            match std::panic::catch_unwind(|| parse(&d, "http://127.0.0.1:9/iptv/x.m3u")) {
                Ok(Ok(l)) => {
                    let _ = l.json();
                }
                Ok(Err(_)) => errors += 1,
                Err(_) => panics += 1,
            }
            let t = t0.elapsed().as_secs_f64();
            worst = worst.max(t);
            slow += u64::from(t > 2.0);
        }
        (panics, slow, errors, worst)
    };
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for n in 0..3000 {
        let mut d = samples[n % 2].clone();
        for _ in 0..1 + rnd() % 8 {
            let i = (rnd() % d.len().max(1) as u64) as usize;
            match rnd() % 5 {
                0 if !d.is_empty() => d[i] = b"\"',= \n\r\0#:"[(rnd() % 10) as usize],
                1 => d.truncate(i),
                2 if !d.is_empty() => {
                    let j = (i + (rnd() % 60) as usize).min(d.len());
                    let part = d[i..j].to_vec();
                    for _ in 0..1 + rnd() % 30 {
                        d.splice(i..i, part.iter().copied());
                    }
                }
                3 => d.splice(i.min(d.len())..i.min(d.len()), b"#EXT-X-ENDLIST\n".iter().copied()).for_each(drop),
                _ if !d.is_empty() => d[i] = rnd() as u8,
                _ => {}
            }
        }
        hostile.push(d);
    }
    crate::hls::tests::quiet_panics();
    let (panics, hangs, errors, worst) = run(&hostile, false);
    let (cpanics, _, _, _) = run(&hostile[..200], true);
    println!("IPTV mutation loop: {} cases, {panics} panics, {hangs} over 2 s (slowest {worst:.2} s), {errors} refused; control (planted panic): {cpanics} panics of 200", hostile.len());
    assert_eq!((panics, hangs), (0, 0));
    assert_eq!(cpanics, 200, "the planted panic must be found in every case");
    // a list on disk that names itself stops at the depth limit
    let d = temp_dir("iptv-self");
    std::fs::write(d.join("self.m3u"), "#EXTM3U\n#EXTINF:-1 group-title=\"Loop\",Me\nself.m3u\n").unwrap();
    let t0 = std::time::Instant::now();
    let e = read(&d.join("self.m3u").to_string_lossy()).unwrap_err();
    assert!(e.contains("8 deep") && t0.elapsed() < std::time::Duration::from_secs(2), "{e}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn xspf_decodes_relative_local_entries_and_leaves_other_lists_and_web_addresses() {
    let text = r#"<?xml version="1.0"?><playlist version="1" xmlns="http://xspf.org/ns/0/"><trackList>
<track><location>my%20song.mp3</location></track>
<track><location>file:///C:/Music/my%20song.mp3</location></track>
<track><location>../%E4%B8%AD%E6%96%87/Track%20%231.mp3</location></track>
<track><location>100%2520.mp3</location></track>
<track><location>50%ZZ.mp3</location></track>
<track><location>https://example.com/my%20song.mp3?x=a%20b</location></track>
</trackList></playlist>"#;
    let (base, folder, parent) = if cfg!(windows) {
        (r"C:\lists\sub\list.xspf", r"C:\lists\sub\", r"C:\lists\")
    } else {
        ("/lists/sub/list.xspf", "/lists/sub/", "/lists/")
    };
    let sep = std::path::MAIN_SEPARATOR;
    let l = parse(text.as_bytes(), base).unwrap();
    assert_eq!(l.entries.len(), 6);
    assert_eq!(l.entries[0].url, format!("{folder}my song.mp3"));
    assert!(l.entries[1].url.ends_with("my song.mp3"));
    assert_eq!(l.entries[2].url, format!("{parent}中文{sep}Track #1.mp3"));
    assert_eq!(l.entries[3].url, format!("{folder}100%20.mp3"));
    assert_eq!(l.entries[4].url, format!("{folder}50%ZZ.mp3"));
    assert_eq!(l.entries[5].url, "https://example.com/my%20song.mp3?x=a%20b");

    let literal = format!("{folder}my%20song.mp3");
    let m3u = parse(b"#EXTM3U\nmy%20song.mp3\n", base).unwrap();
    assert_eq!(urls(&m3u), [literal.as_str()]);
    let pls = parse(b"[playlist]\nFile1=my%20song.mp3\n", base).unwrap();
    assert_eq!(urls(&pls), [literal.as_str()]);

    let web = parse(text.as_bytes(), "http://127.0.0.1:9/lists/list.xspf").unwrap();
    assert_eq!(web.entries[0].url, "http://127.0.0.1:9/lists/my%20song.mp3");
    assert_eq!(web.local_left_out, 1);
    assert!(web.entries.iter().all(|e| e.url.starts_with("http")));
}
