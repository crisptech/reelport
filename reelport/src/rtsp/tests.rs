//! RTSP: the parts on their own (G.711, Digest against RFC 2617's example, addresses and what is shown of them,
//! messages, the SDP, the jitter buffer, the depacketizers, the transport stream made), then a camera of this file's
//! own on 127.0.0.1 sending fixtures/t64-live.ts as RTP: over TCP and over UDP (when TCP is refused), with the time
//! stamps and sequence numbers wrapping, every picture and sound frame comes out the same octets as the fixture's
//! at the fixture's times (lip sync from the sender reports, or RTP-Info; the control: by arrival it is off);
//! Digest and Basic (only with consent); keep-alives against a session timeout (the control: none sent, the camera
//! ends the session); a dropped connection and a camera gone quiet are reconnected; losses counted exactly; and a
//! mutation loop over replies, SDPs and packets (0 panics, 0 hangs, memory bounded; the control: a planted panic
//! is counted every time).

use super::*;
use std::io::Cursor;
use std::net::TcpListener;
use std::sync::OnceLock;

// ---- the parts ---------------------------------------------------------------------------------------------------------
#[test]
fn g711_decodes_to_the_standards_values() {
    // ITU-T G.711's ends and the codes either side of zero
    assert_eq!((rtp::ulaw(0xFF), rtp::ulaw(0x7F), rtp::ulaw(0x00), rtp::ulaw(0x80)), (0, 0, -32124, 32124));
    assert_eq!((rtp::ulaw(0xFE), rtp::ulaw(0x7E)), (8, -8));
    assert_eq!((rtp::alaw(0xD5), rtp::alaw(0x55), rtp::alaw(0xAA), rtp::alaw(0x2A)), (8, -8, 32256, -32256));
    // every code a different value but mu-law's two zeros
    let mut u: Vec<i16> = (0..=255u8).map(rtp::ulaw).collect();
    u.sort_unstable();
    u.dedup();
    assert_eq!(u.len(), 255);
    let mut a: Vec<i16> = (0..=255u8).map(rtp::alaw).collect();
    a.sort_unstable();
    a.dedup();
    assert_eq!(a.len(), 256);
}

#[test]
fn digest_answers_rfc_2617s_example_by_windows_md5() {
    assert_eq!(hash_hex("MD5", b"").unwrap(), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hash_hex("SHA256", b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    // RFC 2617 3.5
    let nonce = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
    let r = digest_response("MD5", "Mufasa", "testrealm@host.com", "Circle Of Life", "GET", "/dir/index.html", nonce, Some((1, "0a4f113b"))).unwrap();
    assert_eq!(r, "6629fae49393a05397450978507c4ef1");
    // the control: one letter of the password changed
    let w = digest_response("MD5", "Mufasa", "testrealm@host.com", "Circle of Life", "GET", "/dir/index.html", nonce, Some((1, "0a4f113b"))).unwrap();
    assert_ne!(w, r);
    let p = digest_params(r#"realm="a, b", nonce="n1", algorithm=MD5, qop="auth,auth-int", stale=TRUE"#);
    assert_eq!((p["realm"].as_str(), p["nonce"].as_str(), p["algorithm"].as_str(), p["qop"].as_str(), p["stale"].as_str()), ("a, b", "n1", "MD5", "auth,auth-int", "TRUE"));
    assert!(digest_params("\"").is_empty() && digest_params("a=\"").len() <= 1);
}

#[test]
fn addresses_are_shown_without_user_or_password() {
    let u = Url::parse("rtsp://cam%40home:p%3Ass@192.168.1.20:8554/live/main?x=1").unwrap();
    assert_eq!((u.user.as_deref(), u.password.as_deref(), u.host.as_str(), u.port, u.path.as_str()), (Some("cam@home"), Some("p:ss"), "192.168.1.20", 8554, "/live/main?x=1"));
    assert_eq!(u.shown(), "rtsp://192.168.1.20:8554/live/main?x=1");
    assert_eq!(shown("rtsp://a:secret@h/x"), "rtsp://h/x");
    assert_eq!(name_of("rtsp://a:secret@h/x/stream1?y=2"), "stream1");
    assert_eq!(name_of("rtsp://a:secret@h"), "h");
    assert_eq!(Url::parse("rtsp://[::1]:99/s").unwrap().shown(), "rtsp://[::1]:99/s");
    assert_eq!(Url::parse("RTSPS://h/s").unwrap_err(), RTSPS);
    assert!(Url::parse("rtsp://h:0/s").is_err() && Url::parse("rtsp:///s").is_err() && Url::parse("http://h/").is_err());
    let c = Credentials { user: "u".into(), password: "hunter2".into(), allow_basic: false };
    assert!(!format!("{c:?}").contains("hunter2"));
    assert!(is_rtsp("rtsp://h") && is_rtsp("RTSPS://h") && !is_rtsp("http://h"));
}

#[test]
fn messages_are_taken_whole_and_bounded() {
    let mut b = b"$\x01\x00\x03abcRTSP/1.0 200 OK\r\nCSeq: 4\r\nContent-Length: 3\r\n\r\nxyzANNOUNCE rtsp://h/ RTSP/1.0\r\nCSeq: 9\r\n\r\n$\x00\x00\x05ab".to_vec();
    assert!(matches!(take_message(&mut b).unwrap(), Some(Incoming::Data(1, d)) if d == b"abc"));
    match take_message(&mut b).unwrap() {
        Some(Incoming::Reply(r)) => assert_eq!((r.status, r.cseq(), r.body.as_slice()), (200, Some(4), &b"xyz"[..])),
        x => panic!("{x:?}"),
    }
    assert!(matches!(take_message(&mut b).unwrap(), Some(Incoming::Request(m, 9)) if m == "ANNOUNCE"));
    assert!(take_message(&mut b).unwrap().is_none(), "a packet cut short waits for the rest");
    let mut big = b"RTSP/1.0 200 OK\r\n".to_vec();
    big.extend(std::iter::repeat_n(b'x', MAX_HEAD + 10));
    assert!(take_message(&mut big).is_err());
    let mut huge = b"RTSP/1.0 200 OK\r\nContent-Length: 99999999\r\n\r\n".to_vec();
    assert!(take_message(&mut huge).is_err());
    let mut bad = b"RTSP/1.0 200 OK\r\nContent-Length: -1\r\n\r\n".to_vec();
    assert!(take_message(&mut bad).is_err());
    let mut junk = b"\x00\x01garbage\r\n\r\n".to_vec();
    assert!(take_message(&mut junk).is_err());
}

/// FFmpeg 9.0.1's SDP for H.264 and mpeg4-generic AAC, as it published to work\m13\rtspserve.py.
const FFMPEG_SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=No Name\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\na=tool:libavformat 63.1.101\r\nm=video 0 RTP/AVP 96\r\na=framerate:25\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z2QAH6y0AoAt2AiAAAADAIAAABlHjBlQAA==,aO88sA==; profile-level-id=64001F\r\na=control:streamid=0\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/48000/2\r\na=fmtp:97 profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3; config=119056E500\r\na=control:streamid=1\r\n";

#[test]
fn ffmpegs_sdp_is_read_and_each_codec_planned_or_refused_by_name() {
    let s = parse_sdp(FFMPEG_SDP);
    assert_eq!(s.media.len(), 2);
    let v = plan(&s.media[0]).unwrap();
    assert_eq!((v.name, v.media.clock, v.media.control.as_str()), ("H.264", 90000, "streamid=0"));
    assert_eq!(&v.depack.params[..5], &[0, 0, 0, 1, 0x67]);
    let a = plan(&s.media[1]).unwrap();
    let asc = a.asc.unwrap();
    assert_eq!((a.name, asc.object, asc.rate, asc.channels, asc.frame), ("AAC", 2, 48000, 2, 1024));
    assert_eq!((a.depack.size_len, a.depack.index_len, a.depack.delta_len), (13, 3, 3));
    let s2 = parse_sdp("m=audio 0 RTP/AVP 0\r\nm=audio 0 RTP/AVP 8\r\nm=audio 0 RTP/AVP 98\r\na=rtpmap:98 MP4A-LATM/48000/2\r\na=fmtp:98 profile-level-id=1;cpresent=0;object=2;config=400024203fc0\r\nm=audio 0 RTP/AVP 99\r\na=rtpmap:99 opus/48000/2\r\nm=video 0 RTP/AVP 26\r\nm=audio 0 RTP/AVP 100\r\na=rtpmap:100 PCMU/16000/2\r\nm=video 0 RTP/AVP 101\r\na=rtpmap:101 H265/90000\r\na=fmtp:101 sprop-vps=QAEMAf//;sprop-sps=QgEB;sprop-pps=RAHA\r\n");
    let names: Vec<_> = s2.media.iter().map(|m| plan(m).map(|p| p.name).unwrap_or("refused")).collect();
    assert_eq!(names, ["G.711 mu-law", "G.711 A-law", "AAC (LATM)", "Opus", "refused", "refused", "HEVC"]);
    let l = plan(&s2.media[2]).unwrap().asc.unwrap();
    assert_eq!((l.object, l.rate, l.channels), (2, 44100, 2));
    assert!(plan(&s2.media[4]).err().unwrap().contains("payload type 26"));
    assert!(parse_sdp("m=video 0 RTP/AVP 96\r\nc=IN IP4 239.1.2.3/16\r\n").media[0].multicast);
}

#[test]
fn the_jitter_buffer_puts_packets_in_order_and_counts_losses_across_the_wrap() {
    let t = Instant::now();
    let mut j = rtp::Jitter::default();
    for s in [65533u16, 65535, 65534, 0, 2, 3] {
        j.push(s, vec![s as u8], t);
    }
    let mut got = Vec::new();
    while let Some((d, lost)) = j.pop(t, rtp::REORDER_WAIT) {
        got.push((d[0], lost));
    }
    // 1 is missing: what follows waits for it, then it is counted lost
    assert_eq!(got, [(253, 0), (254, 0), (255, 0), (0, 0)]);
    while let Some((d, lost)) = j.pop(t + Duration::from_millis(150), rtp::REORDER_WAIT) {
        got.push((d[0], lost));
    }
    assert_eq!(&got[4..], [(2, 1), (3, 0)]);
    assert_eq!((j.lost, j.received, j.expected()), (1, 6, 7));
    j.push(1, vec![1], t); // after its place was given up
    j.push(4, vec![4], t);
    j.push(4, vec![4], t);
    assert_eq!((j.late, j.repeated, j.lost), (1, 1, 1));
}

/// RTP packets of one access unit as FFmpeg sends H.264: small NAL units together in STAP-A, large ones in FU-A of
/// at most `mtu` octets, others alone; the delimiter left out (FFmpeg sends none).
fn h264_packets(au: &[u8], seq: &mut u16, ts: u32, pt: u8, mtu: usize) -> Vec<Vec<u8>> {
    let mut payloads: Vec<Vec<u8>> = Vec::new();
    let mut stap: Vec<u8> = Vec::new();
    for n in nal_units(au) {
        if n[0] & 0x1F == 9 {
            continue;
        }
        if n.len() <= 64 {
            if stap.len() + n.len() + 2 > mtu {
                payloads.push(std::mem::take(&mut stap));
            }
            if stap.is_empty() {
                stap.push((n[0] & 0x60) | 24);
            }
            stap.extend_from_slice(&(n.len() as u16).to_be_bytes());
            stap.extend_from_slice(n);
            continue;
        }
        if !stap.is_empty() {
            payloads.push(std::mem::take(&mut stap));
        }
        if n.len() <= mtu {
            payloads.push(n.to_vec());
            continue;
        }
        let chunks: Vec<&[u8]> = n[1..].chunks(mtu - 2).collect();
        for (i, c) in chunks.iter().enumerate() {
            let s = if i == 0 { 0x80 } else { 0 };
            let e = if i + 1 == chunks.len() { 0x40 } else { 0 };
            let mut p = vec![(n[0] & 0xE0) | 28, (n[0] & 0x1F) | s | e];
            p.extend_from_slice(c);
            payloads.push(p);
        }
    }
    if !stap.is_empty() {
        payloads.push(stap);
    }
    let k = payloads.len();
    payloads.into_iter().enumerate().map(|(i, p)| rtp_packet(pt, seq, ts, i + 1 == k, &p)).collect()
}

fn rtp_packet(pt: u8, seq: &mut u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80, pt | if marker { 0x80 } else { 0 }];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&(0x5EED_0000u32 | pt as u32).to_be_bytes());
    p.extend_from_slice(payload);
    *seq = seq.wrapping_add(1);
    p
}

fn nal_units(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(d.len(), |&n| n - 3);
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&d[s..e]);
        }
    }
    out
}

