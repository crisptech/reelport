//! MPEG audio test streams from Windows' MPEG-2 audio encoder (layer I has no encoder in FFmpeg):
//!
//!   mpaenc IN.f32 OUT.mp2 --rate R --channels C --layer 1|2 --kbps K [--mode M]
//!
//! IN: interleaved 32-bit little-endian floats. M: eAVEncMPACodingMode (0 mono, 1 stereo, 2 dual channel, 3 joint
//! stereo). Every frame written is checked to carry the layer, rate, channels, bit rate and mode asked. Prints one
//! line of JSON; exit code 0 done, 1 an error (printed).

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<u32>().ok());
    let r = (|| -> Result<String, String> {
        if args.len() < 3 {
            return Err("usage: mpaenc IN.f32 OUT.mp2 --rate R --channels C --layer 1|2 --kbps K [--mode M]".into());
        }
        let raw = std::fs::read(&args[1]).map_err(|e| format!("can't read {}: {e}", args[1]))?;
        let pcm: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
        let (rate, channels) = (opt("--rate").ok_or("--rate")?, opt("--channels").ok_or("--channels")?);
        let (layer, kbps) = (opt("--layer").ok_or("--layer")? as u8, opt("--kbps").ok_or("--kbps")?);
        let out = reelport::sound::mf::encode_mpa(&pcm, rate, channels, layer, kbps, opt("--mode"))?;
        std::fs::write(&args[2], &out).map_err(|e| format!("can't write {}: {e}", args[2]))?;
        Ok(format!("{{\"octets\":{},\"layer\":{layer},\"rate\":{rate},\"channels\":{channels},\"kbps\":{kbps}}}", out.len()))
    })();
    match r {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
