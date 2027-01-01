//! Discs from the command line: list one, read a file, time reads, and a mutation loop over a real image.
//!
//!   disc list SOURCE [--iso9660] [--no-joliet]       the disc as JSON (rp_disc_json)
//!   disc cat SOURCE PATH OUT                         one file written out
//!   disc titles SOURCE                               a DVD's titles as JSON (rp_disc_titles_json)
//!   disc title SOURCE N OUT                          DVD title N's stream (its cells joined) written out
//!   disc bd SOURCE                                   a Blu-ray's playlists and title list as JSON
//!   disc bdinfo SOURCE                               a Blu-ray's information files dumped (commands by name)
//!   disc playlist SOURCE N OUT                       Blu-ray playlist N's stream (its items joined) written out
//!   disc bdcheck SOURCE [--fault panic|hang]         a (damaged) Blu-ray's playlists listed, read and probed (JSON)
//!   disc dvdcheck SOURCE [--fault panic|hang]        a (damaged) DVD's titles listed, read and probed (JSON)
//!   disc navcheck SOURCE [--seed X] [--fault panic|hang]
//!                                                    a (damaged) DVD's navigation driven with no pictures (JSON)
//!   disc speed SOURCE PATH [--chunk K]               a whole file read through the disc, then the same octets
//!                                                    of PLAIN (--plain FILE) read as a file, taking turns, MB/s
//!   disc mutate IMAGE CASES [--seed X] [--fault panic|hang]
//!
//! mutate damages the sectors an undamaged open reads (the volume and file system structures) in a copy kept in
//! memory: bits flipped, fields set to edge values with their descriptor tags made whole again (so the readers
//! trust them), sectors zeroed or swapped, the disc cut short; then opens it and reads up to 1 MB of every file.
//! One line of JSON: cases, listed (and of those: with notes, with another file count, file reads that failed),
//! errors (refused), the slowest case, peak private memory. Exit codes: 0 all well, 2 a
//! case ran past 20 s (a hang); a panic ends the process with 0xc0000409. Controls: --fault panic panics in the
//! fourth case's reads (the exit code must show it), --fault hang stalls the fourth case (exit code 2).

use reelport::disc::block::{BlockSource, ImageFile, SECTOR};
use reelport::disc::{Disc, Options};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// An image with some sectors replaced, the sectors read recorded, and a fault to plant.
struct Damaged {
    inner: ImageFile,
    edits: HashMap<u64, Vec<u8>>,
    total: u64,
    seen: Arc<Mutex<BTreeSet<u64>>>,
    fault: Option<&'static str>,
}

impl BlockSource for Damaged {
    fn sectors(&self) -> u64 {
        self.total
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        match self.fault {
            Some("panic") => panic!("planted panic"),
            Some("hang") => std::thread::sleep(Duration::from_secs(3600)),
            _ => {}
        }
        self.inner.read(sector, buf)?;
        let n = (buf.len() / SECTOR) as u64;
        if n <= 4 {
            self.seen.lock().unwrap().extend(sector..sector + n);
        }
        for k in 0..n {
            if let Some(e) = self.edits.get(&(sector + k)) {
                buf[k as usize * SECTOR..(k as usize + 1) * SECTOR].copy_from_slice(e);
            }
        }
        Ok(())
    }
    fn kind(&self) -> &'static str {
        "image"
    }
    fn name(&self) -> &str {
        self.inner.name()
    }
}

/// The tag over a sector made whole again (its CRC length kept), when it starts with one.
fn retag(s: &mut [u8]) {
    let n = u16::from_le_bytes([s[10], s[11]]) as usize;
    if 16 + n <= s.len() {
        let c = reelport::disc::udf::crc(&s[16..16 + n]);
        s[8..10].copy_from_slice(&c.to_le_bytes());
    }
    let sum = s[..16].iter().enumerate().filter(|&(i, _)| i != 4).fold(0u8, |a, (_, &v)| a.wrapping_add(v));
    s[4] = sum;
}

fn read_sector(img: &mut ImageFile, s: u64) -> Vec<u8> {
    let mut b = vec![0u8; SECTOR];
    let _ = img.read(s, &mut b);
    b
}