/// An access unit's NAL units without its delimiter (what is compared: the client puts one in, FFmpeg sends none).
fn nals_of(au: &[u8], hevc: bool) -> Vec<Vec<u8>> {
    nal_units(au).into_iter().filter(|n| if hevc { (n[0] >> 1) & 0x3F != 35 } else { n[0] & 0x1F != 9 }).map(<[u8]>::to_vec).collect()
}

#[test]
fn h264_fu_a_stap_a_and_single_units_give_the_access_unit_back() {
    let mut au = vec![0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 5, 0, 0, 1, 0x65];
    au.extend((0..5000).map(|i| (i % 251) as u8 | 1));
    au.extend_from_slice(&[0, 0, 1, 0x06, 9, 9]);
    let mut seq = 7;
    let pk = h264_packets(&au, &mut seq, 3000, 96, 1200);
    assert!(pk.len() >= 6);
    let mut d = rtp::Depack::new(rtp::Codec::H264);
    for p in &pk {
        d.push(&rtp::parse(p).unwrap(), 0);
    }
    let u = d.take();
    assert_eq!(u.len(), 1);
    assert!(u[0].key && !u[0].damaged && u[0].ts == 3000);
    assert_eq!(nals_of(&u[0].data, false), nals_of(&au, false));
    assert_eq!(&u[0].data[..6], &[0, 0, 0, 1, 9, 0xF0], "a delimiter first");
    // the first fragment lost: the slice is left out and the unit says damaged; the rest is there
    let mut d = rtp::Depack::new(rtp::Codec::H264);
    let fu = pk.iter().position(|p| p[12] & 0x1F == 28).unwrap();
    for (i, p) in pk.iter().enumerate() {
        if i != fu {
            d.push(&rtp::parse(p).unwrap(), u64::from(i == fu + 1));
        }
    }
    let u = d.take();
    assert_eq!(u.len(), 1);
    assert!(u[0].damaged && !u[0].key);
    assert_eq!(nals_of(&u[0].data, false).len(), 3, "SPS, PPS and the SEI: the IDR slice is gone");
    // the SDP's parameter sets go before an IDR that comes without its own
    let mut d = rtp::Depack::new(rtp::Codec::H264);
    d.params = vec![0, 0, 0, 1, 0x67, 7, 0, 0, 0, 1, 0x68, 8];
    for p in h264_packets(&[0, 0, 0, 1, 0x65, 1, 2, 3], &mut seq, 6000, 96, 1200) {
        d.push(&rtp::parse(&p).unwrap(), 0);
    }
    assert_eq!(nals_of(&d.take()[0].data, false), [vec![0x67, 7], vec![0x68, 8], vec![0x65, 1, 2, 3]]);
    // a picture whose marker was lost ends when the next time stamp comes
    let mut d = rtp::Depack::new(rtp::Codec::H264);
    d.push(&rtp::parse(&rtp_packet(96, &mut seq, 1, false, &[0x41, 1])).unwrap(), 0);
    d.push(&rtp::parse(&rtp_packet(96, &mut seq, 2, true, &[0x41, 2])).unwrap(), 0);
    assert_eq!(d.take().iter().map(|u| u.ts).collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn hevc_aggregation_and_fragmentation_units_give_the_access_unit_back() {
    let vps = vec![0x40, 0x01, 1, 2];
    let sps = vec![0x42, 0x01, 3, 4];
    let idr: Vec<u8> = [0x26u8, 0x01].into_iter().chain((0..3000).map(|i| (i % 200) as u8 | 1)).collect();
    let mut ap = vec![48 << 1, 1];
    for n in [&vps, &sps] {
        ap.extend_from_slice(&(n.len() as u16).to_be_bytes());
        ap.extend_from_slice(n);
    }
    let mut seq = 1;
    let mut pk = vec![rtp_packet(97, &mut seq, 90, false, &ap)];
    let chunks: Vec<&[u8]> = idr[2..].chunks(1000).collect();
    for (i, c) in chunks.iter().enumerate() {
        let mut p = vec![49 << 1, 1, 19 | if i == 0 { 0x80 } else { 0 } | if i + 1 == chunks.len() { 0x40 } else { 0 }];
        p.extend_from_slice(c);
        pk.push(rtp_packet(97, &mut seq, 90, i + 1 == chunks.len(), &p));
    }
    let mut d = rtp::Depack::new(rtp::Codec::Hevc);
    for p in &pk {
        d.push(&rtp::parse(p).unwrap(), 0);
    }
    let u = d.take();
    assert_eq!(u.len(), 1);
    assert!(u[0].key && !u[0].damaged);
    assert_eq!(nals_of(&u[0].data, true), [vps, sps, idr]);
    assert_eq!(&u[0].data[..7], &[0, 0, 0, 1, 0x46, 0x01, 0x50], "a delimiter first");
}

#[test]
fn aac_several_aus_to_a_packet_one_au_over_packets_and_latm() {
    let mut d = rtp::Depack::new(rtp::Codec::AacGeneric);
    // three AUs of 10, 20 and 30 octets: AU headers of 13 + 3 bits
    let mut p = vec![0, 48];
    for n in [10u16, 20, 30] {
        p.extend_from_slice(&(n << 3).to_be_bytes());
    }
    for (k, n) in [10usize, 20, 30].iter().enumerate() {
        p.extend(std::iter::repeat_n(k as u8 + 1, *n));
    }
    let mut seq = 0;
    d.push(&rtp::parse(&rtp_packet(97, &mut seq, 1000, true, &p)).unwrap(), 0);
    let u = d.take();
    assert_eq!(u.iter().map(|x| (x.ts, x.data.len(), x.data[0])).collect::<Vec<_>>(), [(1000, 10, 1), (2024, 20, 2), (3048, 30, 3)]);
    // one AU of 3000 octets over three packets, each with the AU header of its whole size (RFC 3640 3.2.3.1)
    let au: Vec<u8> = (0..3000).map(|i| i as u8).collect();
    for (i, part) in au.chunks(1200).enumerate() {
        let mut q = vec![0, 16];
        q.extend_from_slice(&(3000u16 << 3).to_be_bytes());
        q.extend_from_slice(part);
        d.push(&rtp::parse(&rtp_packet(97, &mut seq, 5000, i == 2, &q)).unwrap(), 0);
    }
    let u = d.take();
    assert_eq!(u.len(), 1);
    assert_eq!(u[0].data, au);
    // LATM: the payload length (0xFF octets and a last) then the frame
    let mut l = rtp::Depack::new(rtp::Codec::AacLatm);
    let frame: Vec<u8> = (0..300).map(|i| (i * 7) as u8).collect();
    let mut q = vec![0xFF, 45];
    q.extend_from_slice(&frame);
    l.push(&rtp::parse(&rtp_packet(98, &mut seq, 77, true, &q)).unwrap(), 0);
    assert_eq!(l.take()[0].data, frame);
    // ADTS made from the configuration: what reelport's ADTS reader reads back
    let a = rtp::asc(&mut rtp::Bits { d: &[0x11, 0x90], at: 0 }).unwrap();
    let h = crate::sound::mpa::adts_header(&rtp::adts(&a, 100)).unwrap();
    assert_eq!((h.object_type, h.rate, h.channel_config, h.size, h.header), (2, 48000, 2, 107, 7));
}

/// The pictures (pts, octets, keyframe) and sound frames (pts, octets) of a transport stream, and its sound's kind.
type Whole = (Vec<(i64, Vec<u8>, bool)>, Vec<(i64, Vec<u8>)>, Option<crate::mpeg::Es>);

fn read_all(data: &[u8]) -> Whole {
    let mut cur = Cursor::new(data.to_vec());
    let Ok(m) = crate::mpeg::read(&mut cur) else { return (Vec::new(), Vec::new(), None) };
    let mut pics = Vec::new();
    if let Some(vi) = m.streams.iter().position(|s| s.es.kind() == crate::mpeg::Kind::Video) {
        let mut v = crate::mpeg::VideoTrack::open(&m, vi);
        while let Ok(Some(a)) = v.next(&mut cur) {
            pics.push((a.au.pts.unwrap_or(-1), a.au.data, a.au.key));
        }
    }
    let mut frames = Vec::new();
    let mut es = None;
    if let Some(si) = m.streams.iter().position(|s| s.es.kind() == crate::mpeg::Kind::Audio) {
        es = Some(m.streams[si].es);
        let mut st = crate::mpeg::SoundTrack::open(&m, si);
        let mut cur = Cursor::new(data.to_vec());
        let mut last = -1920;
        while let Ok(Some((_, f))) = st.next(&mut cur) {
            last = f.pts.unwrap_or(last + 1920);
            frames.push((last, f.data));
        }
    }
    (pics, frames, es)
}

fn fixture() -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/t64-live.ts")).expect("fixtures/t64-live.ts")
}

fn adts_body(d: &[u8]) -> &[u8] {
    &d[crate::sound::mpa::adts_header(d).map_or(0, |h| h.header)..]
}

#[test]
fn the_transport_stream_made_holds_every_unit_as_it_came_opus_and_g711_too() {
    let (pics, frames, _) = read_all(&fixture());
    let mut m = mux::Mux::new(Some(mux::Video::H264), Some(mux::Sound::Adts));
    let mut out = Vec::new();
    for (i, (pts, d, key)) in pics.iter().enumerate() {
        m.picture(&mut out, d, *pts, *key);
        if let Some((t, f)) = frames.get(i) {
            m.sound(&mut out, f, *t);
        }
    }
    let (p2, f2, es) = read_all(&out);
    assert_eq!(es, Some(crate::mpeg::Es::Adts));
    assert_eq!(p2.len(), pics.len());
    for (a, b) in p2.iter().zip(&pics) {
        assert_eq!((a.0, a.2, nals_of(&a.1, false)), (b.0, b.2, nals_of(&b.1, false)));
    }
    let n = pics.len().min(frames.len());
    assert_eq!(f2.len(), n);
    assert!(f2.iter().zip(&frames).all(|(a, b)| a.0 == b.0 && a.1 == b.1));
    // Opus and G.711 after their control header, a packet a PES packet; one longer than 255 octets
    for (sound, es) in [(mux::Sound::Opus { channels: 2 }, crate::mpeg::Es::Opus), (mux::Sound::Ulaw, crate::mpeg::Es::Ulaw), (mux::Sound::Alaw, crate::mpeg::Es::Alaw)] {
        let mut m = mux::Mux::new(None, Some(sound));
        let mut out = Vec::new();
        let pk: Vec<Vec<u8>> = (0..20).map(|i| std::iter::once(0xFCu8).chain((0..(40 + i * 20)).map(|k| (k + i) as u8)).collect()).collect();
        for (i, p) in pk.iter().enumerate() {
            m.sound(&mut out, p, 90_000 + i as i64 * 1800);
        }
        let (_, f, got) = read_all(&out);
        assert_eq!(got, Some(es));
        let bodies: Vec<Vec<u8>> = f.iter().map(|(_, d)| d[crate::mpeg::control_frame(d).map_or(0, |x| x.0)..].to_vec()).collect();
        assert_eq!(bodies, pk, "{es:?}");
        assert_eq!(f.iter().map(|x| x.0).collect::<Vec<_>>(), (0..20).map(|i| 90_000 + i * 1800).collect::<Vec<_>>());
    }
}

#[test]
fn sound_only_opus_and_g711_are_cut_into_segments_with_every_packet_whole() {
    for (sound, rate) in [(mux::Sound::Opus { channels: 2 }, 1800i64), (mux::Sound::Ulaw, 5760), (mux::Sound::Alaw, 5760)] {
        let mut m = mux::Mux::new(None, Some(sound));
        let mut out = Vec::new();
        // 10 s of packets of 300 octets (two TS packets each: a cut inside one would break it)
        let n = (10 * 90_000 / rate) as usize;
        let pk: Vec<Vec<u8>> = (0..n).map(|i| std::iter::once(0xFCu8).chain((0..299).map(|k| (k + i) as u8)).collect()).collect();
        for (i, p) in pk.iter().enumerate() {
            m.sound(&mut out, p, 90_000 + i as i64 * rate);
        }
        let mut c = crate::tslive::Cutter::new();
        for chunk in out.chunks(1316) {
            c.feed(chunk).unwrap();
        }
        let segs = c.take();
        assert!(segs.len() >= 5, "{sound:?}: {} segments", segs.len());
        // every packet in the segments, whole, in order (the last segment may still be being made)
        let mut got = Vec::new();
        for sg in &segs {
            let (_, f, _) = read_all(&sg.data);
            got.extend(f.into_iter().map(|(_, d)| d[crate::mpeg::control_frame(&d).map_or(0, |x| x.0)..].to_vec()));
        }
        assert!(got.len() + 60 >= n && got[..] == pk[..got.len()], "{sound:?}: {} of {n}", got.len());
    }
    // the control: private data with no registration isn't taken for sound (no segment)
    let mut out = Vec::new();
    let mut m = mux::Mux::new(None, Some(mux::Sound::Ulaw));
    for i in 0..300 {
        m.sound(&mut out, &[1u8; 300], 90_000 + i * 5760);
    }
    let i = out.windows(4).position(|w| w == b"ULAW").unwrap();
    out[i..i + 4].copy_from_slice(b"XXXX");
    let mut c = crate::tslive::Cutter::new();
    c.feed(&out).unwrap();
    assert!(c.take().is_empty());
}

#[test]
fn depacketizers_take_random_packets_without_a_panic_and_hold_little() {
    crate::hls::tests::quiet_panics();
    let mut rng = Rng(0x00DD_BA11);
    let mut panics = 0;
    for codec in [rtp::Codec::H264, rtp::Codec::Hevc, rtp::Codec::AacGeneric, rtp::Codec::AacLatm, rtp::Codec::Opus, rtp::Codec::Pcmu] {
        let r = std::panic::catch_unwind(|| {
            let mut d = rtp::Depack::new(codec);
            d.donl = codec == rtp::Codec::Hevc;
            let mut rng = Rng(codec as u64 + 1);
            let mut seq = 0u16;
            for i in 0..5000u32 {
                let n = rng.below(1500);
                let mut payload: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                // types the depacketizers look for, often
                if !payload.is_empty() && rng.below(2) == 0 {
                    payload[0] = [24, 28, 0x7C, 48 << 1, 49 << 1, 0, 0xFF][rng.below(7)];
                }
                let p = rtp_packet(96, &mut seq, i / 3, rng.below(3) == 0, &payload);
                if let Some(pk) = rtp::parse(&p) {
                    d.push(&pk, (rng.below(5) == 0) as u64);
                }
                let _ = d.take();
            }
            d.flush();
        });
        panics += usize::from(r.is_err());
    }
    let _ = rng.next();
    assert_eq!(panics, 0);
}

// ---- a camera of this file's own on 127.0.0.1 ---------------------------------------------------------------------------
/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// The fixture as a camera sends it: pictures (pts, data) in decoding order and AAC frames (pts at 90 kHz, raw AU).
struct Media {
    pics: Vec<(i64, Vec<u8>)>,
    frames: Vec<(i64, Vec<u8>)>,
    first: i64,
    sdp: String,
}

fn media() -> &'static Media {
    static M: OnceLock<Media> = OnceLock::new();
    M.get_or_init(|| {
        let (pics, frames, _) = read_all(&fixture());
        let first = pics.iter().map(|p| p.0).min().unwrap();
        let h = crate::sound::mpa::adts_header(&frames[0].1).unwrap();
        let config: String = h.config().iter().map(|b| format!("{b:02X}")).collect();
        let nals = nal_units(&pics[0].1);
        let sps = nals.iter().find(|n| n[0] & 0x1F == 7).unwrap();
        let pps = nals.iter().find(|n| n[0] & 0x1F == 8).unwrap();
        let sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=t\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={},{}\r\na=control:track0\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/48000/{}\r\na=fmtp:97 streamtype=5;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config={config}\r\na=control:track1\r\n",
            rtp::base64_encode(sps),
            rtp::base64_encode(pps),
            h.channel_config
        );
        let frames = frames.into_iter().map(|(t, f)| (t, adts_body(&f).to_vec())).collect();
        Media { pics: pics.into_iter().map(|(t, d, _)| (t, d)).collect(), frames, first, sdp }
    })
}

