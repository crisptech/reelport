# The session interface

The C interface, its times and what differs on Linux.

## Functions

A plain C interface, usable from C, Rust and Python's ctypes. [reelport/reelport.h](../reelport/reelport.h) is the
contract: every function, code, flag, structure and thread rule is written there. In short:

- **Sessions**: `rp_open(path, options)` makes a session (a window of its own, or a child of a host window,
  playing a file or empty); `rp_load` plays another file in the same window; `rp_close` ends it;
  `rp_handover(path)` passes a file to a running session that accepts handovers (a second launch of a player
  hands its file to the first). `rp_quickstart` (open and play at once) is kept as it was.
- **Playback**: `rp_play`, `rp_pause`, `rp_stop`, `rp_seek` (the exact frame; a newer seek replaces one still on
  its way), `rp_seek_fast` (the keyframe at or before, for dragging a slider), `rp_frame_step` (one frame on or back, paused), `rp_state`,
  `rp_get_times` (position and duration), `rp_position`, `rp_stats` (JSON).
- **Sound**: `rp_set_volume` (0 to 2), `rp_set_mute`, `rp_set_speed` (0.25 to 4, pitch kept), the equalizer
  (`rp_eq_set`, `rp_eq_get`, `rp_eq_bands`, `rp_eq_preset_count`, `rp_eq_preset`) and the sound outputs
  (`rp_devices_json`, `rp_set_device`, `rp_device`), switched while playing.
- **Tracks and media**: `rp_tracks_json`, `rp_select_track` (sound tracks change in place, a video track change
  restarts at the same position), `rp_chapter_count`, `rp_chapter_get`, `rp_media_json` (container, duration,
  title, tags, chapters and tracks with their languages and names).
- **Pictures**: `rp_snapshot` copies the picture on screen to the caller's buffer (BGRA, 8 bits a channel).
- **Frames for the host** (`RP_HOST_FRAMES`, no window): `rp_frame_take`, `rp_frames_size`, `rp_frames_event`,
  `rp_frames_counts`; `rp_pause_at` (any video session).
- **Files without a session**: `rp_probe_json` (a file's facts) and `rp_strip` (a timeline's pictures);
  `rp_warm` makes the graphics device ahead of the first session.