fn damage(path: &Path, meta: &[u64], rng: &mut Rng) -> (HashMap<u64, Vec<u8>>, Option<u64>) {
    let mut img = ImageFile::open(path).unwrap();
    let mut edits: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut total = None;
    for _ in 0..1 + rng.below(4) {
        let s = meta[rng.below(meta.len() as u64) as usize];
        let mut sec = edits.remove(&s).unwrap_or_else(|| read_sector(&mut img, s));
        match rng.below(8) {
            0 => {
                for _ in 0..1 + rng.below(8) {
                    let i = rng.below(SECTOR as u64) as usize;
                    sec[i] ^= 1 << rng.below(8);
                }
            }
            1 => {
                let i = (rng.below(SECTOR as u64 / 4) * 4) as usize;
                let v = [0u32, 1, 0x7fff_ffff, 0xffff_ffff, 0x3fff_f800, 0xc000_0800, 0x8000_0000][rng.below(7) as usize];
                sec[i..i + 4].copy_from_slice(&v.to_le_bytes());
                retag(&mut sec);
            }
            2 => {
                let i = (rng.below(SECTOR as u64 / 2) * 2) as usize;
                let v = [0u16, 0xffff, 0x8000, 1][rng.below(4) as usize];
                sec[i..i + 2].copy_from_slice(&v.to_le_bytes());
                retag(&mut sec);
            }
            3 => {
                for _ in 0..1 + rng.below(16) {
                    let i = rng.below(SECTOR as u64) as usize;
                    sec[i] = rng.next() as u8;
                }
                retag(&mut sec);
            }
            4 => sec.fill(0),
            5 => sec = read_sector(&mut img, meta[rng.below(meta.len() as u64) as usize]),
            6 => {
                // an ISO 9660 directory record's place or length (both byte orders) set to an edge value
                let i = rng.below(SECTOR as u64 - 10) as usize;
                let v = [0u32, 0xffff_ffff, 0x7fff_ffff, 20][rng.below(4) as usize];
                sec[i..i + 4].copy_from_slice(&v.to_le_bytes());
                sec[i + 4..i + 8].copy_from_slice(&v.to_be_bytes());
            }
            _ => total = Some(17 + rng.below(img.sectors())),
        }
        edits.insert(s, sec);
    }
    (edits, total)
}

fn private_peak_mb() -> f64 {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        sizes: [usize; 8],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.sizes[7] as f64 / 1048576.0
}

/// A (damaged) DVD opened as a player opens it: the titles listed, each title read whole through its reader (at most
/// 256 MB) and probed (the program stream scanned, its sound opened); one line of JSON. --fault panic|hang plants a
/// panic or a stall in the first title's read (the mutation loop's controls).
fn dvdcheck(source: &str, fault: Option<String>) {
    use std::io::Read;
    let t0 = Instant::now();
    let (mut titles, mut read_ok, mut probed, mut refused) = (0, 0, 0, 0);
    let mut errors: Vec<String> = Vec::new();
    let mut octets = 0u64;
    match reelport::disc::dvd::Dvd::open(Path::new(source)) {
        Err(e) => errors.push(e),
        Ok(d) => {
            let d = Arc::new(d);
            if let Err(e) = d.json() {
                errors.push(e);
            }
            titles = d.title_count();
            for n in 1..=titles.min(99) {
                match fault.as_deref() {
                    Some("panic") => panic!("planted panic"),
                    Some("hang") => std::thread::sleep(Duration::from_secs(3600)),
                    _ => {}
                }
                match d.reader(n) {
                    Ok(mut r) => {
                        let mut buf = vec![0u8; 1 << 20];
                        let mut got = 0u64;
                        let ok = loop {
                            match r.read(&mut buf) {
                                Ok(0) => break true,
                                Ok(k) => {
                                    got += k as u64;
                                    if got >= 256 << 20 {
                                        break true;
                                    }
                                }
                                Err(e) => {
                                    errors.push(e.to_string());
                                    break false;
                                }
                            }
                        };
                        octets += got;
                        read_ok += ok as u32;
                        let _ = r.chapter_starts(0);
                        let _ = r.time_index();
                    }
                    Err(e) => {
                        refused += (e == reelport::disc::dvd::PROTECTED) as u32;
                        errors.push(e);
                    }
                }
                match reelport::media::probe(&reelport::disc::dvd::title_path(Path::new(source), n)) {
                    Ok(_) => probed += 1,
                    Err(e) => errors.push(e),
                }
            }
        }
    }
    errors.sort();
    errors.dedup();
    let first: Vec<String> = errors.iter().take(4).map(|e| format!("{e:?}")).collect();
    println!(
        "{{\"titles\":{titles},\"read_whole\":{read_ok},\"probed\":{probed},\"refused\":{refused},\"octets\":{octets},\"errors\":{},\"first_errors\":[{}],\"ms\":{:.1},\"peak_private_mb\":{:.1}}}",
        errors.len(),
        first.join(","),
        t0.elapsed().as_secs_f64() * 1000.0,
        private_peak_mb()
    );
}

