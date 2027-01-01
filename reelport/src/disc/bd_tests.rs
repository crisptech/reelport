//! Blu-ray tests: discs made here (index, movie objects, playlists and clip information built field by field, clips
//! of transport packets behind an arrival header) on a UDF 2.50 image, read back: the files' fields, the entry-point
//! map, the title list's folding, the HDMV commands, a playlist read as one stream whose clock and continuity
//! counters run on across clips, AVCHD's names, the protection files; and a mutation loop over damaged information
//! files and clips with a planted panic as its control.

use super::bd::*;
use super::tests::{file, udf_image, Content, FileSpec, UdfSpec};
use super::{Disc, Options};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

// ---- builders --------------------------------------------------------------------------------------------------------

fn be16(v: &mut Vec<u8>, x: u16) {
    v.extend(x.to_be_bytes());
}
fn be32(v: &mut Vec<u8>, x: u32) {
    v.extend(x.to_be_bytes());
}

/// An object reference of the index (12 octets): HDMV `id` or BD-J `name`; `playback` its playback type.
fn obj(hdmv: Option<u16>, bdj: Option<&str>, playback: u8) -> Vec<u8> {
    let mut v = vec![0u8; 12];
    match (hdmv, bdj) {
        (Some(id), _) => {
            v[0] = 0x40;
            v[6..8].copy_from_slice(&id.to_be_bytes());
        }
        (_, Some(n)) => {
            v[0] = 0x80;
            v[6..11].copy_from_slice(n.as_bytes());
        }
        _ => {}
    }
    v[4] = playback << 6;
    v
}

fn index_bytes(first: Vec<u8>, top: Vec<u8>, titles: &[Vec<u8>]) -> Vec<u8> {
    let mut v = b"INDX0200".to_vec();
    be32(&mut v, 0x4E);
    be32(&mut v, 0);
    v.resize(0x28, 0);
    be32(&mut v, 34);
    v.resize(0x4E, 0);
    let mut body = first;
    body.extend(top);
    be16(&mut body, titles.len() as u16);
    for t in titles {
        body.extend(t);
    }
    be32(&mut v, body.len() as u32);
    v.extend(body);
    v
}

fn mobj_bytes(objects: &[Vec<[u8; 12]>]) -> Vec<u8> {
    let mut v = b"MOBJ0200".to_vec();
    be32(&mut v, 0);
    v.resize(0x28, 0);
    let mut body = vec![0u8; 4];
    be16(&mut body, objects.len() as u16);
    for o in objects {
        be16(&mut body, 0x8000);
        be16(&mut body, o.len() as u16);
        for c in o {
            body.extend(c);
        }
    }
    be32(&mut v, body.len() as u32);
    v.extend(body);
    v
}

/// A command: operand count, group, sub-group, octet 1 (immediate flags and branch option), compare option, set
/// option, destination, source.
#[allow(clippy::too_many_arguments)]
fn cmd(ops: u8, group: u8, sub: u8, b1: u8, cmp: u8, set: u8, dst: u32, src: u32) -> [u8; 12] {
    let mut c = [0u8; 12];
    c[0] = ops << 5 | group << 3 | sub;
    c[1] = b1;
    c[2] = cmp;
    c[3] = set;
    c[4..8].copy_from_slice(&dst.to_be_bytes());
    c[8..12].copy_from_slice(&src.to_be_bytes());
    c
}
fn play_pl(n: u32) -> [u8; 12] {
    cmd(1, 0, 2, 0x80, 0, 0, n, 0)
}
fn play_mark(n: u32, mark: u32) -> [u8; 12] {
    cmd(2, 0, 2, 0xC0 | 2, 0, 0, n, mark)
}
fn set_imm(reg: u32, v: u32) -> [u8; 12] {
    cmd(2, 2, 0, 0x40, 0, 1, reg, v)
}
fn add_imm(reg: u32, v: u32) -> [u8; 12] {
    cmd(2, 2, 0, 0x40, 0, 3, reg, v)
}
fn eq_imm(reg: u32, v: u32) -> [u8; 12] {
    cmd(2, 1, 0, 0x40, 2, 0, reg, v)
}
fn goto(pc: u32) -> [u8; 12] {
    cmd(1, 0, 0, 0x80 | 1, 0, 0, pc, 0)
}
fn jump_title(n: u32) -> [u8; 12] {
    cmd(1, 0, 1, 0x80 | 1, 0, 0, n, 0)
}
fn call_object(n: u32) -> [u8; 12] {
    cmd(1, 0, 1, 0x80 | 2, 0, 0, n, 0)
}
fn resume() -> [u8; 12] {
    cmd(0, 0, 1, 4, 0, 0, 0, 0)
}

