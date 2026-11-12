# reelport

A media library for playing sound and video on Windows without FFmpeg, for Latheport 2.0.

**Status: M2, one format.** reelport plays **H.264 video in MP4**: its own MP4 reader and H.264 bookkeeping,
decoding on the graphics card through Direct3D 11 video (D3D11VA), and the decoded pictures staying on the card
from the decoder to the screen (the renderer samples the decoder's NV12 surfaces directly; no copy to system
memory, no colour conversion on the CPU). Pictures are shown on the vertical blank against the sound device's
clock. **Sound is not decoded yet**: the clock runs on a stream of silence. Other codecs and containers are not
supported yet.

`reelport.dll` opens its own window, Direct3D 11 device, file and sound device on its own threads, so the
first picture is up while the program that called it (a PyInstaller + PySide6 app, say) is still starting.

## Measured (M2, warm start, Windows 11, i5-12600K, RTX 4060, 169 Hz display)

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
The CPU and memory figures for reelport do not include sound decoding (VLC decodes the AAC track). Decoded
frames are bit-exact with FFmpeg's (450 frames on the RTX 4060, 120 on the Intel UHD 770). Cold start was not
measured. On the Intel UHD 770: first frame 460 ms, 2.7 % of a core, 0 dropped on 1080p30.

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

Pass null for `reserved`. `flags` is 0 for normal playback; 1024 decodes and draws on the Intel graphics
adapter, 1 presents black frames (a control for measuring); the rest are start-up experiments (see `flags` in
`reelport/src/lib.rs`). The window answers moves, resizes, Space (pause) and Esc (close) whatever the calling
thread is doing. With `REELPORT_TRACE` set to a file path, the trace is also written there.

## Requirements

Windows 10 or 11 and a graphics card with H.264 decoding through Direct3D 11 that offers the short slice
format (NVIDIA and Intel tested). 8-bit 4:2:0 H.264, frame pictures (no interlaced field pictures), in MP4
files that are not fragmented. Without a sound device the clock falls back to the system timer.

## Build

Requires Rust (stable, MSVC). No other crates and no Windows SDK are needed.

```
cargo build --release
cargo test --release
```

`target\release` then holds `reelport.dll` and `reelport-host.exe` (`reelport-host.exe [--flags N] VIDEO`).
`spike\build.py` also builds the Python host with PyInstaller (`hostA.exe [--flags N] [--control PORT] VIDEO`;
`--control` takes line commands for measuring: `seek S`, `pause`, `play`, `position`, `stats`, `quit`).

## License

MIT, see [LICENSE](LICENSE).
