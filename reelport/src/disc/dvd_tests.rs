//! DVD title tests: discs made here (information files from ifo::build, VOB sectors that say which sector they are)
//! on a UDF image, read as titles: cells in program chain order across VOB files, chapters, the time map, the
//! first-play title, the backup files, sectors marked scrambled; and a mutation loop over damaged information files
//! with a planted panic as its control.

use super::dvd::{Dvd, PROTECTED};
use super::ifo::build::{vmg_bytes, vts_bytes, PgcSpec};
use super::tests::{file, udf_image, Content, FileSpec, UdfSpec};
use super::{Disc, Options};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const SECTOR: usize = 2048;

/// A pack: its header, then (for the first sector of a VOBU, `nav` its start time) a NAV pack's private stream 2
/// with the PCI's VOBU_S_PTM, else a padding packet whose payload starts with the sector's number; `scrambled` marks a
/// PES header (PES_scrambling_control 01).
fn pack(n: u32, nav: Option<u32>, scrambled: bool) -> Vec<u8> {
    let mut s = vec![0u8; SECTOR];
    s[..14].copy_from_slice(&[0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xC3, 0xF8]);
    let mut i = 14;
    if let Some(ptm) = nav {
        // system header (24 octets in all), then private stream 2 at 0x26 with sub-stream 0 (PCI)
        s[14..20].copy_from_slice(&[0, 0, 1, 0xBB, 0, 18]);
        s[0x26..0x2C].copy_from_slice(&[0, 0, 1, 0xBF, 0x03, 0xD4]);
        s[0x2C] = 0;
        s[0x39..0x3D].copy_from_slice(&ptm.to_be_bytes());
        i = 0x26 + 6 + 0x3D4;
    }
    if scrambled {
        // a private stream 1 packet with a header marked scrambled
        s[i..i + 9].copy_from_slice(&[0, 0, 1, 0xBD, 0, 20, 0x80 | 0x10, 0, 0]);
        i += 26;
    }
    let len = SECTOR - i - 6;
    s[i..i + 6].copy_from_slice(&[0, 0, 1, 0xBE, (len >> 8) as u8, len as u8]);
    s[i + 6..i + 10].copy_from_slice(&n.to_be_bytes());
    s
}

/// The sector number a pack made by `pack` says.
fn says(s: &[u8]) -> u32 {
    let mut i = 14;
    if s[14..18] == [0, 0, 1, 0xBB] {
        i = 0x26 + 6 + 0x3D4;
    }
    if s[i + 3] == 0xBD {
        i += 26;
    }
    u32::from_be_bytes(s[i + 6..i + 10].try_into().unwrap())
}

struct Made {
    files: Vec<FileSpec>,
}

/// A disc: one title set whose title VOBs are 40 sectors in two files (0..14, 15..39); title 1 plays cells 10..19,
/// 0..9, 20..29 (a VOBU every 10 sectors, 1 s each), title 2 cells 30..39. `marked`: sectors marked scrambled.
fn disc(fp: &[[u8; 8]], marked: &[u32]) -> Made {
    let t1 = PgcSpec { cells: vec![(10, 19, 1), (0, 9, 1), (20, 29, 1)], pre: vec![], audio: vec![0], subs: vec![[0, 0, 0, 0]] };
    let t2 = PgcSpec { cells: vec![(30, 39, 1)], pre: vec![], audio: vec![0], subs: vec![] };
    let vts = vts_bytes(&[t1, t2], true, false, &[(0, "en")], &["de"], &[vec![20, 0, 29], vec![]]);
    let vmg = vmg_bytes(&[(1, 1, 3), (1, 2, 1)], fp);
    // VOBU start times: sector 10 plays first (0.5 s), then 0 (1.5 s), then 20 (2.5 s); 30 is title 2's (0.5 s)
    let ptm = |n: u32| match n {
        10 => Some(45_000),
        0 => Some(135_000),
        20 => Some(225_000),
        30 => Some(45_000),
        _ => None,
    };
    let sectors: Vec<Vec<u8>> = (0..40).map(|n| pack(n, ptm(n), marked.contains(&n))).collect();
    let vob = |a: usize, b: usize| Content::Bytes(sectors[a..b].concat().into());
    let bytes = |v: Vec<u8>| Content::Bytes(v.into());
    Made {
        files: vec![
            file("VIDEO_TS/VIDEO_TS.IFO", bytes(vmg.clone())),
            file("VIDEO_TS/VIDEO_TS.BUP", bytes(vmg)),
            file("VIDEO_TS/VTS_01_0.IFO", bytes(vts.clone())),
            file("VIDEO_TS/VTS_01_0.BUP", bytes(vts)),
            file("VIDEO_TS/VTS_01_1.VOB", vob(0, 15)),
            file("VIDEO_TS/VTS_01_2.VOB", vob(15, 40)),
        ],
    }
}

