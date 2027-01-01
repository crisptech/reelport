# Cameras, recording, the editor's stage and frames for the host

For programs that draw pictures themselves or capture them. The functions are declared in [reelport.h](../reelport/reelport.h).

## Frames for the host, the probe and timeline pictures

On Mac and Linux every session is one of these. For a host that draws the picture itself (an editor's preview, say), a
session opened with `RP_HOST_FRAMES` makes no window. It decodes and keeps its sound clock as a window's session does,
and each picture it would show is scaled on the graphics card to fit a box the host sets (`rp_frames_size`: aspect
kept, never above the video's own size, turned as the file says) and handed over as BGRA with its time and a sequence
number.

Only the newest frame is kept: a host slower than the video skips frames instead of falling behind (`rp_frames_counts`
says how many were replaced). The frame waits in graphics memory the processor can read (a ring of three) until the
host takes it with `rp_frame_take`, which copies it straight into the host's buffer: that copy is the only one on the
processor. `rp_frames_event` is an event set when a new frame waits, for a host's event loop (Qt's
`QWinEventNotifier`, say); on Linux it is a file descriptor readable while one waits (`QSocketNotifier`).

Play, pause, the exact seek, steps both ways and the speed work as with a window, and `rp_pause_at(h, t)` pauses on
the first frame at or after `t` (a seek, a step, a stop or a pause clears it).

An exact seek shows the keyframe before its time at once and then decodes on to the frame itself. That keyframe comes
to the host marked `RP_FRAME_PREVIEW` in `rp_frame.flags` (Python: `FrameInfo.preview`): an editor can show the
picture without moving its playhead to the keyframe's time.

A newer seek, fast seek or stop replaces one still on its way: one queued behind it with only pauses between is left
out, and one decoding on gives up (the keyframe it showed stays up), so a slider dragged across a long run of frames
between keyframes ends on the last place it was let go without decoding every place on the way. Once `rp_seek` (or
`rp_seek_fast`, `rp_stop`) returns, no frame drawn for an earlier position is handed over: the one waiting is
withdrawn (counted as replaced).

A seek followed by a snapshot, a step or a play is not replaced: those need its frame.

`rp_probe_json(path)` reads a file's facts (container, duration, tracks with their size, frame rate, rotation, sound
rate and channels, and for video `pix_fmt` and `color_space`) with no session and no graphics device. `pix_fmt` and
`color_space` name how the pictures are stored the way FFmpeg's ffprobe names them (`yuv420p`, `yuvj420p`,
`yuv422p10le`, `yuv444p`, `gray`, `gbrp`, `rgb24`, `argb`, `bgr24`, ...; `bt709`, `smpte170m`, `bt470bg`, ..., or
`unknown` when the file names no matrix), so a host can take reelport's word for them.

They come from the codec's own headers (the H.264 and HEVC parameter sets, the AV1 sequence header, the VP9 key frame
header, ProRes's frame header, Theora's identification header, MPEG-4 Part 2's visual object header, a PNG picture's
header, the depth of a QuickTime RLE or uncompressed AVI picture) and the container's colour (MP4 `colr` and `vpcC`,
Matroska `Colour`), which wins when it names a matrix, as in ffprobe. For a codec whose headers reelport doesn't read
(DNxHR, FFV1, HuffYUV, Ut Video) both are empty: ask another tool.

Codecs reelport doesn't decode still show their stored size, Theora in Ogg shows its video track, and AAC shows its
true rate. `rp_strip(path, count, height)` makes a timeline's pictures with no window: picture i is the frame nearest
the middle of the i-th share of the length (a video over 60 s: the keyframe nearest it), decoded and scaled on the
graphics card, drawn up to 4 times as big each way and averaged down so small pictures do not alias.

Both fail with `RP_E_IO` and a reason ("reelport can't read this file: ...") for what reelport can't read, so a host
can fall back to another tool.

The first session of a process makes its graphics device, which takes about 200 ms here (most of it the driver's
first load); later sessions reuse it. `rp_warm(flags)` makes that device ahead of time, from a thread of the
host's own, and keeps it for the next session opened with those flags: a host that warms it as its window opens
has its first video's first frame in about 31 ms instead of 246 ms. A session opened while the warm-up runs waits
for it and takes its device, so it is never slower than without.

The rotation in a file is read: the MP4 track header's matrix and Matroska's `ProjectionPoseRoll`, given as
FFmpeg reports it (counter-clockwise degrees: 0, 90, 180 or -90) in `rp_media_json`, `rp_tracks_json` and the probe.
Frames for the host and timeline pictures come turned; a window's picture is not turned yet.

