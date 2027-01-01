# Building

reelport needs the [typeport](https://github.com/crisptech/typeport) crate in the folder beside it (`reelport/Cargo.toml` names `../../typeport`), so clone both into one folder:

```
git clone https://github.com/crisptech/typeport
git clone https://github.com/crisptech/reelport
cd reelport
cargo build --release
cargo test --release
```

It needs Rust (stable; MSVC on Windows). typeport is the only dependency, and no Windows SDK is needed.

Windows: `target\release` then holds `reelport.dll` and `reelport-host.exe` (`reelport-host.exe [--flags N] VIDEO`). Linux: `target/release/libreelport.so`; to install the Python package, copy it into `python/reelport/` and run `pip install ./python`.

`spike\build.py` builds a Python test host with PyInstaller.

## Example programs

`cargo build --release --examples` builds these. Run one with no arguments, or read its source in `reelport/examples`, for its options.

| program | what it does |
|---|---|
| `storm`, `sessions`, `fuzz` | stress the interface: many threads, many sessions, damaged files |
| `h264soft`, `hevcsoft`, `vp8soft`, `vp9soft`, `av1soft` | a processor decoder on the command line: decode, compare, time |
| `av1headers`, `vp9headers` | print frame headers; `tools/av1trace.py` and `tools/vp9trace.py` compare them with FFmpeg's reading |
| `sound`, `dsp` | decode a sound track, seek in it; run the sound pipeline offline |
| `avi`, `ts`, `flv`, `disc` | show how a container or disc is read, and damage it |
| `subs_read`, `subs_render`, `subs_play`, `subs_pictures` | subtitle reading and drawing |
| `camtool`, `testcam`, `loopback` | the test camera and sound capture |

## Tools

`tools/matrix.py` makes libx264 streams and compares every frame with FFmpeg's (FFmpeg on PATH). `tools/conformance.py` runs the JVT conformance bitstreams. `tools/opus_compare.py` is RFC 6716's quality check written again in Python, and `tools/opus_vectors.py` runs the RFC 8251 vectors. `tools/*_tables.py` generate decoder tables from the specifications.