fn open(m: &Made) -> Result<Arc<Dvd>, String> {
    let img = udf_image(&UdfSpec::new(0x0102, m.files.clone())).0;
    let d = Disc::from_source(Box::new(img), &Options::default())?;
    Ok(Arc::new(Dvd::from_disc(Arc::new(d), Path::new("test.iso"))?))
}

fn sectors_of(r: &mut impl Read) -> Vec<u32> {
    let mut all = Vec::new();
    r.read_to_end(&mut all).unwrap();
    all.chunks(SECTOR).map(says).collect()
}

#[test]
fn a_title_is_its_cells_in_chain_order_across_vob_files() {
    let d = open(&disc(&[], &[])).unwrap();
    let mut r = d.reader(1).unwrap();
    let want: Vec<u32> = (10..20).chain(0..10).chain(20..30).collect();
    assert_eq!(sectors_of(&mut r), want);
    assert_eq!(r.len(), 30 * SECTOR as u64);
    assert_eq!(r.title.chapters, vec![0, 1, 2]);
    // a read that starts inside a sector and runs over a cell's end and a VOB file's end (sector 14 to 15 is in
    // cell 2 here: 0..9 is cell 2, 20..29 cell 3)
    r.seek(SeekFrom::Start(19 * SECTOR as u64 + 100)).unwrap();
    let mut b = vec![0u8; 2 * SECTOR - 100];
    let mut got = 0;
    while got < b.len() {
        got += r.read(&mut b[got..]).unwrap();
    }
    let mut expect = pack(9, None, false)[100..].to_vec();
    expect.extend_from_slice(&pack(20, Some(225_000), false));
    assert!(b == expect, "the read across the cells differs");
    let mut t2 = d.reader(2).unwrap();
    assert_eq!(sectors_of(&mut t2), (30..40).collect::<Vec<_>>());
    assert!(d.reader(3).err().unwrap().contains("no title 3"));
}

#[test]
fn chapters_and_the_time_map_come_from_the_title_stream() {
    let d = open(&disc(&[], &[])).unwrap();
    let mut r = d.reader(1).unwrap();
    // NAV pack times from a stream start of 0.5 s: 0, 1, 2 s
    assert_eq!(r.chapter_starts(45_000), vec![0.0, 1.0, 2.0]);
    // the time map's entries (sector 20 at 1 s, 0 at 2 s, 29 at 3 s) in the title stream: 20 -> cell 3, 0 -> cell 2
    let idx = r.time_index();
    let want = vec![(45_000, 0), (45_000 + 90_000, 20 * SECTOR as u64), (45_000 + 180_000, 10 * SECTOR as u64), (45_000 + 270_000, 29 * SECTOR as u64)];
    let mut want = want;
    want.sort_by_key(|e| e.0);
    assert_eq!(idx, want);
    let j = d.json().unwrap();
    assert!(j.contains("\"titles\":[{\"title\":1,") && j.contains("\"aspect\":\"16:9\"") && j.contains("\"language\":\"en\""), "{j}");
    assert!(j.contains("\"default_title\":1"), "{j}");
}

#[test]
fn the_first_play_title_is_played_when_the_disc_alone_is_named() {
    let jump2 = [0x30, 0x02, 0, 0, 0, 2, 0, 0];
    assert_eq!(open(&disc(&[jump2], &[])).unwrap().default_title(), 2);
    // a register set first, then a jump to a menu: not a title, so title 1
    let set = [0x71, 0, 0, 1, 0, 0, 0, 0];
    let menu = [0x30, 0x06, 0, 1, 0, 0xC0, 0, 0];
    let d = open(&disc(&[set, menu, jump2], &[])).unwrap();
    assert_eq!((d.first_play_title(), d.default_title()), (None, 1));
    // a JumpTT with a comparison is not taken as the first-play title
    let cond = [0x30, 0x12, 0, 0, 0, 2, 0, 0];
    assert_eq!(open(&disc(&[cond], &[])).unwrap().first_play_title(), None);
}