#[derive(Clone, Default)]
struct Cfg {
    /// "digest", "digest-qop" (Digest and Basic offered) or "basic" (Basic only).
    auth: Option<&'static str>,
    refuse_tcp: bool,
    /// The session timeout (0: 60 s); the camera ends a session that sends no request for it and half a second more.
    timeout: u64,
    /// Packets sent on the first connection before the camera closes it.
    drop_after: Option<usize>,
    /// Media seconds after which the first connection sends nothing more (but stays open).
    quiet_after: Option<f64>,
    /// Per 10,000 packets: left out; swapped with the next of their track.
    loss: usize,
    reorder: usize,
    /// The sound sent this many media seconds late (the sender reports stay true).
    sound_late: f64,
    /// Media seconds a second (0: as fast as they go).
    speed: f64,
    /// Time stamps and sequence numbers wrap about 3 s in.
    wrap: bool,
    rtp_info: bool,
    no_sr: bool,
    mutate: Option<u64>,
    /// The SDP lists the sound only.
    sound_only: bool,
}

#[derive(Default)]
struct Log {
    methods: Vec<String>,
    keepalives: usize,
    rr: usize,
    connections: usize,
    timed_out: usize,
    auth_seen: Vec<String>,
    transports: Vec<String>,
    dropped: usize,
    requests_text: String,
}