## Speed and equalizer

- **Speed** from 0.25x to 4x in steps of 0.05 with the pitch kept, by reelport's own time stretch. Frames of two 21.3
  ms hops are overlapped and added under Hann windows. Most frames come from a phase vocoder: a spectrum over a 170 ms
  window (shorter, down to the frame, when an onset is near), each peak's frequency from how far its phase moved since
  the last frame, and the bins around a peak turned with it (identity phase locking, Laroche and Dolson 1999), one
  turn per peak for all channels so the stereo image holds.

  Unlike splicing (WSOLA, which VLC uses), this keeps every tone of a mix in pitch, not only the loudest. A frame that
  would cut through an onset is copied whole from the input instead (WSOLA's search for the best join, 10 ms on a 4:1
  decimated copy refined at full rate), placed so the onset is heard at its time, so each onset is laid down once at
  full strength instead of doubled or smeared. The output ends where the input does: its length is the input's over
  the speed, to within a frame.

  The speed can be changed while playing without a gap or a click; at exactly 1x the sound is passed through
  untouched.
- **Equalizer**: 10 bands at VLC's centres (60, 170, 310, 600 Hz, 1, 3, 6, 12, 14, 16 kHz), a preamp and 14
  named presets, from peaking filters after the RBJ Audio EQ Cookbook's equations, in 64-bit floats. The filter
  gains are solved so that the whole cascade is on target at every band centre (the bands' overlap is taken
  into account), between the centres it ripples (all bands +6 dB: 4.5 to 6.1 dB). Changes glide over 30 ms.
  A limiter at -0.01 dBFS (instant attack, smooth release) keeps boosts and volumes above 1 from clipping.

## The visualizer

A sound file can be shown as it plays: `rp_visual_attach(h, hwnd, flags)` makes a swap chain on a window of the
host's (a child window, say, where a song's cover would be) and draws there on the graphics card from a thread of
its own, with its own graphics device (no video decoding). Two styles, set with `rp_visual_style`:

- **Bars**: a spectrum in bands a sixth of an octave wide, centred on 1 kHz, from 56 Hz to 16 kHz (50 bands; 25
  bands a third of an octave wide in narrow windows), from a 4096-point FFT under a Hann window. Bands narrower
  than two FFT bins are measured at their centre (Goertzel). Bars rise at once and fall at 96 dB a second, and a cap
  holds each peak for half a second.
- **Levels**: a meter a channel, from -60 to 0 dBFS in 3 dB steps, its top 6 dB in the hot colour, with a peak mark held for 1.5 s.

The sound shown is the sound sent to the device (after the speed and the equalizer, before the volume, so a muted
player still shows it), and each frame shows the sound the device plays at the moment the frame reaches the screen:
the device's clock (`IAudioClock`) gives the position, and how long a frame takes from drawing to the screen is
learned from DXGI's frame statistics. It draws at most about 60 frames a second, on the screen's vertical blank, and
only while the file plays and the window is visible: paused, stopped or minimized, it waits without drawing.

The colours come from the host (`rp_visual_colours`: a light and a dark set, and whether to follow Windows' app theme
or use one). `rp_visual_stats` gives the band and channel levels as numbers, and `rp_visual_snapshot` the last frame
drawn.

**Without a window** (`RP_VISUAL_HOST` with `hwnd` 0; the only way on Linux) the host gives the size (`rp_visual_size`),
asks for one frame after another with `rp_visual_snapshot` (at most 60 a second) and shows them itself. They are drawn on
the processor: They differ from the graphics card's by at most 1 of 255 levels. How long the host takes to
show a frame is not known, so 1/60 s is assumed.

## Cameras and microphones

(Interface version 16.) Webcams and capture cards come through Windows Media Foundation, microphones through WASAPI
capture, both called by hand like the rest of reelport (no new crates, no FFmpeg).