#[test]
fn a_damaged_information_file_is_read_from_its_backup() {
    let mut m = disc(&[], &[]);
    m.files[2] = file("VIDEO_TS/VTS_01_0.IFO", Content::Bytes(vec![0x55u8; 4096].into()));
    m.files[0] = file("VIDEO_TS/VIDEO_TS.IFO", Content::Bytes(b"DVDVIDEO-VMG".to_vec().into()));
    let d = open(&m).unwrap();
    assert!(d.vmg_backup);
    assert!(d.notes.iter().any(|n| n.contains("VTS_01_0.IFO can't be read")), "{:?}", d.notes);
    assert_eq!(sectors_of(&mut d.reader(2).unwrap()), (30..40).collect::<Vec<_>>());
    // both copies damaged: the title says why, the disc still lists
    m.files[3] = file("VIDEO_TS/VTS_01_0.BUP", Content::Bytes(vec![0u8; 100].into()));
    let d = open(&m).unwrap();
    let e = d.reader(1).err().unwrap();
    assert!(e.contains("title set 1 can't be read") || e.contains("DVDVIDEO-VTS"), "{e}");
    assert!(d.json().unwrap().contains("\"error\""));
}

#[test]
fn sectors_marked_scrambled_are_refused_with_the_one_sentence() {
    // marked at the title's start: refused when it is opened and when the titles are listed
    let d = open(&disc(&[], &[12])).unwrap();
    assert_eq!(d.reader(1).err().as_deref(), Some(PROTECTED));
    assert_eq!(d.json().err().as_deref(), Some(PROTECTED));
    // marked further in (sector 25: cell 3): the read that reaches it fails with the sentence
    let d = open(&disc(&[], &[25])).unwrap();
    let mut r = d.reader(1).unwrap();
    let mut all = Vec::new();
    let e = r.read_to_end(&mut all).unwrap_err();
    assert_eq!(e.to_string(), PROTECTED);
    assert!(all.len() < 30 * SECTOR);
    // the control: the same disc unmarked reads whole
    let mut r = open(&disc(&[], &[])).unwrap().reader(1).unwrap();
    assert_eq!(sectors_of(&mut r).len(), 30);
    assert!(!super::dvd::marked(&pack(3, Some(1), false)) && super::dvd::marked(&pack(3, Some(1), true)));
}

#[test]
fn title_paths_name_a_disc_and_a_title() {
    let (d, n) = super::dvd::split(Path::new(r"D:\discs\x.iso|title=12"));
    assert_eq!((d.to_string_lossy().as_ref(), n), (r"D:\discs\x.iso", Some(12)));
    assert_eq!(super::dvd::split(Path::new(r"D:\a b")).1, None);
    assert_eq!(super::dvd::title_path(Path::new(r"D:\x.iso|title=3"), 2).to_string_lossy(), r"D:\x.iso|title=2");
    assert_eq!(super::dvd::display_name(Path::new(if cfg!(windows) { r"D:\movie\VIDEO_TS|title=2" } else { "/movie/VIDEO_TS|title=2" })).as_deref(), Some("movie, title 2"));
    assert_eq!(super::dvd::display_name(Path::new(r"D:\x.iso")), None);
}

// ---- the mutation loop -------------------------------------------------------------------------------------------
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

/// One of the information files (or a VOB) damaged: bits flipped, a word of a table set to an edge value, cut short.
fn damage(m: &Made, rng: &mut Rng) -> Made {
    let mut files = m.files.clone();
    let which = rng.below(files.len() as u64) as usize;
    let Content::Bytes(b) = &files[which].content else { unreachable!() };
    let mut d = b.to_vec();
    match rng.below(4) {
        0 => {
            for _ in 0..1 + rng.below(16) {
                let i = rng.below(d.len() as u64) as usize;
                d[i] ^= 1 << rng.below(8);
            }
        }
        1 => {
            let i = rng.below(d.len().saturating_sub(4) as u64) as usize & !1;
            let v: u32 = [0, 1, 0xFFFF, 0x7FFF_FFFF, 0xFFFF_FFFF, rng.next() as u32][rng.below(6) as usize];
            d[i..i + 4].copy_from_slice(&v.to_be_bytes());
        }
        2 => d.truncate(rng.below(d.len() as u64) as usize),
        _ => {
            // a PGC's counts and offsets at their largest
            if which == 2 || which == 0 {
                for at in [0x2u64, 0x3, 0xE4, 0xE6, 0xE8, 0xEA] {
                    let base = if which == 0 { 0x400 } else { 2048 * 2 + 16 };
                    if let Some(x) = d.get_mut((base + at) as usize) {
                        *x = 0xFF;
                    }
                }
            }
        }
    }
    files[which] = FileSpec { content: Content::Bytes(d.into()), ..files[which].clone() };
    Made { files }
}