struct Camera {
    port: u16,
    log: Arc<Mutex<Log>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

const USER: &str = "cam";
const PASS: &str = "tE5t-pw-13g";
const REALM: &str = "reelport test";

fn camera(cfg: Cfg) -> Camera {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    l.set_nonblocking(true).unwrap();
    let log = Arc::new(Mutex::new(Log::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let (lg, st) = (log.clone(), stop.clone());
    let _ = media();
    std::thread::spawn(move || {
        let mut n = 0usize;
        while !st.load(Ordering::Acquire) {
            match l.accept() {
                Ok((s, _)) => {
                    n += 1;
                    lg.lock().unwrap().connections += 1;
                    let (cfg, lg, st) = (cfg.clone(), lg.clone(), st.clone());
                    std::thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let mut c = Served { s, buf: Vec::new(), conn: n, rng: Rng(cfg.mutate.unwrap_or(7).wrapping_mul(31).wrapping_add(n as u64) | 1), cfg, log: lg, stop: st, nonce: String::new(), udp: Vec::new(), tcp_ch: Vec::new(), playing: false, last_req: Instant::now(), port };
                        c.nonce = format!("{:x}", c.rng.next());
                        let _ = c.run();
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    Camera { port, log, stop }
}

/// One connection to the camera.
struct Served {
    s: TcpStream,
    buf: Vec<u8>,
    conn: usize,
    rng: Rng,
    cfg: Cfg,
    log: Arc<Mutex<Log>>,
    stop: Arc<AtomicBool>,
    nonce: String,
    /// UDP per track: (RTP socket, RTCP socket, the client's RTP port).
    udp: Vec<(UdpSocket, UdpSocket, u16)>,
    tcp_ch: Vec<u8>,
    playing: bool,
    last_req: Instant,
    port: u16,
}

/// Mutation kinds (a case takes a few).
const M_REPLY_FLIP: u64 = 1;
const M_HUGE_LENGTH: u64 = 1 << 1;
const M_LONG_HEAD: u64 = 1 << 2;
const M_SDP_FLIP: u64 = 1 << 3;
const M_SDP_CUT: u64 = 1 << 4;
const M_TRANSPORT: u64 = 1 << 5;
const M_SESSION: u64 = 1 << 6;
const M_RTP_FLIP: u64 = 1 << 7;
const M_RTP_CUT: u64 = 1 << 8;
const M_FU: u64 = 1 << 9;
const M_STAP: u64 = 1 << 10;
const M_CHANNEL: u64 = 1 << 11;
const M_JUNK: u64 = 1 << 12;
const M_RTCP: u64 = 1 << 13;
const M_JUMPS: u64 = 1 << 14;
const M_REDIRECT: u64 = 1 << 15;
const M_AUTH: u64 = 1 << 16;
const M_REPEAT: u64 = 1 << 17;
const M_REQUEST: u64 = 1 << 18;
const M_NO_MARKER: u64 = 1 << 19;
const M_SHORT_BODY: u64 = 1 << 20;
const M_KINDS: u32 = 21;

impl Served {
    fn m(&self, k: u64) -> bool {
        self.cfg.mutate.is_some_and(|m| m & k != 0)
    }

    fn write(&mut self, d: &[u8]) -> std::result::Result<(), ()> {
        self.s.write_all(d).map_err(|_| ())
    }

    fn reply(&mut self, cseq: &str, status: &str, extra: &str, body: &str) -> std::result::Result<(), ()> {
        let mut t = format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{extra}").into_bytes();
        if !body.is_empty() {
            t.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        }
        t.extend_from_slice(b"\r\n");
        t.extend_from_slice(body.as_bytes());
        if self.m(M_REPLY_FLIP) && self.rng.below(3) == 0 {
            for _ in 0..1 + self.rng.below(6) {
                let i = self.rng.below(t.len());
                t[i] = self.rng.next() as u8;
            }
        }
        if self.m(M_JUNK) && self.rng.below(4) == 0 {
            t = (0..self.rng.below(3000)).map(|_| self.rng.next() as u8).collect();
        }
        self.write(&t)
    }

    /// Requests that came, answered (Err: the connection is over).
    fn requests(&mut self) -> std::result::Result<(), ()> {
        let _ = self.s.set_read_timeout(Some(Duration::from_millis(if self.playing { 1 } else { 10 })));
        let mut b = [0u8; 8192];
        match self.s.read(&mut b) {
            Ok(0) => return Err(()),
            Ok(n) => self.buf.extend_from_slice(&b[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return Err(()),
        }
        loop {
            if self.buf.first() == Some(&b'$') {
                if self.buf.len() < 4 {
                    return Ok(());
                }
                let n = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                if self.buf.len() < 4 + n {
                    return Ok(());
                }
                if self.buf.get(5) == Some(&201) {
                    self.log.lock().unwrap().rr += 1;
                }
                self.buf.drain(..4 + n);
                continue;
            }
            let Some(p) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else { return Ok(()) };
            let head = String::from_utf8_lossy(&self.buf[..p]).into_owned();
            self.buf.drain(..p + 4);
            self.request(&head)?;
        }
    }

    fn request(&mut self, head: &str) -> std::result::Result<(), ()> {
        self.last_req = Instant::now();
        let mut lines = head.lines();
        let first: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
        let (method, uri) = (first.first().copied().unwrap_or("").to_string(), first.get(1).copied().unwrap_or("").to_string());
        let h: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        let cseq = h.get("cseq").cloned().unwrap_or_default();
        {
            let mut l = self.log.lock().unwrap();
            l.methods.push(method.clone());
            l.requests_text.push_str(head);
            if self.playing && (method == "GET_PARAMETER" || method == "OPTIONS") {
                l.keepalives += 1;
            }
            if let Some(a) = h.get("authorization") {
                l.auth_seen.push(a.split_whitespace().next().unwrap_or("").to_string());
            }
        }
        if method == "OPTIONS" {
            return self.reply(&cseq, "200 OK", "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER\r\n", "");
        }
        if method == "TEARDOWN" {
            let _ = self.reply(&cseq, "200 OK", "", "");
            return Err(());
        }
        let auth = h.get("authorization").cloned().unwrap_or_default();
        let ok = match self.cfg.auth {
            None => true,
            Some("basic") => auth == format!("Basic {}", rtp::base64_encode(format!("{USER}:{PASS}").as_bytes())),
            Some(kind) => {
                let p = digest_params(auth.strip_prefix("Digest ").unwrap_or(""));
                let q = (kind == "digest-qop").then(|| (u32::from_str_radix(p.get("nc").map_or("0", |s| s.as_str()), 16).unwrap_or(0), p.get("cnonce").cloned().unwrap_or_default()));
                let want = digest_response("MD5", USER, REALM, PASS, &method, p.get("uri").map_or("", |s| s.as_str()), &self.nonce, q.as_ref().map(|(n, c)| (*n, c.as_str()))).unwrap();
                p.get("username").map(String::as_str) == Some(USER) && p.get("nonce") == Some(&self.nonce) && p.get("response") == Some(&want)
            }
        };
        if self.m(M_AUTH) && self.rng.below(3) == 0 {
            let junk = ["Digest", "Digest realm", "Digest nonce=\"", "Basic", "Digest algorithm=MD5-sess, nonce=x", "Digest algorithm=SHA-256, nonce=\"x\", stale=true", "Bearer x", ""][self.rng.below(8)];
            return self.reply(&cseq, "401 Unauthorized", &format!("WWW-Authenticate: {junk}\r\n"), "");
        }
        if !ok {
            let ch = match self.cfg.auth {
                Some("basic") => format!("WWW-Authenticate: Basic realm=\"{REALM}\"\r\n"),
                Some("digest-qop") => format!("WWW-Authenticate: Digest realm=\"{REALM}\", nonce=\"{}\", qop=\"auth\"\r\nWWW-Authenticate: Basic realm=\"{REALM}\"\r\n", self.nonce),
                _ => format!("WWW-Authenticate: Digest realm=\"{REALM}\", nonce=\"{}\"\r\nWWW-Authenticate: Basic realm=\"{REALM}\"\r\n", self.nonce),
            };
            return self.reply(&cseq, "401 Unauthorized", &ch, "");
        }
        match method.as_str() {
            "DESCRIBE" => {
                if self.m(M_REDIRECT) && self.rng.below(2) == 0 {
                    let loc = [uri.as_str(), "/other", "rtsp://127.0.0.1:1/x", "", "rtsps://h/x"][self.rng.below(5)].to_string();
                    return self.reply(&cseq, "302 Moved", &format!("Location: {loc}\r\n"), "");
                }
                if self.m(M_HUGE_LENGTH) && self.rng.below(2) == 0 {
                    return self.write(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 99999999\r\n\r\n").as_bytes());
                }
                if self.m(M_LONG_HEAD) && self.rng.below(2) == 0 {
                    let junk: String = (0..70_000).map(|i| if i % 70 == 69 { '\n' } else { 'x' }).collect();
                    return self.write(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{junk}").as_bytes());
                }
                if self.m(M_SHORT_BODY) && self.rng.below(2) == 0 {
                    return self.write(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 500\r\n\r\nv=0\r\n").as_bytes());
                }
                let mut sdp = media().sdp.clone().into_bytes();
                if self.m(M_SDP_FLIP) {
                    for _ in 0..1 + self.rng.below(20) {
                        let i = self.rng.below(sdp.len());
                        sdp[i] = [b'0', b'9', b'=', b';', b',', b'/', b' ', b'\n', self.rng.next() as u8][self.rng.below(9)];
                    }
                }
                if self.m(M_SDP_CUT) {
                    let n = self.rng.below(sdp.len());
                    sdp.truncate(n);
                }
                let mut sdp = String::from_utf8_lossy(&sdp).into_owned();
                if self.cfg.sound_only {
                    let at = sdp.find("m=video").unwrap_or(0);
                    let end = sdp.find("m=audio").unwrap_or(sdp.len());
                    sdp.replace_range(at..end, "");
                }
                let base = format!("Content-Type: application/sdp\r\nContent-Base: rtsp://127.0.0.1:{}/cam/\r\n", self.port);
                self.reply(&cseq, "200 OK", &base, &sdp)
            }
            "SETUP" => {
                let tr = h.get("transport").cloned().unwrap_or_default();
                self.log.lock().unwrap().transports.push(tr.clone());
                let timeout = if self.cfg.timeout == 0 { 60 } else { self.cfg.timeout };
                let mut session = format!("Session: 5E55{};timeout={timeout}\r\n", self.conn);
                if self.m(M_SESSION) {
                    session = ["Session: \r\n", "Session: x;timeout=0\r\n", "Session: x;timeout=99999999999999999999\r\n", "", "Session: ;;;;\r\n"][self.rng.below(5)].to_string();
                }
                if self.m(M_TRANSPORT) && self.rng.below(2) == 0 {
                    let t = ["", "Transport: RTP/AVP/TCP;unicast;interleaved=250-251\r\n", "Transport: RTP/AVP;multicast;destination=239.1.1.1\r\n", "Transport: RTP/AVP;unicast;server_port=99999-0\r\n", "Transport: RTP/AVP/TCP;interleaved=x\r\n"][self.rng.below(5)];
                    return self.reply(&cseq, "200 OK", &format!("{t}{session}"), "");
                }
                if tr.contains("RTP/AVP/TCP") {
                    if self.cfg.refuse_tcp {
                        return self.reply(&cseq, "461 Unsupported Transport", "", "");
                    }
                    let a: u8 = tr.split("interleaved=").nth(1).and_then(|x| x.split('-').next()).and_then(|x| x.trim().parse().ok()).unwrap_or(0);
                    self.tcp_ch.push(a);
                    self.reply(&cseq, "200 OK", &format!("Transport: RTP/AVP/TCP;unicast;interleaved={a}-{}\r\n{session}", a + 1), "")
                } else {
                    let cp: Vec<u16> = tr.split("client_port=").nth(1).unwrap_or("").split(';').next().unwrap_or("").split('-').filter_map(|x| x.trim().parse().ok()).collect();
                    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
                    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
                    b.set_nonblocking(true).unwrap();
                    let (pa, pb) = (a.local_addr().unwrap().port(), b.local_addr().unwrap().port());
                    let c0 = cp.first().copied().unwrap_or(9);
                    self.udp.push((a, b, c0));
                    self.reply(&cseq, "200 OK", &format!("Transport: RTP/AVP;unicast;client_port={c0}-{};server_port={pa}-{pb}\r\n{session}", c0.wrapping_add(1)), "")
                }
            }
            "PLAY" => {
                let (v, a) = self.bases();
                let info = if self.cfg.rtp_info {
                    format!("RTP-Info: url=rtsp://127.0.0.1:{p}/cam/track0;seq={};rtptime={},url=rtsp://127.0.0.1:{p}/cam/track1;seq={};rtptime={}\r\n", v.1, v.0.wrapping_add(media().first as u32), a.1, a.0.wrapping_add(to48(media().first)), p = self.port)
                } else {
                    String::new()
                };
                self.reply(&cseq, "200 OK", &format!("Session: 5E55{}\r\nRange: npt=now-\r\n{info}", self.conn), "")?;
                self.playing = true;
                Ok(())
            }
            _ => self.reply(&cseq, "200 OK", &format!("Session: 5E55{}\r\n", self.conn), ""),
        }
    }

    /// (time stamp base, first sequence number) for the video and the sound.
    fn bases(&self) -> ((u32, u16), (u32, u16)) {
        let f = media().first;
        if self.cfg.wrap {
            // the video's time stamps wrap 3 s in, the sound's 2.5 s in; sequence numbers after 150 and 100 packets
            ((0u32.wrapping_sub(f as u32).wrapping_sub(3 * 90_000), 65535 - 150), (0u32.wrapping_sub(to48(f)).wrapping_sub(120_000), 65535 - 100))
        } else {
            ((1000, 100), (5000, 30000))
        }
    }

    fn send(&mut self, k: usize, rtcp: bool, p: &[u8]) -> std::result::Result<(), ()> {
        // a sound-only camera: no pictures, and the sound on the one track set up
        let k = match (self.cfg.sound_only, k) {
            (true, 0) => return Ok(()),
            (true, _) => 0,
            _ => k,
        };
        if let Some(&ch) = self.tcp_ch.get(k) {
            let mut f = vec![b'$', ch + u8::from(rtcp)];
            f.extend_from_slice(&(p.len() as u16).to_be_bytes());
            f.extend_from_slice(p);
            return self.write(&f);
        }
        if let Some((a, b, cp)) = self.udp.get(k) {
            let _ = if rtcp { b.send_to(p, ("127.0.0.1", cp.wrapping_add(1))) } else { a.send_to(p, ("127.0.0.1", *cp)) };
        }
        Ok(())
    }

    fn sender_reports(&mut self, t: f64) -> std::result::Result<(), ()> {
        if self.cfg.no_sr {
            return Ok(());
        }
        let (v, a) = self.bases();
        let f = media().first;
        let ntp = 3_900_000_000.0 + t;
        let (sec, frac) = (ntp as u32, ((ntp - ntp.floor()) * 4_294_967_296.0) as u32);
        for (k, ts) in [(0usize, v.0.wrapping_add((f + (t * 90_000.0).round() as i64) as u32)), (1, a.0.wrapping_add(to48(f + (t * 90_000.0).round() as i64)))] {
            let mut p = vec![0x80, 200, 0, 6];
            p.extend_from_slice(&(0x5EED_0060u32 + k as u32).to_be_bytes());
            p.extend_from_slice(&sec.to_be_bytes());
            p.extend_from_slice(&frac.to_be_bytes());
            p.extend_from_slice(&ts.to_be_bytes());
            p.extend_from_slice(&[0; 8]);
            if self.m(M_RTCP) && self.rng.below(2) == 0 {
                let n = self.rng.below(p.len() + 1);
                p.truncate(n);
                if !p.is_empty() && self.rng.below(2) == 0 {
                    let i = self.rng.below(p.len());
                    p[i] = self.rng.next() as u8;
                }
            }
            self.send(k, true, &p)?;
        }
        Ok(())
    }

    /// The fixture as RTP with each packet's send time (media seconds), in sending order.
    fn schedule(&mut self) -> Vec<(f64, usize, Vec<u8>)> {
        let m = media();
        let ((vb, mut vs), (ab, mut aseq)) = self.bases();
        let mut ev = Vec::new();
        for (i, (pts, au)) in m.pics.iter().enumerate() {
            for p in h264_packets(au, &mut vs, vb.wrapping_add(*pts as u32), 96, 400) {
                ev.push((i as f64 / 30.0, 0, p));
            }
        }
        for (pts, au) in &m.frames {
            let mut p = vec![0, 16];
            p.extend_from_slice(&((au.len() as u16) << 3).to_be_bytes());
            p.extend_from_slice(au);
            ev.push(((pts - m.first) as f64 / 90_000.0 + self.cfg.sound_late, 1, rtp_packet(97, &mut aseq, ab.wrapping_add(to48(*pts)), true, &p)));
        }
        ev.sort_by(|a, b| a.0.total_cmp(&b.0));
        // losses and swaps (never a track's first or last 5 packets: a loss there can't be seen)
        let count = |k: usize| ev.iter().filter(|e| e.1 == k).count();
        let n = [count(0), count(1)];
        let mut seen = [0usize; 2];
        let mut out: Vec<(f64, usize, Vec<u8>)> = Vec::new();
        let mut held: [Option<(f64, usize, Vec<u8>)>; 2] = [None, None];
        for e in ev {
            let k = e.1;
            seen[k] += 1;
            let edge = seen[k] <= 5 || seen[k] + 5 > n[k];
            if !edge && self.cfg.loss > 0 && self.rng.below(10_000) < self.cfg.loss {
                self.log.lock().unwrap().dropped += 1;
                continue;
            }
            if !edge && held[k].is_none() && self.cfg.reorder > 0 && self.rng.below(10_000) < self.cfg.reorder {
                held[k] = Some(e);
                continue;
            }
            out.push(e);
            if let Some(h) = held[k].take() {
                out.push((out.last().unwrap().0, h.1, h.2));
            }
        }
        out
    }

    fn mutate_packet(&mut self, p: &mut Vec<u8>) -> bool {
        if self.m(M_RTP_FLIP) && self.rng.below(20) == 0 {
            for _ in 0..1 + self.rng.below(4) {
                let i = self.rng.below(p.len());
                p[i] = self.rng.next() as u8;
            }
        }
        if self.m(M_RTP_CUT) && self.rng.below(20) == 0 {
            let n = self.rng.below(p.len() + 1);
            p.truncate(n);
        }
        if self.m(M_FU) && p.len() > 13 && p[12] & 0x1F == 28 && p[13] & 0xC0 != 0 && self.rng.below(3) == 0 {
            return false;
        }
        if self.m(M_STAP) && p.len() > 15 && p[12] & 0x1F == 24 {
            let i = 13 + self.rng.below(p.len() - 14);
            p[i] = 0xFF;
        }
        if self.m(M_JUMPS) && p.len() >= 12 && self.rng.below(30) == 0 {
            let r = self.rng.next();
            p[2..8].copy_from_slice(&r.to_be_bytes()[..6]);
        }
        if self.m(M_NO_MARKER) && p.len() > 1 {
            p[1] &= 0x7F;
        }
        true
    }

    fn run(&mut self) -> std::result::Result<(), ()> {
        while !self.playing {
            if self.stop.load(Ordering::Acquire) {
                return Err(());
            }
            self.requests()?;
        }
        let ev = self.schedule();
        let t0 = Instant::now();
        let mut next_sr = 0.0;
        let mut sent = 0usize;
        let mut i = 0;
        let timeout = Duration::from_secs(if self.cfg.timeout == 0 { 60 } else { self.cfg.timeout }) + Duration::from_millis(500);
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(());
            }
            self.requests()?;
            if self.last_req.elapsed() > timeout {
                self.log.lock().unwrap().timed_out += 1;
                let _ = self.s.shutdown(std::net::Shutdown::Both);
                return Err(());
            }
            for (_, b, _) in &self.udp {
                let mut x = [0u8; 1500];
                while let Ok((n, _)) = b.recv_from(&mut x) {
                    if n > 1 && x[1] == 201 {
                        self.log.lock().unwrap().rr += 1;
                    }
                }
            }
            let now = if self.cfg.speed > 0.0 { t0.elapsed().as_secs_f64() * self.cfg.speed } else { f64::MAX };
            if self.cfg.quiet_after.is_some_and(|q| self.conn == 1 && now.min(ev.get(i).map_or(0.0, |e| e.0)) >= q) {
                continue;
            }
            let mut burst = 0;
            while i < ev.len() && ev[i].0 <= now && burst < 64 {
                if ev[i].0 >= next_sr {
                    self.sender_reports(next_sr)?;
                    next_sr += 0.25;
                }
                if self.cfg.drop_after.is_some_and(|d| self.conn == 1 && sent >= d) {
                    let _ = self.s.shutdown(std::net::Shutdown::Both);
                    return Err(());
                }
                let (k, mut p) = (ev[i].1, ev[i].2.clone());
                i += 1;
                burst += 1;
                if !self.mutate_packet(&mut p) {
                    continue;
                }
                if self.m(M_CHANNEL) && self.rng.below(40) == 0 {
                    let junk = [vec![b'$', 200, 0, 4, 1, 2, 3, 4], vec![b'$', 0, 0, 0], vec![b'$', 1, 0xFF, 0xFF, 1, 2]][self.rng.below(3)].clone();
                    self.write(&junk)?;
                }
                if self.m(M_REQUEST) && self.rng.below(100) == 0 {
                    self.write(b"SET_PARAMETER rtsp://127.0.0.1/ RTSP/1.0\r\nCSeq: 77\r\n\r\n")?;
                }
                if self.m(M_REPEAT) && self.rng.below(5) == 0 {
                    self.send(k, false, &p)?;
                }
                self.send(k, false, &p)?;
                sent += 1;
            }
            if i >= ev.len() || (self.cfg.speed > 0.0 && burst == 0) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// A 90 kHz time as a 48 kHz time stamp.
fn to48(t: i64) -> u32 {
    ((t as i128 * 8 + 7) / 15) as u32
}

fn switches() -> Switches {
    Switches { answer_timeout: Some(Duration::from_millis(1500)), reconnect_waits: Some(vec![100, 200]), ..Default::default() }
}

/// What a playback read: its transport stream, the stats, and the local addresses of its UDP sockets.
struct Played {
    ts: Vec<u8>,
    st: Stats,
    udp_local: Vec<SocketAddr>,
}

/// Reads `url` until `want` pictures came (and 300 ms more, for the sound sent after the last picture), or `limit`.
fn play(url: &str, creds: Option<Credentials>, sw: Switches, want: usize, limit: Duration) -> Result<Played> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut s = Stream::open_with(url, creds.map(Arc::new), stop.clone(), sw)?;
    let udp_local = s.tracks.iter().filter_map(|t| t.udp.as_ref()).flat_map(|u| [u.0.local_addr().unwrap(), u.1.local_addr().unwrap()]).collect();
    let st2 = stop.clone();
    let watchdog = std::thread::spawn(move || {
        let t0 = Instant::now();
        while t0.elapsed() < limit && !st2.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }
        st2.store(true, Ordering::Release);
    });
    let mut ts = Vec::new();
    let mut b = vec![0u8; 65536];
    let mut pics = 0;
    let mut drained = false;
    let mut video_done = false;
    loop {
        if pics >= want && !drained {
            drained = true;
            let st3 = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                st3.store(true, Ordering::Release);
            });
        }
        match s.read(&mut b) {
            Ok(n) => {
                // a picture past `want` (in the 300 ms more) and the video after it are left out
                for p in b[..n].chunks(188) {
                    let video = p.len() == 188 && (((p[1] as u16 & 0x1F) << 8) | p[2] as u16) == mux::VIDEO_PID;
                    if video && p[1] & 0x40 != 0 {
                        if pics >= want {
                            video_done = true;
                        } else {
                            pics += 1;
                        }
                    }
                    if !(video && video_done) {
                        ts.extend_from_slice(p);
                    }
                }
            }
            Err(e) => {
                if ts.is_empty() && !e.contains("closing") {
                    stop.store(true, Ordering::Release);
                    let _ = watchdog.join();
                    return Err(e);
                }
                break;
            }
        }
    }
    stop.store(true, Ordering::Release);
    let _ = watchdog.join();
    let st = s.stats.lock().unwrap().clone();
    Ok(Played { ts, st, udp_local })
}

/// Every picture and sound frame the fixture's, the same octets, at the fixture's times against the first picture
/// (pictures within 1 tick of 90 kHz, sound within 3: the 48 kHz time stamps round): (pictures, sound frames) compared.
fn check_exact(ts: &[u8], what: &str) -> (usize, usize) {
    let m = media();
    let (pics, frames, es) = read_all(ts);
    assert_eq!(es, Some(crate::mpeg::Es::Adts), "{what}");
    assert_eq!(pics.len(), m.pics.len(), "{what}: pictures");
    let (p0, f0) = (pics[0].0, m.pics[0].0);
    for (i, (a, b)) in pics.iter().zip(&m.pics).enumerate() {
        assert_eq!(nals_of(&a.1, false), nals_of(&b.1, false), "{what}: picture {i}");
        assert!((a.0 - p0 - (b.0 - f0)).abs() <= 1, "{what}: picture {i} at {} against {}", a.0 - p0, b.0 - f0);
    }
    // the sound: every frame from the first that came (a frame sent before the first picture may be before it)
    let start = m.frames.iter().position(|f| adts_body(&frames[0].1) == f.1.as_slice()).expect("the first sound frame is the fixture's");
    assert!(start <= 2, "{what}: the sound starts at the fixture's frame {start}");
    assert_eq!(frames.len() + start, m.frames.len(), "{what}: sound frames");
    let mut worst = 0;
    for (i, (a, b)) in frames.iter().zip(&m.frames[start..]).enumerate() {
        assert_eq!(adts_body(&a.1), b.1.as_slice(), "{what}: sound frame {i}");
        worst = worst.max((a.0 - p0 - (b.0 - f0)).abs());
    }
    assert!(worst <= 3, "{what}: lip sync off by {worst} ticks of 90 kHz");
    (pics.len(), frames.len())
}

#[test]
fn over_tcp_every_picture_and_sound_frame_comes_back_in_sync() {
    let c = camera(Cfg::default());
    let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), media().pics.len(), Duration::from_secs(20)).unwrap();
    let n = check_exact(&p.ts, "tcp");
    println!("tcp: {} pictures, {} sound frames exact; {:?}", n.0, n.1, p.st);
    assert_eq!((p.st.transport, p.st.lost, p.st.damaged_pictures, p.st.lip_sync, p.st.auth), ("tcp", 0, 0, "sender reports", "none"));
    let log = c.log.lock().unwrap();
    assert_eq!(&log.methods[..5], ["OPTIONS", "DESCRIBE", "SETUP", "SETUP", "PLAY"]);
    assert!(log.transports.iter().all(|t| t.starts_with("RTP/AVP/TCP;unicast;interleaved=")));
}

#[test]
fn time_stamps_and_sequence_numbers_that_wrap_change_nothing() {
    let c = camera(Cfg { wrap: true, ..Default::default() });
    let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), media().pics.len(), Duration::from_secs(20)).unwrap();
    let n = check_exact(&p.ts, "wrap");
    println!("wrap: {} pictures, {} sound frames exact", n.0, n.1);
    assert_eq!(p.st.lost, 0);
}

#[test]
fn over_udp_when_tcp_is_refused_on_the_connections_own_address() {
    let c = camera(Cfg { refuse_tcp: true, speed: 4.0, wrap: true, ..Default::default() });
    let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), media().pics.len(), Duration::from_secs(20)).unwrap();
    assert_eq!(p.st.transport, "udp");
    let n = check_exact(&p.ts, "udp");
    println!("udp: {} pictures, {} sound frames exact, sockets {:?}", n.0, n.1, p.udp_local);
    assert_eq!(p.udp_local.len(), 4);
    assert!(p.udp_local.iter().all(|a| a.ip() == IpAddr::from([127, 0, 0, 1])), "{:?}", p.udp_local);
    let log = c.log.lock().unwrap();
    assert!(log.transports.iter().any(|t| t.starts_with("RTP/AVP;unicast;client_port=")), "{:?}", log.transports);
    // the sockets: on the given address, an even port and the next when the system gives one
    let (a, b) = udp_pair(IpAddr::from([127, 0, 0, 1])).unwrap();
    assert_eq!((a.local_addr().unwrap().ip(), b.local_addr().unwrap().ip()), (IpAddr::from([127, 0, 0, 1]), IpAddr::from([127, 0, 0, 1])));
}

#[test]
fn lip_sync_comes_from_the_sender_reports_or_rtp_info_and_by_arrival_it_is_off() {
    // the sound sent 1 s late at twice real time: by when packets arrive it is placed about 0.5 s late
    let cfg = Cfg { sound_late: 1.0, speed: 2.0, ..Default::default() };
    let url = |c: &Camera| format!("rtsp://127.0.0.1:{}/cam", c.port);
    let offset = |ts: &[u8]| {
        let m = media();
        let (pics, frames, _) = read_all(ts);
        let start = m.frames.iter().position(|f| adts_body(&frames[0].1) == f.1.as_slice()).unwrap();
        ((frames[0].0 - pics[0].0) - (m.frames[start].0 - m.pics[0].0)) as f64 / 90.0
    };
    let c = camera(cfg.clone());
    let sr = play(&url(&c), None, switches(), 60, Duration::from_secs(10)).unwrap();
    let c = camera(Cfg { rtp_info: true, no_sr: true, ..cfg.clone() });
    let info = play(&url(&c), None, switches(), 60, Duration::from_secs(10)).unwrap();
    let c = camera(Cfg { no_sr: true, ..cfg });
    let arrival = play(&url(&c), None, switches(), 60, Duration::from_secs(10)).unwrap();
    let (a, b, d) = (offset(&sr.ts), offset(&info.ts), offset(&arrival.ts));
    println!("sound against the fixture's place: sender reports {a:.1} ms, RTP-Info {b:.1} ms, by arrival (the control) {d:.1} ms");
    assert_eq!((sr.st.lip_sync, info.st.lip_sync, arrival.st.lip_sync), ("sender reports", "rtp-info", "arrival"));
    assert!(a.abs() <= 0.1 && b.abs() <= 0.1, "{a} {b}");
    assert!(d > 300.0, "the control: by arrival the sound should be placed late ({d} ms)");
}

#[test]
fn digest_and_basic_as_the_camera_asks_and_no_password_in_any_error() {
    let creds = |p: &str, basic: bool| Some(Credentials { user: USER.into(), password: p.into(), allow_basic: basic });
    let go = |c: &Camera, cr: Option<Credentials>| play(&format!("rtsp://127.0.0.1:{}/cam", c.port), cr, switches(), 3, Duration::from_secs(8));
    for kind in ["digest", "digest-qop"] {
        let c = camera(Cfg { auth: Some(kind), ..Default::default() });
        assert_eq!(go(&c, None).err().unwrap(), AUTH_NEEDED);
        assert_eq!(go(&c, creds(PASS, false)).unwrap().st.auth, "digest MD5", "{kind}");
        let e = go(&c, creds("wrong-pw-x", false)).err().unwrap();
        assert_eq!(e, AUTH_WRONG);
        assert_eq!(crate::net::code_of(&e), Some(crate::session::RP_E_AUTH));
        // in the address
        let p = play(&format!("rtsp://{USER}:{PASS}@127.0.0.1:{}/cam", c.port), None, switches(), 3, Duration::from_secs(8)).unwrap();
        assert_eq!(p.st.auth, "digest MD5");
        let log = c.log.lock().unwrap();
        assert!(!log.auth_seen.iter().any(|a| a == "Basic"), "Digest offered: Basic never sent");
        assert!(!log.requests_text.contains(PASS), "the password never sent readable");
        assert!(!p.st.json().contains(PASS));
    }
    // a camera that takes only Basic: refused by name until the user agreed
    let c = camera(Cfg { auth: Some("basic"), ..Default::default() });
    assert_eq!(go(&c, None).err().unwrap(), format!("{AUTH_NEEDED}: {AUTH_BASIC}"));
    assert_eq!(go(&c, creds(PASS, false)).err().unwrap(), AUTH_BASIC);
    assert!(c.log.lock().unwrap().auth_seen.is_empty(), "nothing sent before the user agreed");
    assert_eq!(go(&c, creds(PASS, true)).unwrap().st.auth, "basic");
    assert_eq!(go(&c, creds("wrong-pw-y", true)).err().unwrap(), AUTH_WRONG);
}

#[test]
fn keep_alives_hold_the_session_past_its_timeout_and_without_them_the_camera_ends_it() {
    // a 2 s session timeout, the fixture over 4.8 s; no reconnects
    let sw = Switches { reconnect_waits: Some(vec![]), ..switches() };
    let c = camera(Cfg { timeout: 2, speed: 1.25, ..Default::default() });
    let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, sw.clone(), usize::MAX, Duration::from_millis(5500)).unwrap();
    let (kept, timed_out, seen) = {
        let l = c.log.lock().unwrap();
        (l.keepalives, l.timed_out, l.methods.iter().filter(|m| *m == "GET_PARAMETER").count())
    };
    let c2 = camera(Cfg { timeout: 2, speed: 1.25, ..Default::default() });
    let q = play(&format!("rtsp://127.0.0.1:{}/cam", c2.port), None, Switches { no_keepalive: true, ..sw }, usize::MAX, Duration::from_millis(5500));
    let control = c2.log.lock().unwrap().timed_out;
    println!("keep-alives: {} sent ({kept} seen, {seen} GET_PARAMETER), sessions timed out {timed_out}; the control (none sent): timed out {control}, {:?}", p.st.keepalives, q.as_ref().map(|x| (x.st.state, x.st.last_error.clone())));
    assert!(p.st.keepalives >= 4 && kept >= 4 && seen >= 4 && timed_out == 0);
    assert_eq!(read_all(&p.ts).0.len(), media().pics.len(), "it played to the end");
    assert_eq!(control, 1, "the control: no keep-alive, the camera ends the session");
}

#[test]
fn a_dropped_connection_and_a_camera_gone_quiet_are_reconnected() {
    let c = camera(Cfg { drop_after: Some(200), speed: 4.0, ..Default::default() });
    let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), 150, Duration::from_secs(20)).unwrap();
    let (pics, _, _) = read_all(&p.ts);
    let jump = pics.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap();
    println!("dropped: {} reconnect(s), {} connections, {} pictures, the times jump {:.1} s at the new run", p.st.reconnects, c.log.lock().unwrap().connections, pics.len(), jump as f64 / 90_000.0);
    assert_eq!((p.st.reconnects, c.log.lock().unwrap().connections, p.st.state), (1, 2, "playing"));
    assert!(jump >= RECONNECT_JUMP, "a new run after the reconnect");
    // the camera keeps the connection but sends nothing after 1 s: SILENCE later it is reconnected
    let t0 = Instant::now();
    let c = camera(Cfg { quiet_after: Some(1.0), speed: 4.0, ..Default::default() });
    let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), 150, Duration::from_secs(20)).unwrap();
    println!("quiet: {} reconnect(s) after {:.1} s, {} pictures", p.st.reconnects, t0.elapsed().as_secs_f64(), read_all(&p.ts).0.len());
    assert_eq!((p.st.reconnects, c.log.lock().unwrap().connections), (1, 2));
    assert!(p.st.last_error.starts_with(STOPPED), "{}", p.st.last_error);
    // the camera gone for good: given up after the waits, said so
    let c = camera(Cfg { drop_after: Some(50), ..Default::default() });
    let port = c.port;
    drop(c);
    std::thread::sleep(Duration::from_millis(50));
    let e = play(&format!("rtsp://127.0.0.1:{port}/cam"), None, switches(), 1000, Duration::from_secs(10));
    assert!(e.is_err() || e.unwrap().st.state == "lost");
}

