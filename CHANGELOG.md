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