/// A play item: clip, IN and OUT (45 kHz), connection condition; video on 0x100, AC-3 "eng" on 0x101, PG "deu".
struct ItemSpec {
    clip: &'static str,
    tin: u32,
    tout: u32,
    cc: u8,
}

fn stn_bytes() -> Vec<u8> {
    let mut e = Vec::new();
    let entry = |e: &mut Vec<u8>, pid: u16, attr: &[u8]| {
        e.extend([9, 1]);
        e.extend(pid.to_be_bytes());
        e.extend([0u8; 6]);
        e.push(attr.len() as u8);
        e.extend(attr);
    };
    entry(&mut e, 0x100, &[0x1B, 0x61, 0, 0, 0]);
    entry(&mut e, 0x101, &[0x81, 0x31, b'e', b'n', b'g']);
    entry(&mut e, 0x1200, &[0x90, b'd', b'e', b'u', 0]);
    let mut v = Vec::new();
    be16(&mut v, (14 + e.len()) as u16);
    v.extend([0, 0, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    v.extend(e);
    v
}

fn mpls_bytes(items: &[ItemSpec], marks: &[(u8, u16, u32)]) -> Vec<u8> {
    let mut pl = Vec::new();
    be16(&mut pl, 0);
    be16(&mut pl, items.len() as u16);
    be16(&mut pl, 0);
    for it in items {
        let mut i = Vec::new();
        i.extend(it.clip.as_bytes());
        i.extend(b"M2TS");
        be16(&mut i, it.cc as u16);
        i.push(0);
        be32(&mut i, it.tin);
        be32(&mut i, it.tout);
        i.extend([0u8; 8]);
        i.extend([0, 0, 0, 0]);
        i.extend(stn_bytes());
        be16(&mut pl, i.len() as u16);
        pl.extend(i);
    }
    let mut v = b"MPLS0200".to_vec();
    let pl_at = 0x28 + 4 + 14;
    let mk_at = pl_at + 4 + pl.len();
    be32(&mut v, pl_at as u32);
    be32(&mut v, mk_at as u32);
    be32(&mut v, 0);
    v.resize(0x28, 0);
    be32(&mut v, 14);
    v.extend([0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    be32(&mut v, pl.len() as u32);
    v.extend(pl);
    let mut m = Vec::new();
    be16(&mut m, marks.len() as u16);
    for &(kind, item, t) in marks {
        m.extend([0, kind]);
        be16(&mut m, item);
        be32(&mut m, t);
        be16(&mut m, 0xFFFF);
        be32(&mut m, 0);
    }
    be32(&mut v, m.len() as u32);
    v.extend(m);
    v
}

/// Clip information: packets, the STC sequence's start and end (45 kHz), video 0x100 and AC-3 0x101, and the video's
/// entry points (PTS 90 kHz, SPN), a coarse entry every third.
fn clpi_bytes(packets: u32, start: u32, end: u32, ep: &[(u64, u32)]) -> Vec<u8> {
    let mut ci = Vec::new();
    ci.extend([0, 0, 1, 1]);
    be32(&mut ci, 0);
    be32(&mut ci, 48_000_000);
    be32(&mut ci, packets);
    let mut seq = vec![0u8, 1];
    be32(&mut seq, 0);
    seq.extend([1, 0]);
    be16(&mut seq, 0x100);
    be32(&mut seq, 0);
    be32(&mut seq, start);
    be32(&mut seq, end);
    let mut prog = vec![0u8, 1];
    be32(&mut prog, 0);
    be16(&mut prog, 0x1000);
    prog.extend([2, 0]);
    be16(&mut prog, 0x100);
    prog.extend([5, 0x1B, 0x61, 0, 0, 0]);
    be16(&mut prog, 0x101);
    prog.extend([5, 0x81, 0x31, b'e', b'n', b'g']);
    let coarse: Vec<usize> = (0..ep.len()).step_by(3).collect();
    let mut one = Vec::new();
    be32(&mut one, (4 + coarse.len() * 8) as u32);
    for &k in &coarse {
        let (pts, spn) = ep[k];
        be32(&mut one, (k as u32) << 14 | ((pts >> 19) as u32 & 0x3FFF));
        be32(&mut one, spn);
    }
    for &(pts, spn) in ep {
        be32(&mut one, ((pts >> 9) as u32 & 0x7FF) << 17 | (spn & 0x1FFFF));
    }
    let mut map = vec![0u8, 1];
    be16(&mut map, 0x100);
    let bits: u64 = (1u64 << 34) | (coarse.len() as u64) << 18 | ep.len() as u64;
    map.extend(&bits.to_be_bytes()[2..]);
    be32(&mut map, 14);
    map.extend(one);
    let mut cpi = Vec::new();
    be16(&mut cpi, 1);
    cpi.extend(map);
    let mut v = b"HDMV0200".to_vec();
    let seq_at = 0x28 + 4 + ci.len();
    let prog_at = seq_at + 4 + seq.len();
    let cpi_at = prog_at + 4 + prog.len();
    let mark_at = cpi_at + 4 + cpi.len();
    for a in [seq_at, prog_at, cpi_at, mark_at, 0] {
        be32(&mut v, a as u32);
    }
    v.resize(0x28, 0);
    for part in [&ci, &seq, &prog, &cpi] {
        be32(&mut v, part.len() as u32);
        v.extend(part.iter());
    }
    be32(&mut v, 0);
    v
}

/// The PTS of a PES header's time stamp field at `f`.
fn stamp(f: &[u8]) -> i64 {
    ((f[0] as i64 >> 1) & 7) << 30 | (f[1] as i64) << 22 | ((f[2] as i64) >> 1) << 15 | (f[3] as i64) << 7 | (f[4] as i64) >> 1
}

/// A clip: `n` pictures (PTS 3003 apart from `start` + 6006, an IDR every 3rd) and their sound, as source packets
/// (each transport packet behind a 4-octet arrival header), continuity counters from 0; and its entry points.
fn clip_bytes(n: usize, start: i64) -> (Vec<u8>, Vec<(u64, u32)>) {
    let ts = crate::mpeg::tests::file(n, start);
    let mut out = Vec::new();
    let mut ep = Vec::new();
    for (k, p) in ts.chunks(188).enumerate() {
        let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
        let rai = p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x40 != 0;
        if pid == 0x100 && p[1] & 0x40 != 0 && rai {
            let at = 5 + p[4] as usize;
            ep.push((stamp(&p[at + 9..]) as u64, k as u32));
        }
        out.extend([0, 0, 0, 0]);
        out.extend(p);
    }
    (out, ep)
}

#[derive(Clone)]
struct Made {
    files: Vec<FileSpec>,
}

const N: usize = 30;
const START_A: i64 = 900_000;
/// Clip B's clock starts where A's did (a new STC sequence), so the playlist must move its time stamps.
const START_B: i64 = 900_000;

fn bytes(v: Vec<u8>) -> Content {
    Content::Bytes(v.into())
}

/// A disc: clip 00001 (30 pictures from 10 s) and clip 00002 (30 pictures, its clock from 10 s again); playlist 00000
/// plays 00001 then 00002 (2 chapters, the second at the join), 00001.mpls is 00001 alone, 00002.mpls a copy of
/// 00000, 00003.mpls a 0.5 s run of 00001. First play: object 0 (GPR 5 set, added to, compared, then PlayPL 0, PlayPL
/// 1); title 1 object 1 (PlayPLatMK 0, 1), title 2 BD-J. Files in a fixed order: index, objects, 4 playlists, 2 clip
/// informations, 2 clips, then `extra`.
fn disc(names: Names, first: Option<Vec<u8>>, extra: &[(&str, Vec<u8>)]) -> Made {
    let (a, ep_a) = clip_bytes(N, START_A);
    let (b, ep_b) = clip_bytes(N, START_B);
    let span = (3003 * N) as u32 / 2;
    let (a_in, b_in) = ((START_A + 6006) as u32 / 2, (START_B + 6006) as u32 / 2);
    let item = |clip: &'static str, tin: u32, tout: u32| ItemSpec { clip, tin, tout, cc: 1 };
    let main = mpls_bytes(&[item("00001", a_in, a_in + span), item("00002", b_in, b_in + span)], &[(1, 0, a_in), (1, 1, b_in)]);
    let (index_name, mobj_name, pl, cl, st) = match names {
        Names::Bdmv => ("index.bdmv", "MovieObject.bdmv", "mpls", "clpi", "m2ts"),
        Names::Avchd => ("INDEX.BDM", "MOVIEOBJ.BDM", "MPL", "CPI", "MTS"),
    };
    let objects = vec![vec![set_imm(5, 7), add_imm(5, 1), eq_imm(5, 8), play_pl(0), play_pl(1)], vec![play_mark(0, 1)]];
    let mut files = vec![
        file(&format!("BDMV/{index_name}"), bytes(index_bytes(first.unwrap_or(obj(Some(0), None, 1)), obj(Some(1), None, 1), &[obj(Some(1), None, 0), obj(None, Some("00000"), 2)]))),
        file(&format!("BDMV/{mobj_name}"), bytes(mobj_bytes(&objects))),
        file(&format!("BDMV/PLAYLIST/00000.{pl}"), bytes(main.clone())),
        file(&format!("BDMV/PLAYLIST/00001.{pl}"), bytes(mpls_bytes(&[item("00001", a_in, a_in + span)], &[(1, 0, a_in)]))),
        file(&format!("BDMV/PLAYLIST/00002.{pl}"), bytes(main)),
        file(&format!("BDMV/PLAYLIST/00003.{pl}"), bytes(mpls_bytes(&[item("00001", a_in, a_in + 22_500)], &[(1, 0, a_in)]))),
        file(&format!("BDMV/CLIPINF/00001.{cl}"), bytes(clpi_bytes((a.len() / 192) as u32, a_in, a_in + span, &ep_a))),
        file(&format!("BDMV/CLIPINF/00002.{cl}"), bytes(clpi_bytes((b.len() / 192) as u32, b_in, b_in + span, &ep_b))),
        file(&format!("BDMV/STREAM/00001.{st}"), bytes(a)),
        file(&format!("BDMV/STREAM/00002.{st}"), bytes(b)),
    ];
    for (p, d) in extra {
        files.push(file(p, bytes(d.clone())));
    }
    Made { files }
}

fn open(m: &Made) -> std::result::Result<Arc<Bluray>, String> {
    let img = udf_image(&UdfSpec::new(0x0250, m.files.clone())).0;
    let d = Disc::from_source(Box::new(img), &Options::default())?;
    Ok(Arc::new(Bluray::from_disc(Arc::new(d), Path::new("test.iso"))?))
}

/// Every PES packet's (PID, PTS) in a run of source packets, and the continuity gaps the transport stream reader sees.
fn stamps(d: &[u8]) -> (Vec<(u16, i64)>, u64) {
    let gaps = crate::mpeg::read_with(&mut Cursor::new(d), true).map_or(0, |m| m.damage.cc_errors);
    let mut v = Vec::new();
    for pk in d.chunks(192) {
        let t = &pk[4..];
        let pid = ((t[1] as u16 & 0x1F) << 8) | t[2] as u16;
        if t[1] & 0x40 == 0 || (pid != 0x100 && pid != 0x101) {
            continue;
        }
        let at = if t[3] & 0x20 != 0 { 5 + t[4] as usize } else { 4 };
        v.push((pid, stamp(&t[at + 9..])));
    }
    (v, gaps)
}

// ---- tests -----------------------------------------------------------------------------------------------------------

#[test]
fn the_information_files_read_back_field_for_field() {
    let d = open(&disc(Names::Bdmv, None, &[])).unwrap();
    assert_eq!(d.index.first_play, Some(Object::Hdmv { id: 0, interactive: true }));
    assert_eq!(d.index.titles, vec![Object::Hdmv { id: 1, interactive: false }, Object::Bdj { name: "00000".into(), interactive: false }]);
    assert_eq!(d.objects.len(), 2);
    assert_eq!(d.objects[0].cmds[0].describe(), "Move GPR5, 7");
    assert_eq!(d.objects[0].cmds[2].describe(), "EQ GPR5, 8");
    assert_eq!(d.objects[0].cmds[3].describe(), "PlayPL 0");
    assert_eq!(d.objects[1].cmds[0].describe(), "PlayPLatMK 0, 1");
    assert_eq!(d.playlists.keys().copied().collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    let p = d.playlist(0).unwrap();
    assert_eq!(p.items.len(), 2);
    assert_eq!((p.items[1].clip.as_str(), p.items[1].in_time, p.items[1].connection), ("00002", (START_B + 6006) as u32 / 2, 1));
    assert_eq!(p.items[0].stn.audio[0], StreamRef { pid: 0x101, coding: 0x81, format: 3, rate: 1, lang: "eng".into(), sub_path: None });
    assert_eq!(p.items[0].stn.pg[0].lang, "deu");
    let secs = 3003.0 * N as f64 / 90_000.0;
    assert!((p.seconds() - 2.0 * secs).abs() < 1e-9);
    let ch = p.chapter_seconds();
    assert_eq!(ch.len(), 2);
    assert!(ch[0].abs() < 1e-9 && (ch[1] - secs).abs() < 1e-9, "{ch:?}");
    assert_eq!(sound_name(&p.items[0].stn.audio[0]), "English (AC-3, stereo)");
    // the entry points come back as built (coarse and fine parts put together; the map keeps PTS to 512 ticks)
    let (_, ep_a) = clip_bytes(N, START_A);
    let c = d.clip("00001").unwrap();
    let got: Vec<(u64, u32)> = c.video_ep().iter().map(|e| (e.pts, e.spn)).collect();
    let want: Vec<(u64, u32)> = ep_a.iter().map(|&(p, s)| (p & !511, s)).collect();
    assert_eq!(got, want);
    assert_eq!(c.stc[0].start, (START_A + 6006) as u32 / 2);
    assert_eq!(c.streams.len(), 2);
}

#[test]
fn the_title_list_puts_the_longest_first_and_folds_short_ones_and_copies() {
    let d = open(&disc(Names::Bdmv, None, &[])).unwrap();
    let l = d.title_list();
    let order: Vec<(u32, Option<&str>)> = l.iter().map(|e| (e.number, e.folded.as_deref())).collect();
    // 00000 and its copy 00002 (2 s), 00001 (1 s), 00003 (0.5 s): all under SHORT, the copy folded as a copy
    assert_eq!(order, vec![(0, Some("short")), (2, Some("same as 0")), (1, Some("short")), (3, Some("short"))]);
    // nothing left unfolded: the main feature is the longest
    assert_eq!(d.main_feature(), 0);
    assert!(d.is_bdj(), "title 2 is BD-J");
    let j = d.json();
    assert!(j.contains("\"navigation\":\"bd-j\"") && j.contains("\"folded\":\"same as 0\"") && j.contains("\"list\":[]"), "{j}");
}

#[test]
fn the_first_play_commands_run_to_their_playlist() {
    let d = open(&disc(Names::Bdmv, None, &[])).unwrap();
    let mut vm = Hdmv::new(&d);
    // GPR5 = 7, + 1, == 8 holds: PlayPL 0 (not skipped)
    assert_eq!(vm.start().unwrap(), Next::Play { playlist: 0, item: None, mark: None });
    assert_eq!(vm.gpr[5], 8);
    // after playlist 0 ends: the next command, PlayPL 1, then the object's end
    assert_eq!(vm.resume_after_play().unwrap(), Next::Play { playlist: 1, item: None, mark: None });
    assert!(matches!(vm.resume_after_play().unwrap(), Next::Stop(_)));
    // title 1 is object 1: PlayPLatMK 0, 1; title 2 is BD-J: not run
    assert_eq!(vm.title(1).unwrap(), Next::Play { playlist: 0, item: None, mark: Some(1) });
    assert!(matches!(vm.title(2).unwrap(), Next::Stop(w) if w.contains("BD-J")));
    // a false comparison skips the command after it: GPR5 = 7 + 1 compared with 9
    let mut m = disc(Names::Bdmv, None, &[]);
    m.files[1] = file("BDMV/MovieObject.bdmv", bytes(mobj_bytes(&[vec![set_imm(5, 7), add_imm(5, 1), eq_imm(5, 9), play_pl(0), play_pl(1)]])));
    let d3 = open(&m).unwrap();
    assert_eq!(Hdmv::new(&d3).start().unwrap(), Next::Play { playlist: 1, item: None, mark: None });
    // a disc whose first play is BD-J plays its main feature
    let d2 = open(&disc(Names::Bdmv, Some(obj(None, Some("00001"), 3)), &[])).unwrap();
    assert_eq!(d2.first_playlist(), (d2.main_feature(), None));
}

#[test]
fn a_loop_of_commands_ends_as_an_error_and_calls_return() {
    let mut m = disc(Names::Bdmv, None, &[]);
    let objects = vec![vec![set_imm(1, 0), add_imm(1, 1), goto(1)], vec![call_object(2), play_pl(3)], vec![set_imm(9, 4), resume()], vec![jump_title(1)]];
    m.files[1] = file("BDMV/MovieObject.bdmv", bytes(mobj_bytes(&objects)));
    let d = open(&m).unwrap();
    let mut vm = Hdmv::new(&d);
    let t0 = Instant::now();
    let e = vm.start().unwrap_err();
    assert!(e.contains("without playing anything"), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(1));
    // the disc's path still plays something: the main feature
    assert_eq!(d.first_playlist().0, d.main_feature());
    // object 1 calls object 2, which sets GPR9 and resumes: then PlayPL 3
    vm.at = Some((1, 0));
    assert_eq!(vm.resume_after_play().unwrap(), Next::Play { playlist: 3, item: None, mark: None });
    assert_eq!(vm.gpr[9], 4);
    // object 3 jumps to title 1 (object 1, which plays 3 again)
    vm.at = Some((3, 0));
    assert_eq!(vm.resume_after_play().unwrap(), Next::Play { playlist: 3, item: None, mark: None });
}

#[test]
fn a_playlist_reads_as_one_stream_whose_clock_and_counters_run_on() {
    let d = open(&disc(Names::Bdmv, None, &[])).unwrap();
    let mut r = d.reader(0).unwrap();
    let mut all = Vec::new();
    r.read_to_end(&mut all).unwrap();
    let (a, _) = clip_bytes(N, START_A);
    let (b, _) = clip_bytes(N, START_B);
    assert_eq!(all.len(), a.len() + b.len());
    // clip B moved by A's length: its pictures follow A's, 3003 apart
    assert_eq!(r.segments[1].shift, 3003 * N as i64);
    let (st, gaps) = stamps(&all);
    let video: Vec<i64> = st.iter().filter(|s| s.0 == 0x100).map(|s| s.1).collect();
    assert_eq!(video.len(), 2 * N);
    for (k, w) in video.windows(2).enumerate() {
        assert_eq!(w[1] - w[0], 3003, "picture {k}");
    }
    assert_eq!(gaps, 0, "the continuity counters run on across the join");
    // the control: the two clips' octets joined as they are: the clock jumps back and the counters break
    let mut plain = a.clone();
    plain.extend(&b);
    let (st2, gaps2) = stamps(&plain);
    let video2: Vec<i64> = st2.iter().filter(|s| s.0 == 0x100).map(|s| s.1).collect();
    assert!(video2.windows(2).any(|w| w[1] < w[0]), "plain joining jumps back");
    assert!(gaps2 > 0, "plain joining breaks the counters: {gaps2}");
    // chapters on the stream's clock: the first picture, and the second at the join
    assert_eq!(r.chapter_times(), vec![START_A + 6006, START_A + 6006 + 3003 * N as i64]);
    // every entry point names a packet that starts its picture
    let idx = r.time_index();
    assert_eq!(idx.len(), 2 * N.div_ceil(3));
    for (t, at) in idx {
        let (s, _) = stamps(&all[at as usize..at as usize + 192]);
        // the map keeps a time to 512 ticks (its fine field), the clip's own time then moved by the item's shift
        let got = s.first().map(|s| s.1 - t);
        assert!(got.is_some_and(|d| (0..512).contains(&d)), "entry point at {at}: {got:?}");
    }
}

#[test]
fn a_seek_to_any_octet_of_the_stream_gives_the_same_octets() {
    use std::io::{Seek, SeekFrom};
    let d = open(&disc(Names::Bdmv, None, &[])).unwrap();
    let mut r = d.reader(0).unwrap();
    let mut all = Vec::new();
    r.read_to_end(&mut all).unwrap();
    for at in [0u64, 1, 191, 192 * 7 + 5, all.len() as u64 / 2 - 3, all.len() as u64 - 10] {
        r.seek(SeekFrom::Start(at)).unwrap();
        let mut b = vec![0u8; 500.min(all.len() - at as usize)];
        r.read_exact(&mut b).unwrap();
        assert_eq!(b, all[at as usize..at as usize + b.len()], "at {at}");
    }
}

#[test]
fn avchd_names_read_as_blu_ray_names() {
    let a = open(&disc(Names::Avchd, None, &[])).unwrap();
    let b = open(&disc(Names::Bdmv, None, &[])).unwrap();
    assert_eq!(a.names, Names::Avchd);
    assert_eq!(a.playlists.keys().collect::<Vec<_>>(), b.playlists.keys().collect::<Vec<_>>());
    let (mut x, mut y) = (Vec::new(), Vec::new());
    a.reader(0).unwrap().read_to_end(&mut x).unwrap();
    b.reader(0).unwrap().read_to_end(&mut y).unwrap();
    assert_eq!(x, y);
    assert!(a.json().contains("\"names\":\"avchd\""));
}

#[test]
fn a_disc_with_protection_files_is_refused_with_the_sentence() {
    for marker in ["AACS/Unit_Key_RO.inf", "BDSVM/00000.svm"] {
        let e = open(&disc(Names::Bdmv, None, &[(marker, vec![0u8; 2048])])).err().unwrap();
        assert_eq!(e, super::dvd::PROTECTED, "{marker}");
    }
    // the control: the same disc without them, with another file added
    assert!(open(&disc(Names::Bdmv, None, &[("CERTIFICATE/id.bdmv", vec![0u8; 16])])).is_ok());
}

/// The disc's files written to a host folder.
fn on_host(m: &Made, name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("rp-bd-host-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for f in &m.files {
        let Content::Bytes(b) = &f.content else { unreachable!() };
        let p = root.join(&f.path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b).unwrap();
    }
    root
}

#[test]
fn a_protected_disc_is_refused_however_it_is_opened_from_a_folder() {
    // the folder above BDMV, the BDMV folder itself and its index.bdmv: the protection files sit beside BDMV, so the
    // last two used to open the disc without seeing them
    let ways = |root: &Path| [root.to_path_buf(), root.join("BDMV"), root.join("BDMV").join("index.bdmv")];
    for (name, marker) in [("aacs", "AACS/Unit_Key_RO.inf"), ("bdsvm", "BDSVM/00000.svm"), ("lower", "aacs/DUPLICATE/x.inf")] {
        let root = on_host(&disc(Names::Bdmv, None, &[(marker, vec![0u8; 2048])]), name);
        for way in ways(&root) {
            let r = Bluray::open(&way);
            assert_eq!(r.err().as_deref(), Some(super::dvd::PROTECTED), "{marker} opened as {}", way.display());
            assert_eq!(bluray_of(&playlist_path(&way, 0)).err().as_deref(), Some(super::dvd::PROTECTED), "{} playlist 0", way.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
    // the controls: no protection files, or an empty AACS folder, open all three ways with their four playlists
    let empty = on_host(&disc(Names::Bdmv, None, &[]), "empty-aacs");
    std::fs::create_dir_all(empty.join("AACS")).unwrap();
    for root in [on_host(&disc(Names::Bdmv, None, &[("CERTIFICATE/id.bdmv", vec![0u8; 16])]), "open"), empty] {
        for way in ways(&root) {
            let d = Bluray::open(&way).unwrap_or_else(|e| panic!("{}: {e}", way.display()));
            assert_eq!(d.playlists.len(), 4, "{}", way.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn time_stamps_move_modulo_33_bits_with_their_marker_bits_kept() {
    // a PES packet with PTS and DTS near the wrap, and a PCR
    let mut pk = vec![0u8; 192];
    pk[4..8].copy_from_slice(&[0x47, 0x41, 0x00, 0x30]);
    pk[8] = 7;
    pk[9] = 0x10;
    let base: i64 = (1 << 33) - 100;
    pk[10..16].copy_from_slice(&[(base >> 25) as u8, (base >> 17) as u8, (base >> 9) as u8, (base >> 1) as u8, ((base & 1) << 7) as u8 | 0x7E, 0]);
    let pes = crate::mpeg::tests::pes(0xE0, Some(base), Some(base - 3003), &[0u8; 10], false);
    pk[16..16 + pes.len()].copy_from_slice(&pes);
    fix_packet(&mut pk, 200, &[(0x100, 5)]);
    assert_eq!((stamp(&pk[16 + 9..]), stamp(&pk[16 + 14..])), (100, 100 - 3003 + (1 << 33)));
    let pcr = (pk[10] as i64) << 25 | (pk[11] as i64) << 17 | (pk[12] as i64) << 9 | (pk[13] as i64) << 1 | (pk[14] >> 7) as i64;
    assert_eq!(pcr, 100);
    assert_eq!(pk[14] & 0x7E, 0x7E, "the PCR's reserved bits kept");
    assert_eq!(pk[7] & 15, 5, "the counter carried on");
    let f = &pk[16 + 9..16 + 19];
    assert_eq!([f[0] & 0xF1, f[2] & 1, f[4] & 1, f[5] & 0xF1, f[7] & 1, f[9] & 1], [0x31, 1, 1, 0x11, 1, 1], "prefixes and markers kept");
}

// ---- the mutation loop ------------------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A copy with one file damaged (the information files most often): bits flipped, fields set to edge values, cut
/// short, octets set to 0xFF; a clip within its first 40 packets.
fn damage(base: &Made, rng: &mut Rng) -> Made {
    let mut files = base.files.clone();
    let which = if rng.below(5) == 0 { 8 + rng.below(2) as usize } else { rng.below(8) as usize };
    let Content::Bytes(b) = &files[which].content else { return Made { files } };
    let mut d = b.to_vec();
    let span = if which < 8 { d.len() } else { d.len().min(192 * 40) };
    for _ in 0..1 + rng.below(4) {
        if d.is_empty() {
            break;
        }
        match rng.below(4) {
            0 => {
                let i = rng.below(span.min(d.len()) as u64) as usize;
                d[i] ^= 1 << rng.below(8);
            }
            1 => {
                let i = rng.below(span.min(d.len()).saturating_sub(4) as u64) as usize;
                let v: u32 = [0, 1, 0xFF, 0xFFFF, 0x7FFF_FFFF, 0xFFFF_FFFF, rng.next() as u32][rng.below(7) as usize];
                if i + 4 <= d.len() {
                    d[i..i + 4].copy_from_slice(&v.to_be_bytes());
                }
            }
            2 => d.truncate(rng.below(d.len() as u64) as usize),
            _ => {
                let i = rng.below(span.min(d.len()) as u64) as usize;
                d[i] = 0xFF;
            }
        }
    }
    files[which] = FileSpec { content: Content::Bytes(d.into()), ..files[which].clone() };
    Made { files }
}

/// Opens a (damaged) disc, lists it, runs its first play and reads every playlist whole; Ok(playlists read).
fn run_case(m: Made, plant: bool) -> std::result::Result<usize, String> {
    if plant {
        panic!("planted");
    }
    let d = open(&m)?;
    let _ = d.json();
    let _ = d.first_playlist();
    let mut n = 0;
    let numbers: Vec<u32> = d.playlists.keys().copied().collect();
    for k in numbers {
        if let Ok(mut r) = d.reader(k) {
            let mut all = Vec::new();
            if r.read_to_end(&mut all).is_ok() {
                n += 1;
                let _ = crate::mpeg::read_with(&mut Cursor::new(&all), true);
            }
            let _ = r.chapter_times();
            let _ = r.time_index();
        }
    }
    Ok(n)
}

#[derive(Default, Debug)]
struct Loop {
    read: usize,
    errors: usize,
    panics: usize,
    hangs: usize,
    slowest: Duration,
}

fn bd_loop(base: &Made, cases: usize, plant: bool, seed: u64) -> Loop {
    let limit = Duration::from_secs(10);
    type Outcome = std::thread::Result<std::result::Result<usize, String>>;
    let spawn = || {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Made>();
        let (done_tx, done_rx) = mpsc::channel::<Outcome>();
        std::thread::spawn(move || {
            for m in jobs_rx {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_case(m, plant)));
                if done_tx.send(r).is_err() {
                    break;
                }
            }
        });
        (jobs_tx, done_rx)
    };
    let (mut jobs, mut results) = spawn();
    let mut rng = Rng(seed);
    let mut out = Loop::default();
    for _ in 0..cases {
        let m = damage(base, &mut rng);
        let t0 = Instant::now();
        jobs.send(m).unwrap();
        match results.recv_timeout(limit) {
            Ok(Ok(Ok(n))) => out.read += n,
            Ok(Ok(Err(_))) => out.errors += 1,
            Ok(Err(_)) => out.panics += 1,
            Err(_) => {
                out.hangs += 1;
                (jobs, results) = spawn();
            }
        }
        out.slowest = out.slowest.max(t0.elapsed());
    }
    out
}

/// Damaged index, movie objects, playlists, clip information and clips never panic or hang, and memory stays put;
/// the control first: a planted panic in the case must be counted every time.
#[test]
fn bd_mutation_loop_never_panics_or_hangs() {
    let base = disc(Names::Bdmv, None, &[]);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let planted = bd_loop(&base, 8, true, 7);
    let before = crate::mutate::peak_private_mb();
    let t0 = Instant::now();
    let cases = 3000;
    let r = bd_loop(&base, cases, false, 0xb10e_0000_0001);
    std::panic::set_hook(hook);
    let after = crate::mutate::peak_private_mb();
    println!(
        "bd mutation loop: {cases} cases in {:.1} s (slowest {:.0} ms): {} playlists read whole, {} errors, {} panics, {} hangs; peak private memory {before:.0} MB before, {after:.0} MB after; control: {} of 8 planted panics caught",
        t0.elapsed().as_secs_f64(),
        r.slowest.as_secs_f64() * 1000.0,
        r.read,
        r.errors,
        r.panics,
        r.hangs,
        planted.panics
    );
    assert_eq!(planted.panics, 8, "the control: {planted:?}");
    assert_eq!((r.panics, r.hangs), (0, 0), "{r:?}");
    assert!(r.read > cases, "most damaged discs still read playlists: {r:?}");
    assert!(after < before + 1000.0, "memory: {before} -> {after} MB");
}

// ---- the fixtures ------------------------------------------------------------------------------------------------
/// fixtures/bd-tiny.iso (the disc above: four playlists, the first two clips joined in 00000 and 00002, title 2 BD-J)
/// and fixtures/bd-tiny-protected.iso (the same with AACS/Unit_Key_RO.inf beside BDMV), for the Python tests of the
/// playlist list and the refusal.
fn bd_fixture(protected: bool) -> Vec<u8> {
    let extra: Vec<(&str, Vec<u8>)> = if protected { vec![("AACS/Unit_Key_RO.inf", vec![0; 2048])] } else { Vec::new() };
    udf_image(&UdfSpec::new(0x0250, disc(Names::Bdmv, None, &extra).files)).0.flat()
}

const BD_FIXTURES: [(&str, bool); 2] = [
    (concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/bd-tiny.iso"), false),
    (concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/bd-tiny-protected.iso"), true),
];

#[test]
fn the_bd_fixtures_are_the_builders() {
    for (path, protected) in BD_FIXTURES {
        let have = std::fs::read(path).expect("the Blu-ray fixtures (made by write_bd_fixtures)");
        assert!(have == bd_fixture(protected), "{path} is not the builder's");
        let r = Bluray::open(Path::new(path));
        assert_eq!(r.as_ref().err().map(|e| e.as_str()) == Some(super::dvd::PROTECTED), protected);
        if let Ok(d) = r {
            assert_eq!(d.playlists.len(), 4);
        }
    }
}

#[test]
#[ignore]
fn write_bd_fixtures() {
    for (path, protected) in BD_FIXTURES {
        std::fs::write(path, bd_fixture(protected)).unwrap();
    }
}