#[test]
fn a_lost_camera_is_told_to_the_reader_before_the_reconnect_waits() {
    // so the segment being cut goes out at once and its pictures play while the camera is reconnected
    let c = camera(Cfg { drop_after: Some(200), speed: 4.0, ..Default::default() });
    let stop = Arc::new(AtomicBool::new(false));
    let mut s = Stream::open_with(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, stop.clone(), switches()).unwrap();
    let mut b = vec![0u8; 65536];
    let t0 = Instant::now();
    let mut last = t0;
    let mut told = None;
    while t0.elapsed() < Duration::from_secs(10) {
        let n = s.read(&mut b).unwrap();
        if n == 0 {
            assert!(s.take_broke(), "0 octets only for a lost camera");
            told = Some(Instant::now());
            break;
        }
        assert!(!s.take_broke());
        last = Instant::now();
    }
    let told = told.expect("the drop was told");
    let n = s.read(&mut b).unwrap();
    let back = Instant::now();
    println!("lost: told {:.0} ms after the last octets, octets again {:.0} ms after", (told - last).as_secs_f64() * 1000.0, (back - told).as_secs_f64() * 1000.0);
    assert!(n > 0 && told - last < Duration::from_millis(200));
    // switches(): the first wait is 100 ms
    assert!(back - told >= Duration::from_millis(100), "the reconnect's first wait comes after the reader was told");
    assert_eq!(s.stats().reconnects, 1);
    stop.store(true, Ordering::Release);
}

