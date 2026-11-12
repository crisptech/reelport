# reelport

A media library for playing sound and video on Windows without FFmpeg, for Latheport 2.0.

**Status: start-up spike only.** There is no demuxing, decoding, sound or playback yet. Today reelport holds
the M1 start-up spike: `reelport.dll` opens its own window, creates a Direct3D 11 device and a flip-model
swap chain on its own threads and shows a video's first frame, while the program that called it (a
PyInstaller + PySide6 app, say) is still starting. For the spike the first frame is read from a raw NV12 file
made with FFmpeg (`<video name>.first.nv12` next to the video), so the numbers below do not include demuxing
or decoding.

## Measured (M1, warm start, Windows 11, RTX 4060)

Time from launch to the first frame on screen, read off the screen, 9 launches each, VLC 3.0.24 and the two
hosts taking turns run by run:

| file | VLC 3.0.24 | Python host (PyInstaller + PySide6) | native host |
|---|---|---|---|
| h264-1080p30.mp4 | 621 ms | 333 ms (0.54x) | 230 ms (0.37x) |
| hevc-2160p60.mkv | 646 ms | 347 ms (0.54x) | 231 ms (0.36x) |

About 200 ms of that is the first Direct3D 11 device in the process (the GPU driver loading). Cold start
was not measured.

## Interface

A plain C interface, usable from C, Rust and Python's ctypes:

```c
void*    rp_quickstart(const wchar_t* video, const wchar_t* raw_or_null, uint32_t flags); // returns at once
intptr_t rp_window(void* h);                       // the window (HWND)
int      rp_is_open(void* h);                      // 1 until the window is closed
int      rp_wait(void* h, uint32_t ms);            // 1 once the window is closed
void     rp_mark(void* h, const char* name);       // adds a moment to the start-up trace
size_t   rp_trace(void* h, char* buf, size_t cap); // the trace as text (ms since process creation)
void     rp_close(void* h);
```

The window answers moves, resizes, Space and Esc (Esc closes it) whatever the calling thread is doing. With
`REELPORT_TRACE` set to a file path, the start-up trace is also written there.

## Build

Requires Rust (stable, MSVC) on Windows 10 or 11. No other crates and no Windows SDK are needed.

```
cargo build --release
cargo test --release
```

`target\release` then holds `reelport.dll` and `reelport-host.exe` (`reelport-host.exe [--flags N] [--raw FRAME] VIDEO`).
`spike\build.py` also builds the Python test host with PyInstaller.

## License

MIT, see [LICENSE](LICENSE).
