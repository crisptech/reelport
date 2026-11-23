//! Speed and equalizer measuring tool: runs a sound file through the player's own sound pipeline (decoding,
//! mixing, resampling, time stretch, equalizer, volume and limiter: sound::Pipeline, the code the sound thread
//! runs) in 10 ms pieces, as the device writer takes them, and writes what the device would get as a 32-bit
//! float WAV (what the track plays: the silence the device would get past the end is left out). Prints one
//! line of JSON (frames written, the silent frames left out (`padded_frames`), seconds of CPU and of wall
//! time, x real time by the wall clock
//! (one thread; Windows' CPU times count in 15.6 ms ticks, too coarse for a short file), the stretcher's and
//! limiter's counts).
//!
//!   dsp IN.wav OUT.wav [--rate 48000] [--channels 2] [--speed S] [--eq PRESET | --bands b1,...,b10]
//!       [--preamp DB] [--volume V] [--changes T:S,T:S,...] [--eq-changes T:PRESET,...]
//!       [--no-transients] [--no-limiter] [--no-glide] [--fault-band I:DB] [--restart-control]
//!       [--resample-control S] [--timeline OUT.csv] [--old-clock] [--start-onset]
//!
//! --timeline writes the media time line the sound clock would follow: one "output frame,media seconds,speed"
//! line per segment.
//! --changes / --eq-changes switch the speed / equalizer preset (or "off") at output times in seconds.
//! Controls: --no-transients (the onset rule off), --restart-control (a speed change restarts the stretcher),
//! --resample-control S (plain resampling to 1/S of the length: the pitch moves), --fault-band I:DB (band I's
//! filter gain DB wrong), --no-limiter, --no-glide (equalizer changes at once, filter state reset),
//! --old-clock (the stage 8b time line: the clock catches up with an onset frame over several hops),
//! --start-onset (stage 8b: the first block after a start counts as an onset).

use reelport::sound::{eq, Controls, Pipeline, Track};
use std::io::Write;

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

fn eq_settings(name: &str, preamp: Option<f64>) -> Result<eq::Settings, String> {
    if name == "off" {
        return Ok(eq::Settings::default());
    }
    let p = eq::preset(name).ok_or_else(|| format!("no preset {name:?}"))?;
    Ok(eq::Settings { enabled: true, preamp: preamp.unwrap_or(p.preamp), bands: p.bands })
}

fn write_wav(path: &str, data: &[f32], rate: u32, ch: u16) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let bytes = (data.len() * 4) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + bytes).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&3u16.to_le_bytes())?;
    f.write_all(&ch.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * ch as u32 * 4).to_le_bytes())?;
    f.write_all(&(ch * 4).to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&bytes.to_le_bytes())?;
    for v in data {
        f.write_all(&v.to_le_bytes())?;
    }
    Ok(())
}

fn cpu_seconds() -> f64 {
    // SAFETY: GetProcessTimes on the current process with four out-parameters
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(p: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
        }
        let (mut c, mut e, mut k, mut u) = (0, 0, 0, 0);
        GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        (k + u) as f64 / 1e7
    }
}