/// A Blu-ray's information files dumped: the index's objects, every movie object's commands by name, each playlist's
/// items, marks and stream tables, each clip's STC sequences, streams and first entry points.
fn bdinfo(source: &str) {
    use reelport::disc::bd::*;
    let d = match Bluray::open(Path::new(source)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    println!("root {} names {:?} index {} first_play {:?} top_menu {:?}", d.root, d.names, d.index.version, d.index.first_play, d.index.top_menu);
    for (k, t) in d.index.titles.iter().enumerate() {
        println!("title {} {:?}", k + 1, t);
    }
    for (k, o) in d.objects.iter().enumerate() {
        println!("object {k} resume {} menu_mask {} title_mask {}", o.resume, o.menu_call_mask, o.title_search_mask);
        for (i, c) in o.cmds.iter().enumerate() {
            println!("  {i:3}: {}", c.describe());
        }
    }
    for p in d.playlists.values() {
        println!("playlist {:05} v{} type {} {:.3} s, {} items, {} sub-paths, marks {:?}", p.number, p.version, p.playback_type, p.seconds(), p.items.len(), p.sub_paths.len(), p.marks);
        for (k, i) in p.items.iter().enumerate().take(8) {
            println!("  item {k} clip {} {} cc {} stc {} in {} out {} still {} angles {:?} stn {:?}", i.clip, i.codec, i.connection, i.stc_id, i.in_time, i.out_time, i.still_mode, i.angles, i.stn);
        }
        for s in &p.sub_paths {
            println!("  sub-path type {} clips {:?}", s.kind, s.clips);
        }
    }
    let mut clips: Vec<String> = d.playlists.values().flat_map(|p| p.items.iter().map(|i| i.clip.clone())).collect();
    clips.sort();
    clips.dedup();
    for c in clips {
        match d.clip(&c) {
            Ok(c) => {
                let ep = c.video_ep();
                println!("clip {} app {} packets {} stc {:?} streams {:?} ep {} first {:?} last {:?}", c.name, c.application, c.packets, c.stc, c.streams, ep.len(), &ep[..ep.len().min(3)], ep.last());
            }
            Err(e) => println!("clip {c}: {e}"),
        }
    }
    println!("title list {:?}", d.title_list());
    println!("first playlist {:?} main {}", d.first_playlist(), d.main_feature());
    println!("notes {:?}", d.notes);
}

/// A (damaged) Blu-ray's playlists listed and each read whole (at most 256 MB) and probed (JSON, as dvdcheck).
fn bdcheck(source: &str, fault: Option<String>) {
    use std::io::Read;
    let t0 = Instant::now();
    let (mut playlists, mut read_ok, mut probed, mut refused) = (0, 0, 0, 0);
    let mut errors: Vec<String> = Vec::new();
    let mut octets = 0u64;
    match reelport::disc::bd::Bluray::open(Path::new(source)) {
        Err(e) => {
            refused += (e == reelport::disc::dvd::PROTECTED) as u32;
            errors.push(e)
        }
        Ok(d) => {
            let d = Arc::new(d);
            let _ = d.json();
            let mut vm = reelport::disc::bd::Hdmv::new(&d);
            if let Err(e) = vm.start() {
                errors.push(e);
            }
            let numbers: Vec<u32> = d.playlists.keys().copied().take(99).collect();
            playlists = numbers.len();
            for n in numbers {
                match fault.as_deref() {
                    Some("panic") => panic!("planted panic"),
                    Some("hang") => std::thread::sleep(Duration::from_secs(3600)),
                    _ => {}
                }
                match d.reader(n) {
                    Ok(mut r) => {
                        let mut buf = vec![0u8; 1 << 20];
                        let mut got = 0u64;
                        let ok = loop {
                            match r.read(&mut buf) {
                                Ok(0) => break true,
                                Ok(k) => {
                                    got += k as u64;
                                    if got >= 256 << 20 {
                                        break true;
                                    }
                                }
                                Err(e) => {
                                    errors.push(e.to_string());
                                    break false;
                                }
                            }
                        };
                        octets += got;
                        read_ok += ok as u32;
                        let _ = r.chapter_times();
                        let _ = r.time_index();
                    }
                    Err(e) => errors.push(e),
                }
                match reelport::media::probe(&reelport::disc::bd::playlist_path(Path::new(source), n)) {
                    Ok(_) => probed += 1,
                    Err(e) => errors.push(e),
                }
            }
        }
    }
    errors.sort();
    errors.dedup();
    let first: Vec<String> = errors.iter().take(4).map(|e| format!("{e:?}")).collect();
    println!(
        "{{\"playlists\":{playlists},\"read_whole\":{read_ok},\"probed\":{probed},\"refused\":{refused},\"octets\":{octets},\"errors\":{},\"first_errors\":[{}],\"ms\":{:.1},\"peak_private_mb\":{:.1}}}",
        errors.len(),
        first.join(","),
        t0.elapsed().as_secs_f64() * 1000.0,
        private_peak_mb()
    );
}

/// A (damaged) DVD's navigation driven as the player drives it, with no pictures: first play, then 400 events of a
/// seeded walk. Each part played has its NAV packs read (at most 2,000 sectors) and their highlight information
/// handed to the machine in order; then the part ends or a still runs out, keys and menu keys are pressed, buttons
/// selected and activated. After a stop or an error a title is played. One line of JSON: parts, NAV packs, keys,
/// stops, errors (and of those, loops), the first errors, peak private memory. --fault panic|hang plants a panic or
/// a stall in the first part (the mutation loop's controls).
fn navcheck(source: &str, seed: u64, fault: Option<String>) {
    use reelport::disc::dvd::{Dvd, PartSpec};
    use reelport::disc::nav::{Key, Nav, Next};
    const KEYS: [Key; 8] = [Key::Up, Key::Down, Key::Left, Key::Right, Key::Activate, Key::TitleMenu, Key::RootMenu, Key::Resume];
    let t0 = Instant::now();
    let (mut parts, mut packs, mut keys, mut stops, mut stills, mut loops) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    let mut errors: Vec<String> = Vec::new();
    let mut first_play = String::new();
    match Dvd::open(Path::new(source)) {
        Err(e) => errors.push(e),
        Ok(d) => {
            let d = Arc::new(d);
            let count = d.title_count().max(1) as u64;
            let mut rng = Rng(seed | 1);
            let mut n = Nav::new(d.clone());
            let mut next = n.start();
            first_play = match &next {
                Ok(Next::Play(p)) => format!("{:?}", p.dom),
                Ok(x) => format!("{x:?}"),
                Err(e) => format!("error: {e}"),
            };
            for _ in 0..400 {
                match next {
                    Ok(Next::Play(p)) => {
                        parts += 1;
                        if parts == 1 {
                            match fault.as_deref() {
                                Some("panic") => panic!("planted panic"),
                                Some("hang") => std::thread::sleep(Duration::from_secs(3600)),
                                _ => {}
                            }
                        }
                        let t = match p.title {
                            Some(tt) => d.title(tt),
                            None => d.part(&PartSpec { dom: p.dom, pgcn: p.pgcn, first: p.first, last: p.last }),
                        };
                        if let Ok(v) = t.and_then(|t| d.nav_packs(&t, 2000)) {
                            for (_, pci) in v.iter().take(40) {
                                packs += 1;
                                if let Err(e) = n.set_hli(pci.hli.clone()) {
                                    errors.push(e);
                                }
                            }
                        }
                    }
                    Ok(Next::Stop) => stops += 1,
                    Ok(Next::Still(_)) => stills += 1,
                    Ok(Next::Same) => {}
                    Err(e) => {
                        loops += e.contains("(a loop)") as u32;
                        errors.push(e);
                    }
                }
                next = if n.stopped {
                    n.play_title(1 + rng.below(count) as u32)
                } else {
                    match rng.below(8) {
                        0..=2 => n.ended(),
                        3 => n.still_over(),
                        4 => {
                            n.wide = rng.below(2) == 0;
                            n.select(1 + rng.below(8) as u8).map(|x| x.unwrap_or(Next::Same))
                        }
                        _ => {
                            keys += 1;
                            n.key(KEYS[rng.below(8) as usize]).map(|x| x.unwrap_or(Next::Same))
                        }
                    }
                };
                let _ = (n.json(), n.highlight());
            }
        }
    }
    let count = errors.len();
    errors.sort();
    errors.dedup();
    let first: Vec<String> = errors.iter().take(4).map(|e| format!("{e:?}")).collect();
    println!(
        "{{\"first_play\":{first_play:?},\"parts\":{parts},\"nav_packs\":{packs},\"keys\":{keys},\"stills\":{stills},\"stops\":{stops},\"errors\":{count},\"loops\":{loops},\"first_errors\":[{}],\"ms\":{:.1},\"peak_private_mb\":{:.1}}}",
        first.join(","),
        t0.elapsed().as_secs_f64() * 1000.0,
        private_peak_mb()
    );
}

fn mutate(path: &Path, cases: u64, seed: u64, fault: Option<&'static str>) {
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let clean = Damaged { inner: ImageFile::open(path).unwrap(), edits: HashMap::new(), total: ImageFile::open(path).unwrap().sectors(), seen: seen.clone(), fault: None };
    let d = Disc::from_source(Box::new(clean), &Options::default()).expect("the undamaged image opens");
    let files = d.entries.iter().filter(|e| !e.dir).count();
    drop(d);
    let meta: Vec<u64> = seen.lock().unwrap().iter().copied().collect();
    let started = Arc::new(AtomicU64::new(u64::MAX));
    {
        // the watchdog: a case running past 20 s is a hang
        let started = started.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let s = started.load(Ordering::Acquire);
            if s != u64::MAX && now_ms() - s > 20_000 {
                println!("{{\"hang\":true}}");
                std::process::exit(2);
            }
        });
    }
    let mut rng = Rng(seed | 1);
    let (mut listed, mut errors, mut slowest, mut read) = (0u64, 0u64, 0f64, 0u64);
    let (mut noted, mut other_files, mut read_errors) = (0u64, 0u64, 0u64);
    let t0 = Instant::now();
    let mut buf = vec![0u8; 1 << 16];
    for case in 0..cases {
        let (edits, total) = damage(path, &meta, &mut rng);
        let inner = ImageFile::open(path).unwrap();
        let total = total.unwrap_or(inner.sectors());
        let f = if case == 3 { fault } else { None };
        let src = Damaged { inner, edits, total, seen: Arc::new(Mutex::new(BTreeSet::new())), fault: f };
        let c0 = Instant::now();
        started.store(now_ms(), Ordering::Release);
        match Disc::from_source(Box::new(src), &Options::default()) {
            Ok(d) => {
                listed += 1;
                noted += !d.notes.is_empty() as u64;
                other_files += (d.entries.iter().filter(|e| !e.dir).count() != files) as u64;
                for e in d.entries.iter().filter(|e| !e.dir) {
                    let mut at = 0;
                    while at < e.size.min(1 << 20) {
                        match d.read(&e.path, at, &mut buf) {
                            Ok(0) => break,
                            Err(_) => {
                                read_errors += 1;
                                break;
                            }
                            Ok(n) => {
                                at += n as u64;
                                read += n as u64;
                            }
                        }
                    }
                }
            }
            Err(_) => errors += 1,
        }
        started.store(u64::MAX, Ordering::Release);
        slowest = slowest.max(c0.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "{{\"image\":{:?},\"files\":{files},\"structure_sectors\":{},\"cases\":{cases},\"listed\":{listed},\"with_notes\":{noted},\"other_file_count\":{other_files},\"read_errors\":{read_errors},\"errors\":{errors},\"read_mb\":{:.1},\"seconds\":{:.1},\"slowest_ms\":{slowest:.1},\"peak_private_mb\":{:.1}}}",
        path.display().to_string(),
        meta.len(),
        read as f64 / 1048576.0,
        t0.elapsed().as_secs_f64(),
        private_peak_mb()
    );
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let o = Options { iso9660: flag("--iso9660"), no_joliet: flag("--no-joliet"), ..Options::default() };
    match args.get(1).map(String::as_str) {
        Some("list") => match Disc::open(&args[2], &o) {
            Ok(d) => println!("{}", d.json()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Some("titles") => match reelport::disc::dvd::Dvd::open(Path::new(&args[2])).and_then(|d| d.json()) {
            Ok(j) => println!("{j}"),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Some("title") => {
            // a title's stream written out (its cells joined in play order)
            use std::io::Read;
            let path = reelport::disc::dvd::title_path(Path::new(&args[2]), args[3].parse().expect("a title number"));
            let mut r = match reelport::disc::dvd::open_reader(&path) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let mut out = Vec::new();
            if let Err(e) = r.read_to_end(&mut out) {
                eprintln!("{e}");
                std::process::exit(1);
            }
            std::fs::write(&args[4], &out).unwrap();
            let cells: Vec<String> = r.title.cells.iter().map(|c| format!("[{},{},{},{:.3}]", c.pgc, c.first, c.sectors, c.secs)).collect();
            let index = r.time_index().len();
            println!("{{\"octets\":{},\"cells\":[{}],\"chapters\":{:?},\"index\":{index}}}", out.len(), cells.join(","), r.title.chapters);
        }
        Some("bd") => match reelport::disc::bd::Bluray::open(Path::new(&args[2])) {
            Ok(d) => println!("{}", d.json()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Some("bdinfo") => bdinfo(&args[2]),
        Some("playlist") => {
            // a playlist's stream written out (its items joined, time stamps and counters carried on)
            use std::io::Read;
            let path = reelport::disc::bd::playlist_path(Path::new(&args[2]), args[3].parse().expect("a playlist number"));
            let mut r = match reelport::disc::bd::open_reader(&path) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let mut out = Vec::new();
            if let Err(e) = r.read_to_end(&mut out) {
                eprintln!("{e}");
                std::process::exit(1);
            }
            std::fs::write(&args[4], &out).unwrap();
            let segs: Vec<String> = r.segments.iter().map(|s| format!("[{},{:?},{},{},{},{},{:?}]", s.item, s.file, s.from, s.to, s.at, s.shift, s.cc)).collect();
            println!("{{\"octets\":{},\"segments\":[{}],\"chapters\":{:?},\"items\":{:?},\"index\":{}}}", out.len(), segs.join(","), r.chapter_times(), r.item_times(), r.time_index().len());
        }
        Some("bdcheck") => bdcheck(&args[2], opt("--fault")),
        Some("dvdcheck") => dvdcheck(&args[2], opt("--fault")),
        Some("navcheck") => navcheck(&args[2], opt("--seed").map_or(1, |x| x.parse().expect("a seed")), opt("--fault")),
        Some("cat") => {
            let d = Disc::open(&args[2], &o).unwrap_or_else(|e| panic!("{e}"));
            let size = d.find(&args[3]).expect("no such file").size;
            let mut out = vec![0u8; size as usize];
            d.read(&args[3], 0, &mut out).unwrap();
            std::fs::write(&args[4], out).unwrap();
        }
        Some("speed") => {
            let chunk: usize = opt("--chunk").map_or(1 << 20, |c| c.parse().unwrap());
            let plain = opt("--plain");
            let mut buf = vec![0u8; chunk];
            let mut rows = Vec::new();
            for round in 0..4 {
                let t = Instant::now();
                let d = Disc::open(&args[2], &o).unwrap();
                let open_ms = t.elapsed().as_secs_f64() * 1000.0;
                let size = d.find(&args[3]).expect("no such file").size;
                let t = Instant::now();
                let mut at = 0;
                while at < size {
                    at += d.read(&args[3], at, &mut buf).unwrap() as u64;
                }
                let disc_s = t.elapsed().as_secs_f64();
                let plain_s = plain.as_ref().map(|p| {
                    use std::io::Read;
                    let t = Instant::now();
                    let mut f = std::fs::File::open(p).unwrap();
                    while f.read(&mut buf).unwrap() > 0 {}
                    t.elapsed().as_secs_f64()
                });
                if round > 0 {
                    rows.push(format!(
                        "{{\"open_ms\":{open_ms:.2},\"disc_mb_s\":{:.0},\"plain_mb_s\":{}}}",
                        size as f64 / 1048576.0 / disc_s,
                        plain_s.map_or("null".into(), |s| format!("{:.0}", size as f64 / 1048576.0 / s))
                    ));
                }
            }
            println!("[{}]", rows.join(","));
        }
        Some("mutate") => {
            let cases: u64 = args[3].parse().unwrap();
            let seed = opt("--seed").map_or(0x5eed, |s| s.parse().unwrap());
            let fault: Option<&'static str> = match opt("--fault").as_deref() {
                Some("panic") => Some("panic"),
                Some("hang") => Some("hang"),
                _ => None,
            };
            mutate(Path::new(&args[2]), cases, seed, fault);
        }
        _ => {
            eprintln!("disc list|cat|speed|mutate ... (see the source's first lines)");
            std::process::exit(1);
        }
    }
}