- **Cameras:** `rp_cameras_json` lists them (`id`, the device's symbolic link, and `name`); `rp_camera_formats_json`
  lists a camera's formats (size, frame rate, subtype such as NV12, YUY2 or MJPG). `rp_camera_open` picks a format
  (`rp_camera_options`: width, height, frame rate and subtype, 0 or empty for any; by default the largest up to
  1920x1080, then the fastest, then NV12, YUY2, MJPEG) and shows the camera through the same Direct3D 11 renderer as
  playback, each frame the moment it comes, in the host's window or a window of its own.

  NV12 goes to the screen as it is, YUY2 is repacked to NV12 on the way, MJPEG and other formats are decoded by
  Windows' own decoder. A format the camera doesn't offer is refused in words ("The camera doesn't offer 800x600 at 60
  fps"), never swapped for a near one.

  `rp_camera_stats` gives the format, frames received and shown, gaps (frames whose time is more than 1.5 periods
  after the last), the first frame's and first present's time from the open, and an error once the camera fails;
  `rp_camera_log` gives each frame's own time, its arrival and its present; `rp_camera_snapshot` the next frame as
  BGRA.
- **Microphones:** `rp_mics_json` lists them, `rp_mic_open` captures one (or the default) in its own format, never
  changed; `rp_mic_level` gives the peak and RMS of the last 50 ms; `rp_mic_read` hands over the sound captured
  (32-bit floats, interleaved) with the time of its first frame; `rp_mic_stats` the format, frames, glitches and how
  far behind the sound arrives. `RP_MIC_LOOPBACK` captures what the default output plays instead (for tests).
- **One clock:** camera frame times and microphone times are performance-counter seconds (`rp_clock`, the clock
  Python's `time.perf_counter` reads), so a host puts picture and sound side by side by their times.
- **Errors in plain words:** `RP_E_NOT_FOUND` (no such camera or microphone), `RP_E_BUSY` (another app holds it),
  `RP_E_DENIED` (access refused; when Windows' privacy settings keep desktop apps from the camera or microphone, the
  sentence names the switch to turn on, which reelport only reads and never changes), `RP_E_UNSUPPORTED` (the format),
  `RP_E_GONE` (unplugged while open: the camera goes to `RP_STATE_ERROR`, the microphone's calls return the code).
  A camera another app is using may open and then fail at its first frame: it goes to `RP_STATE_ERROR` with
  `RP_E_BUSY` and the sentence in `rp_camera_stats` (`"code"`, `"error"`).
- **On Linux** cameras come through Video4Linux (`/dev/video*`) in NV12, YUY2 and MJPEG, microphones through PulseAudio or
  PipeWire. There is no window for a camera: open it without one and take its frames with `rp_camera_frame`
  (made smaller to fit the size given, every frame if the calls keep up; it is `RP_STATE_PLAYING` once frames come).
  MJPEG frames are decoded only when a picture is asked for or the camera is recorded. Cameras are tested against a stand-in
  for the kernel's driver, not yet with a real camera.
- Python: `reelport.cameras()`, `camera_formats(id)`, `Camera(id, hwnd=..., width=..., height=..., fps=...,
  subtype=...)` with `state()`, `stats()`, `log()`, `frame(max_width, max_height)`, `snapshot()`, `close()`; `mics()`, `Mic(id, loopback=...)` with
  `level()`, `read()`, `stats()`; `clock()`; `debug_capture()` (cameras and microphones open, and their threads).

## Recording

(Interface version 17.) An open camera, with a microphone or without, recorded into an `.mp4` through Windows'
Media Foundation sink writer, called by hand like the rest of reelport (no new crates, no FFmpeg).

- **Encoders:** H.264 High on the graphics card's encoder when it has one (here "NVIDIA H.264 Encoder MFT"),
  Windows' software H.264 encoder otherwise or with `RP_RECORD_SOFTWARE`; `rp_record_stats` names the one used
  (`"encoder"`, `"hardware"`). 0.12 bits a pixel unless `rp_record_options.video_bitrate` sets it (1280x720 30 fps
  3.3 Mb/s, 1920x1080 60 fps 14.9 Mb/s), a keyframe every second. Sound is AAC at 192 kb/s from the microphone's own
  rate when it is 44.1 or 48 kHz (else 48 kHz), one or two channels.
- **Picture and sound in step:** frames and sound are placed on one time line by their `rp_clock` times, both counted
  from the moment recording starts. Sound is timed by its sample count; if it drifts more than 20 ms from its own
  clock it is put back in step (silence in, or samples out, both counted in `"silence_added"` and
  `"audio_trimmed"`). A frame the encoder can't take in time is dropped and counted (`"dropped"`), never waited for,
  so the camera's picture never stalls.
- **Safe if killed:** the file is a fragmented MP4 (a header, then a movie fragment about every 0.3 s), so a recording
  cut off by a crash, a killed process or a power cut plays up to its last whole fragment with no recovery step.
  reelport's own MP4 reader leaves out a fragment the file's end cuts off (and the header's length then), so
  `rp_probe_json` and the players open such a file. `rp_record_stop` finishes the file (an index at the end, for
  quick seeking) and returns once it is written.
- **Never over a file:** a path that is already there is refused (`RP_E_UNSUPPORTED`); a recording that got no frame
  is removed and says so.
- **Snapshots:** `rp_camera_snapshot_png(camera, path)` saves the camera's next frame as a PNG at its own size
  (Windows' WIC encoder); an existing file is refused.
- **On Linux** (and with `REELPORT_TEST_RECORD=ffmpeg`, for tests, on Windows) FFmpeg writes the file: the one
  `rp_set_ffmpeg` names, with libx264, VideoToolbox or OpenH264, whichever it has first. It is sent the frames and the
  sound as they are, in one Matroska stream, each at its exact time (100 ns), and makes the same kind of file: H.264 and
  AAC, a keyframe a second, a fragment about every 0.3 s. `"encoder"` names it (`"libx264 (FFmpeg)"`). Without FFmpeg
  recording is refused with a sentence that says so. When the app is killed FFmpeg still finishes the file; when FFmpeg
  itself is ended, what it wrote plays and `"error"` says what happened.
- **Test sources:** the camera id `"reelport:pattern"` is a camera inside reelport (numbered frames that
  `rp_pattern_frame` draws, 1280x720 30 fps and 1920x1080 30 and 60 fps in NV12 and YUY2, frame n at n / fps seconds
  of `rp_clock`) and the microphone id `"reelport:tone"` a microphone inside reelport (48 kHz stereo, 440 Hz at
  -20 dBFS, a 5 ms click at every whole second of `rp_clock`). They open as a camera and a microphone do and go
  through the same path, so a recording can be checked exactly: every frame there, none twice, and the click against
  the frame of the same second.
- Python: `reelport.Recording(camera, path, mic=None, bitrate=0, software=False)` with `stats()` and `stop()` (the
  numbers at the end); `Camera.snapshot_png(path)`; `reelport.PATTERN`, `reelport.TONE`, `pattern_frame(w, h, n,
  us)`, `debug_recordings()`.

## A stage for editors

`rp_stage_*` (Python: `reelport.stage`) draws one picture out of many on the graphics card (Direct3D 11): the layers
of a video editor, at any time asked for. A layer is a video, a still, a plain colour, a canvas drawn into before, or
the stage's own picture.

Each has a place (a 3 x 3 matrix, so it can be turned and seen at an angle), a crop, an opacity, one of 27 blend
modes, and, where wanted, a mask, a colour taken out (a green screen), a colour table of up to 65 steps a side, soft
edges, a change into a second picture (dissolve, wipe, push, slide, through black or white, circle, clock, doors) and
noise taken out.

- **The picture of a time** is the last one that begins at or before it, whichever way it is reached: forward, backward or by
  a jump. Frames nobody asked for are left out of the decoding where the file allows it, and `rp_stage_cue` gets a video ready
  before it is needed.
- **HDR** (PQ and HLG, said by the stream or else by the container) is shown in an ordinary screen's colours, here and in
  playback and snapshots: light is bent from 1000 to 203 cd/m2 as ITU-R BT.2390 (5.4.1) says, by the largest of red, green
  and blue, and BT.2020's colours become BT.709's (BT.2087), drawn towards grey where they don't fit. A film's own peak isn't
  read, and playback has no HDR output yet. A stage opened with `RP_STAGE_HDR` holds an HDR picture instead (HLG's numbers,
  ordinary pictures at 203 cd/m2), for writing HDR files.
- **A key** (a green screen) makes clear what is near its colour. Given the colour's brightness too (`key_light`), what is half
  clear, an edge or hair, loses the screen's share of its light: the front's own colour is worked out from the mix.
- **Noise** goes by non-local means (Buades et al. 2005) on the decoder's own pixels: 3 x 3 patches in 7 x 7 places, the
  brightness first, then the colours. `clean` is the noise's standard deviation (0 to 1).

- **For an encoder** `rp_stage_read` gives NV12 or P010 (Python `Stage.planes`), made on the graphics card: 4K in ten bits is 25
  MB a picture instead of 66, with nothing left to convert.
- **Where the colours lie**: they are read in line with the left one of their two pixels, or where the stream says
  (H.264's and HEVC's `chroma_sample_loc_type`, AV1's `chroma_sample_position`), and between the two for MPEG-1, JPEG and
  Theora. Playback and snapshots do the same.
