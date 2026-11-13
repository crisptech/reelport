# reelport

A media library for playing sound and video on Windows without FFmpeg, for Latheport 2.0.

**Status: M3, one format, two decoders.** reelport plays **H.264 video in MP4**: its own MP4 reader and H.264
bookkeeping, and either

- decoding on the graphics card through Direct3D 11 video (D3D11VA), the decoded pictures staying on the card
  from the decoder to the screen (the default), or
- its own **software H.264 decoder**, written from the ITU-T H.264 standard, when the graphics card cannot decode
  the stream or when it is asked for (flag 2048). Each picture shown is then copied to a texture for the same
  renderer.

Pictures are shown on the vertical blank against the sound device's clock. **Sound is not decoded yet**: the
clock runs on a stream of silence. Other codecs and containers are not supported yet.

`reelport.dll` opens its own window, Direct3D 11 device, file and sound device on its own threads, so the
first picture is up while the program that called it (a PyInstaller + PySide6 app, say) is still starting.

## The software H.264 decoder

Decodes 8-bit 4:2:0 progressive (frame) pictures of the Baseline, Main and High profiles: CAVLC and CABAC, I, P and
B slices with every macroblock and sub-macroblock type, I_PCM, skip and direct prediction (spatial and temporal),
the 4x4 and 8x8 transforms with flat and custom scaling matrices, quarter-sample motion with several references,
bi-prediction, explicit and implicit weighted prediction, constrained intra prediction, several slices per
picture and the deblocking filter with all of its slice options. Vector code (SSE2, part of every 64-bit x86
processor; AVX2 for one filter when the processor has it) with scalar versions the tests compare it against.
Pictures are decoded on worker threads, each waiting for the pictures it predicts from.

It refuses, with a message that says why: interlaced video (field pictures and MBAFF), monochrome (4:0:0), 4:2:2
and 4:4:4, more than 8 bits, slice groups and arbitrary slice order (FMO/ASO), SP and SI slices, data partitioning,
lossless (transform bypass) macroblocks, and CABAC slices with `cabac_init_idc` 1 in streams that allow the 8x8
transform (one column of context start values is not confirmed yet; x264, the common encoder, always writes 0).
Damaged streams give an error or concealed pictures, never a crash.

### Checked against FFmpeg and the JVT conformance suite

Every comparison is byte for byte on every frame (maximum difference 0), with FFmpeg 9.0.1 as a black box.

| what | streams | identical | refused | differing |
|---|---|---|---|---|
| Corpus files (1080p30, 1080p60, 2160p60): first 10 s and 2 s at three mid-GOP positions, through `reelport.dll` | 3 (2400 frames) | 3 | 0 | 0 |
| Feature streams made with libx264 (`tools/matrix.py`): profiles, entropy coders, B-frame layouts, 1 to 16 references, weights, direct modes, slices, QPs, deblocking options, scaling matrices, constrained intra, fades, high motion | 67 | 64 | 3 | 0 |
| JVT conformance bitstreams (ITU-T H.264.1), against the reference decoder's frames (`tools/conformance.py`) | 206 | 100 | 106 | 0 |

The refused conformance streams: 73 interlaced, 21 in 4:2:2, 2 in 10 bits, 3 monochrome, 3 with slice groups, 2
with SP/SI slices and 2 with `cabac_init_idc` 1 and the 8x8 transform; the 3 refused libx264 streams are that last
case too. Controls: comparing against the next frame fails, a decode without the deblocking filter fails on
streams that use it (8 of 8 controls behave). Mutation loop: 6000 damaged copies of the test files through the
decoder, 0 panics, 0 hangs.

### Measured (Windows 11, i5-12600K, RTX 4060, FFmpeg 9.0.1, VLC 3.0.24)

Decoding only, frames per second, to memory (`h264soft bench` against `ffmpeg -hwaccel none -threads N -f null`),
the runs taking turns, medians of 5:

| file | reelport, 1 thread | 4 threads | 8 threads | FFmpeg, 1 thread | 4 threads | reelport / FFmpeg, 1 thread |
|---|---|---|---|---|---|---|
| H.264 1080p30 | 256 | 502 | 571 | 345 | 1040 | 0.74 |
| H.264 1080p60 | 299 | 677 | 889 | 403 | 1256 | 0.74 |
| H.264 2160p60 | 86 | 143 | 145 | 117 | 367 | 0.73 |

With the vector code off, one thread decodes 119, 133 and 35 frames per second (the vector code is worth 2.1 to
2.4 times).

Playing (30 s, players taking turns, CPU as % of one core by cycle counts, private memory, frames dropped of
frames shown). First frame: median of 5 launches.

| file | player | first frame | CPU | memory | dropped |
|---|---|---|---|---|---|
| H.264 1080p30 | VLC 3.0.24, software decoding | 1042 ms | 13.8 % | 179 MB | 0 of 908 |
| | reelport, software decoder | 353 ms | 14.0 % | 67 MB | 0 of 900 |
| | reelport, graphics card | 357 ms | 2.0 % | 50 MB | 0 of 900 |
| H.264 1080p60 | VLC 3.0.24, software decoding | 1037 ms | 23.6 % | 184 MB | 0 of 1800 |
| | reelport, software decoder | 346 ms | 24.6 % | 68 MB | 0 of 1800 |
| | reelport, graphics card | 374 ms | 3.4 % | 50 MB | 0 of 1800 |
| H.264 2160p60 | VLC 3.0.24, software decoding | 1069 ms | 65.6 % | 598 MB | 0 of 1800 |
| | reelport, software decoder | 367 ms | 76.0 % | 191 MB | 0 of 1800 |
| | reelport, graphics card | 365 ms | 3.6 % | 65 MB | 0 of 1800 |

