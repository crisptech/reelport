//! Reads a picture subtitle track (a media file's first, or the one numbered; or a .sup or VobSub .idx file),
//! prints its packets, decodes it and writes each picture shown (M11 11g).
//!
//!     subs_pictures <file> [track] [--out DIR]
//!
//! With --out: DIR\pic<n>_<k>.rgba (straight RGBA) and DIR\pictures.json: {"size": [w, h], "shown": [{"start",
//! "end", "bitmaps": [{"x", "y", "w", "h", "file"}]}]}.

use reelport::media::{self, Kind};
use reelport::subs::picture;
use std::path::Path;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 2 {
        eprintln!("usage: subs_pictures <file> [track] [--out DIR]");
        std::process::exit(2);
    }
    let out = a.iter().position(|x| x == "--out").and_then(|i| a.get(i + 1)).map(Path::new);
    let path = Path::new(&a[1]);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let pics = if ext == "sup" {
        picture::read_sup(&std::fs::read(path).expect("read"))
    } else if ext == "idx" {
        picture::read_vobsub(path).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1)
        })
    } else {
        let id = match a.get(2).filter(|v| !v.starts_with("--")) {
            Some(v) => v.parse().expect("a track number"),
            None => {
                let m = media::probe(path).expect("probe");
                m.tracks.iter().find(|t| t.kind == Kind::Subtitle).map(|t| t.id).expect("a subtitle track")
            }
        };
        let p = picture::read_track(path, id).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1)
        });
        println!("{:?} track {id}: {} packets, private {} octets, video {:?}", p.codec, p.packets.len(), p.private.len(), p.video_size);
        for k in &p.packets {
            let head: Vec<String> = k.data.iter().take(16).map(|b| format!("{b:02x}")).collect();
            println!("{:10.3} ms  dur {:?}  {:6} octets  {}", k.ms, k.dur_ms, k.data.len(), head.join(" "));
        }
        picture::decode(&p)
    };
    println!("size {:?}, {} shown", pics.size, pics.shown.len());
    let mut json = Vec::new();
    for (n, s) in pics.shown.iter().enumerate() {
        let mut bms = Vec::new();
        for (k, b) in s.bitmaps.iter().enumerate() {
            println!("  {:9.3} - {:9.3} ms  {}x{} at {},{}", s.start_ms, s.end_ms, b.w, b.h, b.x, b.y);
            let file = format!("pic{n}_{k}.rgba");
            if let Some(dir) = out {
                std::fs::write(dir.join(&file), &b.rgba).expect("write a picture");
            }
            bms.push(format!("{{\"x\":{},\"y\":{},\"w\":{},\"h\":{},\"file\":\"{file}\"}}", b.x, b.y, b.w, b.h));
        }
        let end = if s.end_ms.is_finite() { format!("{}", s.end_ms) } else { "null".into() };
        json.push(format!("{{\"start\":{},\"end\":{end},\"bitmaps\":[{}]}}", s.start_ms, bms.join(",")));
    }
    if let Some(dir) = out {
        std::fs::write(dir.join("pictures.json"), format!("{{\"size\":[{},{}],\"shown\":[{}]}}", pics.size.0, pics.size.1, json.join(","))).expect("write json");
    }
}