fn run() -> Result<String, String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        return Err("usage: dsp IN.wav OUT.wav [options] (see the source's head)".into());
    }
    let num = |n: &str, d: f64| arg(&args, n).map_or(Ok(d), |v| v.parse::<f64>().map_err(|e| format!("{n}: {e}")));
    let rate = num("--rate", 48000.0)? as u32;
    let ch = num("--channels", 2.0)? as u32;
    let mask = reelport::sound::flac::default_mask(ch);
    let file = std::fs::File::open(&args[1]).map_err(|e| format!("{}: {e}", args[1]))?;
    let track = Track::open(Box::new(std::io::BufReader::new(file)))?;
    let duration = track.info.duration;
    if let Some(s) = arg(&args, "--resample-control") {
        // the control: plain resampling, so the length changes with the pitch
        let s: f64 = s.parse().map_err(|e| format!("--resample-control: {e}"))?;
        let mut pipe = Pipeline::new(Some(track), rate, ch, mask);
        let mut all = Vec::new();
        while !pipe.done() {
            pipe.take(4800, &mut all);
        }
        let mut rs = reelport::sound::resample::Resampler::new((rate as f64 * s).round() as u32, rate, ch as usize);
        let mut out = Vec::new();
        rs.run(&all, &mut out);
        rs.flush(&mut out);
        write_wav(&args[2], &out, rate, ch as u16).map_err(|e| e.to_string())?;
        return Ok(format!("{{\"frames\":{},\"control\":\"resample\"}}", out.len() / ch as usize));
    }
    let mut pipe = Pipeline::new(Some(track), rate, ch, mask);
    let preamp = arg(&args, "--preamp").map(|v| v.parse::<f64>()).transpose().map_err(|e| format!("--preamp: {e}"))?;
    let mut c = Controls { speed: num("--speed", 1.0)?, volume: num("--volume", 1.0)?, ..Default::default() };
    if let Some(p) = arg(&args, "--eq") {
        c.eq = eq_settings(p, preamp)?;
    }
    if let Some(b) = arg(&args, "--bands") {
        let v: Vec<f64> = b.split(',').map(|x| x.trim().parse::<f64>()).collect::<Result<_, _>>().map_err(|e| format!("--bands: {e}"))?;
        if v.len() != eq::BANDS {
            return Err(format!("--bands needs {} values", eq::BANDS));
        }
        c.eq = eq::Settings { enabled: true, preamp: preamp.unwrap_or(0.0), bands: v.try_into().unwrap() };
    }
    if args.iter().any(|a| a == "--no-transients") {
        pipe.stretch.transients = false;
    }
    if args.iter().any(|a| a == "--no-limiter") {
        pipe.gain.no_limiter = true;
    }
    if args.iter().any(|a| a == "--no-glide") {
        pipe.eq.no_glide = true;
    }
    if args.iter().any(|a| a == "--old-clock") {
        pipe.stretch.smooth_onsets = true;
    }
    if args.iter().any(|a| a == "--start-onset") {
        pipe.stretch.start_onset = true;
    }
    if args.iter().any(|a| a == "--restart-control") {
        pipe.restart_on_change = true;
    }
    if let Some(f) = arg(&args, "--fault-band") {
        let (i, d) = f.split_once(':').ok_or("--fault-band I:DB")?;
        pipe.eq.fault_band = Some((i.parse().map_err(|_| "--fault-band I")?, d.parse().map_err(|_| "--fault-band DB")?));
    }
    let mut changes: Vec<(f64, Option<f64>, Option<eq::Settings>)> = Vec::new();
    if let Some(list) = arg(&args, "--changes") {
        for item in list.split(',') {
            let (t, s) = item.split_once(':').ok_or("--changes T:S,...")?;
            changes.push((t.parse().map_err(|_| "--changes T")?, Some(s.parse().map_err(|_| "--changes S")?), None));
        }
    }
    if let Some(list) = arg(&args, "--eq-changes") {
        for item in list.split(',') {
            let (t, p) = item.split_once(':').ok_or("--eq-changes T:PRESET,...")?;
            changes.push((t.parse().map_err(|_| "--eq-changes T")?, None, Some(eq_settings(p, None)?)));
        }
    }
    changes.sort_by(|a, b| a.0.total_cmp(&b.0));
    pipe.set_controls(c);
    pipe.seek(0.0);
    let piece = (rate / 100) as usize;
    let mut out = Vec::new();
    let mut segs = Vec::new();
    let (mut last_media, mut frames) = (0.0f64, 0usize);
    // the media time line of the output (what the sound clock follows): "output frame,media seconds,speed"
    let mut timeline = String::new();
    let cpu0 = cpu_seconds();
    let wall0 = std::time::Instant::now();
    let limit = ((duration.max(1.0) / 0.25 + 10.0) * rate as f64) as usize;
    while !pipe.done() && frames < limit {
        let t = frames as f64 / rate as f64;
        while changes.first().is_some_and(|x| x.0 <= t) {
            let (_, s, e) = changes.remove(0);
            if let Some(s) = s {
                c.speed = s;
            }
            if let Some(e) = e {
                c.eq = e;
            }
            pipe.set_controls(c);
        }
        segs.clear();
        pipe.take_timed(piece, &mut out, &mut segs);
        let mut at = frames;
        for s in &segs {
            timeline.push_str(&format!("{at},{:.7},{:.6}\n", s.media, s.speed));
            at += s.frames;
        }
        frames += piece;
        if let Some(s) = segs.last() {
            last_media = s.media + s.frames as f64 * s.speed / rate as f64;
        }
    }
    if let Some(path) = arg(&args, "--timeline") {
        std::fs::write(path, &timeline).map_err(|e| format!("{path}: {e}"))?;
    }
    let cpu = cpu_seconds() - cpu0;
    let wall = wall0.elapsed().as_secs_f64();
    // the silence the device would get past the end (the rest of the last piece, and the piece in which the end
    // was found) is not written: the file holds what the track plays
    let padded = (pipe.padded as usize).min(frames);
    let frames = frames - padded;
    out.truncate(frames * ch as usize);
    write_wav(&args[2], &out, rate, ch as u16).map_err(|e| e.to_string())?;
    let st = pipe.stretch.stats;
    let out_s = frames as f64 / rate as f64;
    Ok(format!(
        "{{\"frames\":{frames},\"padded_frames\":{padded},\"seconds\":{out_s:.4},\"media_end\":{last_media:.5},\"cpu_s\":{cpu:.4},\"wall_s\":{wall:.4},\"x_real_time\":{:.1},\"hops\":{},\"contiguous\":{},\"vocoder\":{},\"onsets\":{},\"kept\":{},\"given_up\":{},\"limited\":{},\"eq_miss_db\":{:.6}}}",
        if wall > 0.0 { out_s / wall } else { 0.0 },
        st.hops,
        st.contiguous,
        st.vocoder,
        st.onsets,
        st.kept,
        st.given_up,
        pipe.gain.limited,
        pipe.eq.miss
    ))
}

fn main() {
    match run() {
        Ok(j) => println!("{j}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