- **FFmpeg**: `rp_set_ffmpeg` (its path, for what reelport can't play itself) and `rp_ffmpeg`.
- **The visualizer** (sound files): `rp_visual_attach`, `rp_visual_style`, `rp_visual_colours`,
  `rp_visual_size`, `rp_visual_stats`, `rp_visual_snapshot`, `rp_visual_log`.
- **Events**: state changes, ticks (4 a second while playing), the end, errors, track, device, handover and input
  events, either from a queue (`rp_next_event`, waiting up to a time given) or through a callback on the
  session's own event thread (`rp_set_callback`). The callback is never called while reelport holds a lock and
  may call anything, `rp_close` of its own session included.
- **The window**: `rp_window` (the HWND), `rp_set_rect` (a child window's place in its parent),
  `rp_set_fullscreen` (windows of their own; Esc leaves), `rp_set_overlay` (an owned, borderless window kept over
  a region of the video, for a host's controls), `rp_is_open`, `rp_wait`. With the flag `RP_HOST_INPUT` the
  window's keys, double-clicks, mouse moves, wheel, context menu and dropped files come to the host as INPUT events
  (the window still pauses on Space by itself, and Esc only leaves full screen). The window takes the program's icon,
  its title bar follows Windows' dark or light app theme, a sound file's window is that theme's grey (never black),
  and in full screen the pointer hides after 3 s without moving.
- **Web files** (interface version 9): `rp_set_user_agent`; `rp_last_code` (the code of this thread's last
  failure, beside `rp_last_error`'s reason). See [Web files](streams.md#web-files).
- **Discs** (interface version 12): `rp_disc_open` (an image, a disc folder, a drive or volume),
  `rp_disc_open_source` (a host's `rp_block_source`), `rp_disc_json`, `rp_disc_read`, `rp_disc_sectors`,
  `rp_disc_close`; Python `reelport.Disc`. See [Discs](discs.md).
- **DVD titles** (interface version 13): title paths (`disc|title=N`) wherever a path is taken; `rp_chapter`,
  `rp_chapter_next`, `rp_chapter_prev`, `rp_title`, `rp_titles_json`, `rp_disc_titles_json`; `RP_E_PROTECTED`
  (-16). Python `title_path`, `Player.chapter`, `chapter_next`, `chapter_prev`, `title`, `titles`, `Disc.titles`,
  `Code.PROTECTED`. See [DVD titles](discs.md#dvd-titles).
- **DVD menus** (interface version 14): the disc's own path plays it whole; `rp_dvd_key` (`RP_DVD_UP` to
  `RP_DVD_RESUME`), `rp_dvd_point`, `rp_dvd_menu`; `rp_stats`' `"disc"` has `"nav"`. Python `DvdKey`,
  `Player.dvd_key`, `dvd_point`, `dvd_menu`, `dvd_state`. See [DVD menus](discs.md#dvd-menus).
- **Blu-ray** (interface version 15): playlist paths (`disc|playlist=N`) wherever a path is taken; `rp_playlist`;
  `rp_title`, `rp_titles_json` and `rp_disc_titles_json` for Blu-ray discs. Python `playlist_path`,
  `Player.playlist`. See [Blu-ray](discs.md#blu-ray).
- **Cameras and microphones** (interface version 16): `rp_cameras_json`, `rp_camera_formats_json`,
  `rp_camera_open` (`rp_camera_options`), `rp_camera_state`, `rp_camera_stats`, `rp_camera_log`,
  `rp_camera_snapshot`, `rp_camera_close`; `rp_mics_json`, `rp_mic_open` (`RP_MIC_LOOPBACK`), `rp_mic_level`,
  `rp_mic_read`, `rp_mic_stats`, `rp_mic_close`; `rp_clock`, `rp_debug_capture`; `RP_E_BUSY` (-17), `RP_E_DENIED`
  (-18), `RP_E_GONE` (-19). Python `cameras`, `camera_formats`, `Camera`, `mics`, `Mic`, `clock`. See
  [Cameras and microphones](capture-and-editing.md#cameras-and-microphones).
- **Recording** (interface version 17): `rp_record_start` (`rp_record_options`, `RP_RECORD_SOFTWARE`), `rp_record_stats`,
  `rp_record_stop`, `rp_camera_snapshot_png`, `rp_pattern_frame`, `rp_debug_recordings`; the test camera `reelport:pattern` and
  the test microphone `reelport:tone`. Python `Recording`, `Camera.snapshot_png`, `PATTERN`, `TONE`. See
  [Recording](capture-and-editing.md#recording).
- **Whole-file sound** (interface version 18): `rp_sound_open`, `rp_sound_info`, `rp_sound_read`, `rp_sound_seek`,
  `rp_sound_close`: a file's sound read from start to end (or from any frame) as 32-bit floats, for an editor.
  Python `SoundReader`. And sound pushed as it goes, for an editor's playback: `rp_feed_open`, `rp_feed_push`,
  `rp_feed_play`, `rp_feed_stop`, `rp_feed_pause`, `rp_feed_now`, `rp_feed_queued`, `rp_feed_info`,
  `rp_feed_close` (Python `SoundFeed`) play floats at any rate and channel count on the default output, resampled
  and mixed to the device's format, with the time from the device's clock.
  An editor's effects: `rp_rack_biquads`, `rp_rack_compress`, `rp_rack_limit`, `rp_rack_gate` (Python `rack_biquads`,
  `rack_compress`, `rack_limit`) run equaliser filters, a compressor and a look-ahead limiter in place over
  doubles; the caller keeps their memory between calls.
- **A better time stretch for editors** (interface version 19): `rp_stretch_new_fine`, in Python `Stretcher(rate, channels, speed, "music")` or
  `"voice"`. The same calls as `rp_stretch_new`, slower and with a longer look ahead; "live" stays the player's stretcher.
- **Errors**: functions return `RP_OK` (0) or a negative `RP_E_` code, and `rp_last_error` gives the reason as
  text for the calling thread. A handle is a number from a registry, not a pointer: after `rp_close`, or for a
  value that was never a handle, every call returns `RP_E_HANDLE` and does nothing.

Every function may be called from any thread at any time. Calls that change playback queue the change and return
at once; the header lists the few calls that wait and for how long at most. The window has its own thread and
answers moves, resizes, Space (pause) and Esc (leave full screen; close, without `RP_HOST_INPUT`) whatever the
calling thread is doing. With
`REELPORT_TRACE` set to a file path, the start-up trace is also written there.

`rp_quickstart` takes `flags`: 0 for normal playback (the graphics card decodes; the software
decoder takes over by itself when it cannot); 2048 decodes with the software decoder, 1024 decodes and draws on
the Intel graphics adapter, 1 presents black frames (a control for measuring). `rp_open` and `rp_load` add
4096 (a hidden window), 8192 (start paused), 16384 (start muted), 32768 (accept handovers), 65536 (the host takes
the window's input) and 131072 (no window: frames for the host).
`rp_decode_frames` (a test aid) gives decoded frames as NV12, or P010 for 10-bit video (two little-endian bytes a
sample, the value in the top 10 bits).

## Times

Every time reelport gives or takes (the position, the length, seeks, `start`, `rp_pause_at`, the frames handed to a
host, snapshots, timeline pictures, chapters and the JSON) is in seconds from the file's start, as ffprobe's start
time gives it: the earliest sound or picture, whatever clock the file keeps. A file whose time stamps begin at 100 s
(FFmpeg's `-output_ts_offset`, a part cut out with `-copyts`, a recording that started late) plays from 0, as in
FFmpeg and VLC, and a picture that comes after the sound shows that much after 0.

Each reader takes the start off where it builds its times, so the video, the sound, the probe and the timeline
pictures share it:

- **MP4 and MOV**: each sound and video track starts at its first picture or sound shown, or where its edit list
  puts it if that is later; the earliest of them is the start, taken off every track in its own time scale.
- **Matroska and WebM**: the earliest block time among the first 16 frames of each video and sound track (read
  up to 8 MB in), taken off every block and every Cue. The length is the Duration element less the start.
- **MPEG-TS and program streams**: the smallest first PTS of the program's tracks, across the 33-bit wrap .
- **FLV**: the earliest of the first sound and picture shown (a picture's decoding time plus its composition time
  offset).
- **AVI**: the streams' `dwStart` places them, the sound's as the video's, and H.264 pictures with B-frames show as
  late as the stream reorders (2 pictures for x264), where FFmpeg places them.

Chapters are counted from the start too: one that begins before it begins at 0, and one that ends by then is left
out. When that would leave none (FFmpeg keeps chapters on the content's clock when it shifts the times), they are
given as the file has them.

## Linux

`libreelport.so` is built from the same source with the same interface. What differs:

- **No window.** Every session is one with `RP_HOST_FRAMES`: the host takes the pictures (`rp_frame_take`) and draws them.
  `rp_frames_event` gives a file descriptor that can be read from while a picture waits.
- **Everything is decoded and drawn on the processor**: H.264, HEVC, AV1, VP9, VP8, MPEG-2, Motion JPEG and ProRes by reelport's own decoders, then
  scaled, turned and coloured, subtitles and the editor's stage by `src/cpu3d`, which does what the shaders do.
  Windows does the same with flag 128
  (`ON_PROCESSOR`), for tests.
- **Sound** goes to PulseAudio or PipeWire over their socket, with nothing to install; `PULSE_SERVER` is followed. With no server the clock is the computer's, and there is no sound.
- **The web** is read through the system's libcurl (`libcurl.so.4`).
- **Cameras and microphones** are read through Video4Linux and the sound server
  ([Cameras and microphones](capture-and-editing.md#cameras-and-microphones)).
- **Recording** goes through FFmpeg ([Recording](capture-and-editing.md#recording)); **cameras and the visualizer** are shown by the host, which
  takes their frames (`rp_camera_frame`, `rp_visual_snapshot`).
- Not there: dropping files on a window.

There is no Mac version yet: the code compiles for systems like Unix, but nothing has been built or run on a Mac, and it
would have no sound.