#[test]
fn losses_and_reordering_are_counted_exactly() {
    // read to the end (1.5 s at 4 times real time): every loss the camera made is behind a packet that came. A machine busy
    // with other work may not get there in 3.5 s: it gets longer, and the count has to be exact all the same
    let mut ended = None;
    for limit in [3500, 10_000] {
        let c = camera(Cfg { loss: 200, reorder: 300, speed: 4.0, ..Default::default() });
        let p = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), usize::MAX, Duration::from_millis(limit)).unwrap();
        let dropped = c.log.lock().unwrap().dropped as u64;
        println!("2 % lost, 3 % swapped: the camera dropped {dropped}, counted lost {}, late {}, damaged pictures {}", p.st.lost, p.st.late, p.st.damaged_pictures);
        let whole = p.st.lost == dropped;
        ended = Some((p, dropped));
        if whole {
            break;
        }
    }
    let (p, dropped) = ended.unwrap();
    assert!(dropped > 5);
    assert_eq!(p.st.lost, dropped);
    assert_eq!(p.st.late, 0, "swapped packets are put back in order, not late");
    // the control: none dropped, none counted
    let c = camera(Cfg { reorder: 300, speed: 4.0, ..Default::default() });
    let q = play(&format!("rtsp://127.0.0.1:{}/cam", c.port), None, switches(), media().pics.len(), Duration::from_secs(20)).unwrap();
    assert_eq!((q.st.lost, q.st.late, c.log.lock().unwrap().dropped), (0, 0, 0));
    check_exact(&q.ts, "reordered");
}

