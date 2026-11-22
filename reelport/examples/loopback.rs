//! Listens to what the default sound device plays (WASAPI loopback, shared mode: nothing about the device or
//! its format is changed) and prints when sound starts and when each click or tone burst comes:
//!
//!   loopback SECONDS [--threshold DBFS] [--gap MS] [--ready FILE] [--live]
//!
//! One line of JSON: `onsets` (performance-counter seconds, the clock Python's time.perf_counter reads, of the
//! first sample above the threshold after at least GAP ms below it), `peak_dbfs`, `packets`. With --ready, FILE
//! is written once the capture runs (so a caller can start what it measures). With --live, `ready` is printed once
//! the capture runs and each onset as it comes (`onset T`), before the JSON line. Exit code 1: no loopback capture.

use std::io::Write;

use reelport::clock::Loopback;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let seconds: f64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5.0);
    let threshold_db: f64 = opt("--threshold").and_then(|v| v.parse().ok()).unwrap_or(-70.0);
    let gap_ms: f64 = opt("--gap").and_then(|v| v.parse().ok()).unwrap_or(150.0);
    let live = args.iter().any(|a| a == "--live");
    let lb = match Loopback::open() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if let Some(p) = opt("--ready") {
        let _ = std::fs::write(p, "ready");
    }
    if live {
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "ready");
        let _ = o.flush();
    }
    let threshold = 10f64.powf(threshold_db / 20.0) as f32;
    let rate = lb.format.rate as f64;
    let ch = lb.format.channels as usize;
    let mut onsets: Vec<f64> = Vec::new();
    let mut last_loud: Option<f64> = None;
    let mut peak = 0f32;
    let mut packets = 0u64;
    lb.run(seconds, |t0, data| {
        packets += 1;
        for (i, f) in data.chunks_exact(ch).enumerate() {
            let v = f.iter().fold(0f32, |a, &x| a.max(x.abs()));
            peak = peak.max(v);
            if v > threshold {
                let t = t0 + i as f64 / rate;
                if last_loud.is_none_or(|l| t - l > gap_ms / 1000.0) {
                    onsets.push(t);
                    if live {
                        let mut o = std::io::stdout().lock();
                        let _ = writeln!(o, "onset {t:.6}");
                        let _ = o.flush();
                    }
                }
                last_loud = Some(t);
            }
        }
        true
    });
    let list: Vec<String> = onsets.iter().map(|t| format!("{t:.6}")).collect();
    println!(
        "{{\"onsets\":[{}],\"peak_dbfs\":{:.1},\"packets\":{packets},\"rate\":{},\"channels\":{ch},\"threshold_dbfs\":{threshold_db}}}",
        list.join(","),
        20.0 * (peak.max(1e-12) as f64).log10(),
        lb.format.rate
    );
}