So the software decoder shows its first picture three times sooner than VLC and uses a third of its memory, but it
needs slightly more processor time than VLC's software decoding (FFmpeg's decoder): 1 % more on 1080p30, 4 % more
on 1080p60 and 16 % more on 2160p60. By the project's rule (use our own software decoder for a codec only once
it is at least as fast as VLC's) it is **not yet the fallback of choice**; it is there for streams the graphics
card cannot decode. The CPU and memory figures for reelport do not include sound decoding (VLC decodes the AAC
track). Cold start was not measured.

## Measured (M2: the graphics card path against VLC's default)

VLC 3.0.24 and reelport (in the PyInstaller + PySide6 host) taking turns, read off the screen. First frame:
median of 9 launches. Seek: median of 8 seeks to far-apart seconds, first picture on screen (reelport shows the
keyframe at or before the target at once, then the exact frame). CPU: % of one core by cycle counts over 30 s of
playback. Memory: private bytes.

| file | player | first frame | seek | CPU | memory | dropped |
|---|---|---|---|---|---|---|
| H.264 1080p30 | VLC 3.0.24 | 625 ms | 91 ms | 5.0 % | 84 MB | 0 of 892 |
| | reelport | **363 ms** | **11 ms** | **2.0 %** | **50 MB** | 0 of 900 |
| H.264 1080p60 | VLC 3.0.24 | 620 ms | 70 ms | 8.0 % | 88 MB | 0 of 1800 |
| | reelport | **360 ms** | **11 ms** | **3.3 %** | **49 MB** | 0 of 1800 |
| H.264 2160p60 | VLC 3.0.24 | 650 ms | 87 ms | 8.3 % | 187 MB | 0 of 1799 |
| | reelport | **366 ms** | **11 ms** | **3.5 %** | **65 MB** | 0 of 1800 |

Seeks into the middle of a keyframe interval (the exact frame needs the pictures before it decoded) took
41 to 52 ms on screen for 1080p30 (VLC 104 to 193 ms) and 187 to 211 ms for 2160p60 (VLC 234 to 328 ms).
Decoded frames are bit-exact with FFmpeg's (450 frames on the RTX 4060, 120 on the Intel UHD 770). On the Intel
UHD 770: first frame 460 ms, 2.7 % of a core, 0 dropped on 1080p30.

## Interface

A plain C interface, usable from C, Rust and Python's ctypes:

```c
void*    rp_quickstart(const wchar_t* video, const wchar_t* reserved, uint32_t flags); // opens and plays; returns at once
intptr_t rp_window(void* h);                       // the window (HWND)
int      rp_is_open(void* h);                      // 1 until the window is closed
int      rp_wait(void* h, uint32_t ms);            // 1 once the window is closed
void     rp_play(void* h);
void     rp_pause(void* h);
int      rp_seek(void* h, double seconds);         // keyframe at or before at once, then the exact frame
double   rp_position(void* h);                     // seconds, from the playback clock
size_t   rp_stats(void* h, char* buf, size_t cap); // JSON: frames shown, late, dropped; decoder; clock; seek times
void     rp_mark(void* h, const char* name);       // adds a moment to the start-up trace
size_t   rp_trace(void* h, char* buf, size_t cap); // the trace as text (ms since process creation)
void     rp_close(void* h);
int      rp_decode_frames(const wchar_t* video, double start, uint32_t count, uint32_t flags,
                          rp_frame_cb cb, void* ctx); // test aid: decoded frames copied back as NV12
size_t   rp_last_error(char* buf, size_t cap);
```

Pass null for `reserved`. `flags` is 0 for normal playback (the graphics card decodes; the software decoder takes
over by itself when it cannot); 2048 decodes with the software decoder, 1024 decodes and draws on the Intel
graphics adapter, 1 presents black frames (a control for measuring); the rest are start-up experiments (see
`flags` in `reelport/src/lib.rs`). `rp_stats` names the decoder in use. The window answers moves, resizes, Space
(pause) and Esc (close) whatever the calling thread is doing. With `REELPORT_TRACE` set to a file path, the trace
is also written there.

## Requirements

Windows 10 or 11 with Direct3D 11. 8-bit 4:2:0 H.264, frame pictures (no interlaced video), in MP4 files that are
not fragmented. For decoding on the graphics card: H.264 decoding through Direct3D 11 with the short slice format
(NVIDIA and Intel tested). The software decoder needs a 64-bit x86 processor for its vector code (it has scalar
code for anything else). Without a sound device the clock falls back to the system timer.

## Build

Requires Rust (stable, MSVC). No other crates and no Windows SDK are needed.

```
cargo build --release
cargo test --release
```

`target\release` then holds `reelport.dll` and `reelport-host.exe` (`reelport-host.exe [--flags N] VIDEO`).
`spike\build.py` also builds the Python host with PyInstaller (`hostA.exe [--flags N] [--control PORT] VIDEO`;
`--control` takes line commands for measuring: `seek S`, `pause`, `play`, `position`, `stats`, `quit`).

`cargo build --release --examples` builds `h264soft.exe`, the software decoder on the command line:
`h264soft decode|compare|bench INPUT [OUT.yuv|REF.yuv] [--frames N] [--threads N] [--scalar]`, where INPUT is an
MP4 file or a raw H.264 byte stream. `tools\matrix.py` makes the libx264 feature streams and compares every frame
with FFmpeg's (FFmpeg on PATH); `tools\conformance.py` runs the JVT conformance bitstreams when their zip files
are under `work\conformance\h264\`.

## License

MIT, see [LICENSE](LICENSE).
