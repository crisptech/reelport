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