/// This process's private memory now, MB.
fn private_mb() -> f64 {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        sizes: [usize; 8],
        private: usize,
    }
    windows_api! {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        }
    }
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    // SAFETY: this process's counters into a PROCESS_MEMORY_COUNTERS_EX-shaped struct of the size given
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.private as f64 / 1e6
}

/// One hostile case: (panicked, seconds it took).
fn hostile_case(mutate: Option<u64>, panic: bool, refuse_tcp: bool) -> (bool, f64) {
    let c = camera(Cfg { mutate, refuse_tcp, ..Default::default() });
    let url = format!("rtsp://127.0.0.1:{}/cam", c.port);
    let t0 = Instant::now();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let sw = Switches { panic, answer_timeout: Some(Duration::from_millis(500)), reconnect_waits: Some(vec![20]), ..Default::default() };
        let creds = Some(Arc::new(Credentials { user: USER.into(), password: PASS.into(), allow_basic: true }));
        let stop = Arc::new(AtomicBool::new(false));
        let st2 = stop.clone();
        let w = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            st2.store(true, Ordering::Release);
        });
        if let Ok(mut s) = Stream::open_with(&url, creds, stop.clone(), sw) {
            let mut b = vec![0u8; 65536];
            while s.read(&mut b).is_ok() {}
        }
        stop.store(true, Ordering::Release);
        let _ = w.join();
    }));
    (r.is_err(), t0.elapsed().as_secs_f64())
}

