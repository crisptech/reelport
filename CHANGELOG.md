# Changelog

## Unreleased

- New library: reelport.dll with a plain C interface, usable from C, Rust and Python's ctypes.
- Plays H.264 video in MP4: its own MP4 reader (sample tables, edit lists), H.264 parameter sets, slice headers, picture order count, reference marking and output order, and decoding on the graphics card through Direct3D 11 video.
- Decoded pictures stay on the graphics card: the renderer samples the decoder's surfaces directly, with the colour matrix and range the stream asks for (BT.709 or BT.601 by picture size when it does not say).
- Pictures are shown on the vertical blank against the sound device's clock. Sound is not decoded yet: the clock runs on a stream of silence.
- `rp_quickstart` opens the file and starts playing: the window, the graphics device, the file and the sound device start in parallel on the library's own threads, so the first picture is up about 360 ms after launch from a PyInstaller + PySide6 host (VLC 3.0.24: about 620 to 650 ms).
- `rp_play`, `rp_pause`, `rp_seek` (shows the keyframe at or before the target at once, then the exact frame), `rp_position` and `rp_stats` (frames shown, late and dropped, the decoder in use, seek times).
- Playback uses 2.0 to 3.5 % of one CPU core for 1080p30 to 2160p60 H.264 (VLC 3.0.24: 5.0 to 8.3 %) and 49 to 65 MB of private memory (VLC: 84 to 187 MB), with no dropped frames.
- Decoded frames are bit-exact with FFmpeg's (450 frames on an RTX 4060, 120 on an Intel UHD 770).
- Flag 1024 decodes and draws on the Intel graphics adapter.
- The window answers moves, resizes (it redraws), Space (pause) and Esc (closes) whatever the calling program is doing.
- Start-up trace: named moments in ms since process creation, from `rp_trace` or written to the file named by `REELPORT_TRACE`.
- `rp_decode_frames`: a test aid that copies decoded frames back as NV12 for comparing with another decoder.
- `reelport-host.exe`: a small native program that starts the library first thing.
- A software H.264 decoder, written from the ITU-T H.264 standard: Baseline (without FMO/ASO), Main and High profile, 8-bit 4:2:0 frame pictures, CAVLC and CABAC, I, P and B slices, the 8x8 transform, custom scaling matrices, weighted prediction, several slices per picture and the deblocking filter. It is used by itself when the graphics card cannot decode a stream, and with flag 2048 when asked for; `rp_stats` names the decoder in use.
- The software decoder's frames are bit-exact with FFmpeg's on 2400 frames of the three corpus files and on 64 feature streams made with libx264, and with the reference decoder's on 100 of the 206 JVT conformance bitstreams; the other 106 use features outside its scope and are refused with a message (0 decode differently).
- The software decoder refuses, with a message: interlaced video (field pictures and MBAFF), monochrome, 4:2:2, 4:4:4, more than 8 bits, slice groups and arbitrary slice order, SP and SI slices, data partitioning, lossless macroblocks, and CABAC slices with cabac_init_idc 1 in streams that allow the 8x8 transform (not confirmed yet).
- Software decoding speed on an i5-12600K, one thread: 256, 299 and 86 frames per second for 1080p30, 1080p60 and 2160p60 H.264 (FFmpeg 9.0.1 with one thread: 345, 403 and 117), 571, 889 and 145 with 8 threads. SSE2 code (AVX2 for one filter) makes it 2.1 to 2.4 times faster than its scalar code.
- Playing with the software decoder: first picture after 346 to 367 ms (VLC 3.0.24 with software decoding: 1037 to 1069 ms), 67 to 191 MB of private memory (VLC: 179 to 598 MB), no dropped frames, and 14.0, 24.6 and 76.0 % of one CPU core for 1080p30, 1080p60 and 2160p60 (VLC: 13.8, 23.6 and 65.6 %), so slightly more processor time than VLC's software decoding for now.
- Damaged H.264 streams give an error or concealed pictures in the software decoder, never a crash: 6000 damaged files through it in the tests, 0 panics, 0 hangs.
- `h264soft.exe` (an example program): the software decoder on the command line for MP4 files and raw H.264 byte streams (decode to a file, compare with another decoder's frames, time).
- `tools/matrix.py` and `tools/conformance.py`: the bit-exactness checks against FFmpeg and the JVT conformance bitstreams.
- Plays Matroska (.mkv) and WebM files: its own reader, written from IETF RFC 9559, with all four lacing modes, Clusters of unknown size, and seeking with the file's Cues or, in files without Cues (live recordings), by scanning from the nearest keyframe seen.
- Damaged and hostile Matroska files are refused with a message (sizes beyond their parent or the file, long IDs or sizes, deep nesting, more than 128 tracks, compressed or encrypted tracks, interlaced video): 6000 damaged copies of the test files through the readers and the HEVC bookkeeping in the tests, 0 panics, 0 hangs, 0 lost surfaces.
- MP4 files now give their HEVC (`hvc1`, `hev1`), VP9 (`vp09`) and AV1 (`av01`) tracks too.
- Plays HEVC Main and Main 10 (4:2:0, 8 and 10 bits) in MP4 and Matroska, decoded on the graphics card through D3D11VA. 10-bit pictures stay 10-bit up to the shader and are rounded to 8 bits for the screen.
- Decoded frames are bit-exact with FFmpeg's: 4800 of 4800 frames over 11 H.264 and HEVC files in MP4 and Matroska on the RTX 4060, 720 of 720 HEVC frames on the Intel UHD 770.
- Playing HEVC against VLC 3.0.24 (1080p30 to 2160p60): first picture after 332 to 342 ms (VLC: 562 to 601 ms), seeks show the first picture in 5.8 to 7.5 ms and the exact frame in 9.8 to 10.6 ms (VLC: 66 to 105 ms), 1.8 to 3.1 % of one CPU core (VLC: 5.9 to 9.9 %), 37 to 47 MB of private memory (VLC: 89 to 226 MB), no dropped frames.
- `rp_decode_frames` gives 10-bit video as P010.
- VP9 tracks are found and named, and the file stops with a message: VP9 is not decoded yet.
- Plays AV1 (Main profile: 4:2:0, 8 and 10 bits) in MP4, Matroska and WebM, decoded on the graphics card through D3D11VA. reelport reads the sequence and frame headers, the tile groups and the eight reference slots itself, written from the AV1 specification. Superres, loop restoration, quantiser matrices, segmentation, several tiles and tile groups, frames shown again later (`show_existing_frame`) and film grain decode.
- AV1 headers as reelport reads them agree with FFmpeg's reading of the same files: 0 differences in 660,977 syntax elements of 16,318 frame headers over 19 files (`tools/av1trace.py`).
- AV1 film grain is applied by the graphics card. On the RTX 4060 the frames with grain are identical to FFmpeg's; the Intel UHD 770 adds grain of the same strength in its own pattern (up to 4 levels away from FFmpeg's, 0.47 on average), so its frames with grain are not identical.
- Refused by name: AV1 profiles 1 and 2 (4:4:4 and 4:2:2), monochrome, spatial layers, a picture size that changes inside the stream, and graphics cards without AV1 decoding (there is no software AV1 decoder).
- Damaged AV1 files give an error, never a crash: 20,000 damaged copies of the four AV1 test files, and of the frames inside them, through the reader, the headers and the reference bookkeeping in the tests: 0 panics, 0 lost surfaces.
- Works around an NVIDIA driver fault: the RTX 4060's driver (32.0.16.1714) ended the process at the 25th AV1 frame when each frame asked for a status report, so reelport asks for none.
- `av1headers.exe` (an example program) prints AV1 frame headers as reelport reads them; `tools/av1trace.py` compares them with FFmpeg's.