/// Opens a (damaged) disc, lists its titles and reads every title whole; Ok(titles read).
fn run_case(m: Made, plant: bool) -> Result<usize, String> {
    if plant {
        panic!("planted");
    }
    let d = open(&m)?;
    let _ = d.json();
    let mut n = 0;
    for t in 1..=d.title_count().min(99) {
        if let Ok(mut r) = d.reader(t) {
            let mut all = Vec::new();
            if r.read_to_end(&mut all).is_ok() {
                n += 1;
            }
            let _ = r.chapter_starts(0);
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

fn dvd_loop(base: &Made, cases: usize, plant: bool, seed: u64) -> Loop {
    let limit = Duration::from_secs(10);
    type Outcome = std::thread::Result<Result<usize, String>>;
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

/// Damaged information files and VOBs never panic or hang, and memory stays put; the control first: a planted panic
/// in the case must be counted every time.
#[test]
fn dvd_mutation_loop_never_panics_or_hangs() {
    let base = disc(&[[0x30, 0x02, 0, 0, 0, 1, 0, 0]], &[]);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let planted = dvd_loop(&base, 8, true, 7);
    let before = crate::mutate::peak_private_mb();
    let t0 = Instant::now();
    let cases = 3000;
    let r = dvd_loop(&base, cases, false, 0xd7d0_0000_0001);
    std::panic::set_hook(hook);
    let after = crate::mutate::peak_private_mb();
    println!(
        "dvd mutation loop: {cases} cases in {:.1} s (slowest {:.0} ms): {} titles read whole, {} errors, {} panics, {} hangs; peak private memory {before:.0} MB before, {after:.0} MB after; control: {} of 8 planted panics caught",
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
    assert!(r.read > cases / 2, "most damaged discs still play a title: {r:?}");
    // the process's peak, shared with the tests running beside this one (as the disc loop's bound in tests.rs); run
    // alone this loop moves it by about 5 MB, and disc.exe dvdcheck measures damaged discs in a process of their own
    assert!(after - before < 1000.0, "memory grew by {:.0} MB", after - before);
}

// ---- the fixtures ------------------------------------------------------------------------------------------------
/// fixtures/dvd-tiny.iso (the disc above, its first-play commands jumping to title 2) and fixtures/dvd-tiny-marked.iso
/// (the same with sector 12, in title 1's first cell, marked scrambled), for the Python tests of the title lists and
/// the refusal.
fn dvd_fixture(marked: bool) -> Vec<u8> {
    let m = disc(&[[0x30, 0x02, 0, 0, 0, 2, 0, 0]], if marked { &[12] } else { &[] });
    udf_image(&UdfSpec::new(0x0102, m.files)).0.flat()
}

const DVD_FIXTURES: [(&str, bool); 2] = [
    (concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dvd-tiny.iso"), false),
    (concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/dvd-tiny-marked.iso"), true),
];

#[test]
fn the_dvd_fixtures_are_the_builders() {
    for (path, marked) in DVD_FIXTURES {
        let have = std::fs::read(path).expect("the DVD fixtures (made by write_dvd_fixtures)");
        assert!(have == dvd_fixture(marked), "{path} is not the builder's");
        let d = Arc::new(Dvd::open(Path::new(path)).unwrap());
        assert_eq!((d.title_count(), d.default_title()), (2, 2));
        assert_eq!(d.json().err().as_deref() == Some(PROTECTED), marked);
    }
}

#[test]
#[ignore]
fn write_dvd_fixtures() {
    for (path, marked) in DVD_FIXTURES {
        std::fs::write(path, dvd_fixture(marked)).unwrap();
    }
}