#[test]
fn a_mutation_loop_over_replies_sdps_and_packets_never_panics_or_hangs() {
    let _ = media();
    let cases: usize = std::env::var("REELPORT_TEST_RTSP_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
    let before = private_mb();
    let t0 = Instant::now();
    // 4 at a time
    let results: Vec<(bool, f64)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..4)
            .map(|w| {
                sc.spawn(move || {
                    crate::hls::tests::quiet_panics();
                    let mut out = Vec::new();
                    let mut i = w;
                    while i < cases {
                        let mut rng = Rng(i as u64 * 0x9E37_79B9 + 1);
                        let mut m = 0u64;
                        for _ in 0..1 + rng.below(3) {
                            m |= 1 << rng.below(M_KINDS as usize);
                        }
                        let refuse = rng.below(3) == 0;
                        let (p, secs) = hostile_case(Some(m), false, refuse);
                        if secs > 3.0 {
                            println!("slow case {i}: mutations {m:#x}, refuse tcp {refuse}, {secs:.2} s");
                        }
                        out.push((p, secs));
                        i += 4;
                    }
                    out
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let grew = private_mb() - before;
    let panics = results.iter().filter(|r| r.0).count();
    let worst = results.iter().map(|r| r.1).fold(0.0, f64::max);
    let hangs = results.iter().filter(|r| r.1 > 3.0).count();
    // the control: a planted panic at the first packet, every case
    crate::hls::tests::quiet_panics();
    let control: Vec<(bool, f64)> = (0..8).map(|i| hostile_case(None, true, i % 2 == 1)).collect();
    let caught = control.iter().filter(|r| r.0).count();
    println!("RTSP mutation loop: {cases} cases in {:.1} s, {panics} panics, {hangs} over 3 s (worst {worst:.2} s), private memory {grew:+.0} MB; the control: {caught} of 8 planted panics caught", t0.elapsed().as_secs_f64());
    assert_eq!((panics, hangs), (0, 0));
    assert!(grew < 300.0, "memory grew {grew} MB");
    assert_eq!(caught, 8, "the control: a planted panic is counted every time");
}

#[test]
#[cfg_attr(not(windows), ignore = "needs Windows' own AAC decoder")]
fn a_sound_only_camera_is_read_on_through_its_segments() {
    let c = camera(Cfg { sound_only: true, speed: 1.0, ..Default::default() });
    let url = format!("rtsp://127.0.0.1:{}/cam", c.port);
    let mut s = crate::hls::Sound::open(std::path::Path::new(&url), None).unwrap();
    let t0 = Instant::now();
    let mut last = 0;
    let mut n = 0;
    while t0.elapsed() < Duration::from_secs(3) {
        match s.next() {
            Ok(Some((pos, _))) => {
                last = pos;
                n += 1;
            }
            other => panic!("{other:?} after {n} frames"),
        }
    }
    println!("sound only: {n} frames in 3 s, the last at {:.2} s", last as f64 / 48_000.0);
    assert!(n > 100, "{n} frames");
    // the player's sound track takes it as live (no length to stop at): it stopped after the first segment before
    let t = crate::sound::Track::open_hls(std::path::Path::new(&url), None).unwrap();
    assert!(t.is_live(), "a sound-only camera is live");
}

/// A server of this test's own that asks every request to sign in (Digest, and Basic) and keeps each Authorization
/// header it is sent, or, given `to`, answers OPTIONS and redirects DESCRIBE there. Its port.
fn sign_in_server(to: Option<String>, seen: Arc<Mutex<Vec<String>>>) -> u16 {
    use std::io::{BufRead, BufReader};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (seen, to) = (seen.clone(), to.clone());
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut w = s.try_clone().unwrap();
                let mut r = BufReader::new(s);
                loop {
                    let mut head = Vec::new();
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if line == "\r\n" {
                            break;
                        }
                        head.push(line);
                    }
                    let cseq = head.iter().find_map(|h| h.strip_prefix("CSeq:")).map(|v| v.trim().to_string()).unwrap_or_default();
                    if let Some(a) = head.iter().find(|h| h.to_ascii_lowercase().starts_with("authorization:")) {
                        seen.lock().unwrap().push(a.trim().to_string());
                    }
                    let answer = match (&to, head[0].split(' ').next()) {
                        (Some(_), Some("OPTIONS")) => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: OPTIONS, DESCRIBE\r\n\r\n"),
                        (Some(to), _) => format!("RTSP/1.0 302 Moved\r\nCSeq: {cseq}\r\nLocation: {to}\r\n\r\n"),
                        (None, _) => format!("RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\nWWW-Authenticate: Digest realm=\"elsewhere\", nonce=\"n0nce\"\r\nWWW-Authenticate: Basic realm=\"elsewhere\"\r\n\r\n"),
                    };
                    if w.write_all(answer.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

#[test]
fn a_password_given_for_a_camera_is_not_offered_to_another_host_it_redirects_to() {
    // the password from the player's box (rp_set_credentials), Basic allowed: the worst case
    let creds = || Some(Arc::new(Credentials { user: "viewer".into(), password: "pw-not-for-elsewhere".into(), allow_basic: true }));
    let open = |to: String| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let p2 = sign_in_server(None, seen.clone());
        let p1 = sign_in_server(Some(to.replace("{P2}", &p2.to_string())), Arc::new(Mutex::new(Vec::new())));
        let r = Stream::open_with(&format!("rtsp://127.0.0.1:{p1}/cam"), creds(), Arc::new(AtomicBool::new(false)), switches());
        let seen = seen.lock().unwrap().clone();
        (r.err().unwrap_or_default(), seen)
    };
    // another host ("localhost" is not "127.0.0.1", though it reaches the same server here): nothing offered
    let (e, seen) = open("rtsp://localhost:{P2}/elsewhere".into());
    assert!(seen.is_empty(), "the password went to another host: {seen:?}");
    assert!(!e.contains("pw-not-for-elsewhere") && !e.contains("user name and password"), "{e}");
    assert_eq!(crate::net::code_of(&e), None, "not a sign-in error (the player would ask again for the first address): {e}");
    assert!(e.contains("rtsp://localhost:"), "the error names where the camera moved: {e}");
    // the control: a redirect on the same host is offered the password (Basic too, as allowed)
    let (e, seen) = open("rtsp://127.0.0.1:{P2}/same-host".into());
    assert!(seen.iter().any(|a| a.contains("Digest")), "{seen:?} {e}");
}
