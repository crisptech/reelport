# Python

The `reelport` package (Python 3.10 and newer) is a thin, typed `ctypes` wrapper over the [C interface](session-interface.md). `Player` wraps a session. Events are read by a Python thread of the player's own that waits in `rp_next_event` with the GIL let go, so reelport never calls into Python and closing a player cannot deadlock on the GIL. `Player.on_event(fn)` runs `fn` on that thread. Players still open when the interpreter exits are closed.

## Playing and frames for your own window

```python
import reelport

with reelport.Player("film.mkv") as p:
    p.speed = 1.5
    p.eq_preset("rock")
    p.wait_state(reelport.State.ENDED, timeout=600)
```

Frames for the host, the probe and timeline pictures:

```python
import threading
import time
import reelport

with reelport.Player("clip.mp4", host_frames=True, paused=True, frames_box=(960, 540)) as p:
    p.seek(12.5)
    p.pause_at(20.0)
    p.play()
    while (frame := p.take_frame()) is None:
        time.sleep(0.01)                 # no frame has come yet
    info, pixels = frame                 # the newest one; FrameInfo: width, height, pts, seq, preview
    buf = bytearray(info.width * info.height * 4)
    p.take_frame_into(buf)               # or straight into the host's own buffer (a QImage's bits, say)

facts = reelport.probe("clip.mp4")      # dict: container, duration, tracks (with "rotation", "pix_fmt", "color_space",
                                        # "display_width", "display_height", "sar")
pictures = reelport.strip("clip.mp4", count=24, height=48)  # [Picture: width, height, pts, bgra]
threading.Thread(target=reelport.warm).start()  # the graphics device made ahead of the first player
```

## Subtitles

Subtitle files: `reelport.read_subtitles("film.srt")` gives a `Subtitles` with its format, code page and
`Cue`s (`start_ms`, `end_ms`, `text`, `raw`, `settings`); for ASS and SSA also the script's styles and events. `reelport.read_subtitle_track(path, id)` reads a text
subtitle track inside a Matroska, WebM, MP4 or QuickTime file, by its id in `probe(path)["tracks"]`.
While a video plays, `p.load_subtitles("film.srt")` shows a subtitle file over it (`None` turns it off; a
Blu-ray `.sup` or a VobSub `.idx` works too), and `p.select_track(reelport.TrackKind.SUBTITLE, id)` one of the
file's own tracks, text or pictures (0: none). `p.set_subtitle_delay(250)` shows them 250 ms later (negative: sooner), and `p.set_subtitle_lift(80)` keeps them above the bottom 80 pixels while your controls cover them.

## FFmpeg

FFmpeg for what reelport can't play itself (WMV, DV, Xvid, DNxHR and the like):
`reelport.set_ffmpeg(r"C:\path\to\ffmpeg.exe")` before opening such a file (`None` turns it off). Without it
the file stops with `Code.NEEDS_FFMPEG`; tracks FFmpeg decodes say `Track.ffmpeg`. VP9, AV1 and HEVC that the
graphics card can't decode go to FFmpeg when it is set, and otherwise play on reelport's own VP9, AV1 and HEVC
decoders.

## Display shape

Video whose pixels aren't square (DVDs, HDV, VCDs) shows at its display shape. `Track.display_width` and
`Track.display_height` (and `"display_width"`, `"display_height"` in `probe(path)["tracks"]` and `p.stats()`) are the
size it shows at, `Track.sar` the shape of one stored pixel (`"64:45"` for a PAL DVD); `width` and `height` stay the
stored size, and `p.snapshot()` gives the stored pixels.

## Web files

Web files: give an `http://` or `https://` address wherever a path goes (`Player`, `probe`, `strip`,
`read_subtitle_track`...). It is read through Windows' own HTTP client with the system's proxy, ahead of playback
into a bounded cache, with ranges for seeks. A certificate Windows doesn't trust is refused
(`Code.CERTIFICATE`), a 404 is `Code.NOT_FOUND` and other failures `Code.NETWORK` (`probe` raises them; a
`Player` gets an ERROR event). `reelport.set_user_agent("MyApp/1.0")` names your program in the requests (`None`:
`reelport/<version>`). `p.stats()` says `"network": True` with `"bytes_read"`, `"requests"`, `"reconnects"`,
`"seekable"` and `"length"`.

## HLS

HLS: a `.m3u8` address, or an HLS playlist file on disk, plays as one video (`Player`, `probe`). `probe` lists the
variants as video tracks (1 on), the sound renditions from 101 and the WebVTT subtitles from 201;
`Player(url, video_track=2)` keeps to the second variant, otherwise the variant follows the measured bandwidth.
AES-128 segments are decrypted by Windows (BCrypt); SAMPLE-AES and DRM key formats are refused with their name.
`p.stats()["hls"]` gives the variant, its label, the bandwidth estimate, segments, switches, stalls and, live, the
window and `"live_latency"`.

## DASH

DASH: a `.mpd` address, or a DASH manifest file on disk, plays the same way (`Player`, `probe`): the video
AdaptationSet's representations are video tracks 1 on, sound AdaptationSets sound tracks from 101 (AAC and Opus),
text ones (WebVTT, TTML) subtitles from 201, and a manifest of several Periods plays as one video. A live manifest
plays on the server's clock (its `UTCTiming`, else its `Date` header). ContentProtection (any DRM) and XLink are
refused with their names. `p.stats()["dash"]` has the fields of `"hls"` and `"clock"`, where a live stream's time
came from.

## Radio

Radio (interface version 10): a station's address plays as live sound (`Player`, `probe`): MP3, AAC (ADTS), Ogg
Vorbis, Opus and FLAC, chained Ogg included, and sound-only HLS. ICY titles are asked for and taken out of the sound;
each new title comes as a `EventKind.METADATA` event (`text` the title, `code` how many so far) when playback reaches
it. A station has no length and no seeking (`p.seek` is not taken); a dropped connection is asked for again from
"now".

`p.stats()` and `probe` give `"live": True` and `"radio"`: the station's name, genre, bit rate, `"metaint"`,
`"title"`, `"titles_seen"`, `"history"`, `"reconnects"` and `"gap_last_ms"`; `p.stats()` also gives `"underruns"`,
`"starved_seconds"` and `"first_sound_ms"`. `reelport.read_list(path_or_url)` reads the lists stations hand out (PLS,
ASX, XSPF, M3U; files or addresses, whatever their content type) to `{"kind", "title", "entries": [{"url", "title",
"creator", "length"}], "skipped"}`, lists inside lists in their place (8 deep at most); XML with a `DOCTYPE` is
refused. Opened as a stream, a list address raises `Code.PLAYLIST`.

## IPTV lists

IPTV lists (interface version 10): `read_list` reads extended M3U channel lists too; each entry then has `"tvg_id"`,
`"tvg_name"`, `"logo"` (an address kept as text, never fetched), `"chno"` and `"group"` when the list gives them, and
the list has `"attributes"` (its `#EXTM3U` line's), `"options_ignored"` (`#EXTVLCOPT` and the like) and
`"local_left_out"` (a list from the web keeps its network entries only) when there are any; 100,000 entries at most.

A live MPEG-TS channel plays in `Player` and `probe` over http(s) and over UDP unicast (`"udp://@127.0.0.1:PORT"`:
that local address is listened on); `p.stats()["hls"]` names its protocol `"MPEG-TS"` and gives `"ts_skipped"`,
`"ts_resyncs"`, `"ts_runs"` and `"ts_bytes"`. A multicast group, `udp://@:PORT` and a stream with no packet sync are
refused by name.

## RTSP cameras

RTSP cameras (interface version 11): an `rtsp://` address plays live in `Player` and `probe` (H.264 or HEVC pictures;
AAC, Opus or G.711 sound; either alone too), RTP over the RTSP connection first and UDP only when the camera refuses
that. A password: `Player(url, credentials=("user", "password"))`, or `p.set_credentials(user, password,
allow_basic=False)` before `p.load(url)`, or `rtsp://user:password@host/...` in the address. Digest is used whenever
the camera offers it; Basic (the password readable on the network) only with `allow_basic=True` (the user agreed). A
camera that asks for one, or refuses the one given, fails with `Code.AUTH` and a sentence that says which (never the
password).

`rtsps://` and multicast are refused by name (`Code.UNSUPPORTED`). A camera that stops sending is reconnected (6 tries
over about 15 s). `p.stats()["hls"]` names the protocol `"RTSP"` and its `"rtsp"` part gives `"transport"`, `"state"`,
`"video"`, `"sound"`, `"auth"`, `"lip_sync"`, `"reconnects"`, `"packets"`, `"lost"`, `"late"`, `"keepalives"` and
`"last_error"`.

## Discs

Discs (interface version 12): `reelport.Disc(path)` opens a DVD or Blu-ray disc as a tree of files: an image file, a
folder laid out as a disc's files (`VIDEO_TS` or `BDMV`), or a drive or volume read as raw sectors (a device path with
no trailing backslash). UDF (1.02 to 2.60) or ISO 9660 with Joliet names is read, UDF first (`Disc.ISO9660` for the
other side). `d.info()` gives the file system, label, layout (`"dvd"`, `"bluray"`, `"other"`), notes and `"files"`
(`path`, `size`, `sector`); `d.read(path, offset=0, size=-1)` and `d.read_into(path, offset, buffer)` read a file;
`d.sectors(sector, count)` reads sectors.

`Disc.from_source(read, sectors, close=None)` reads a disc whose sectors you supply: `read(sector, count)` returns
`count * reelport.SECTOR` bytes (fewer, or an exception, is a read error). Close a disc with `close()` or `with`.

## DVD titles

DVD titles (interface version 13): a title is named by the disc's path, `"|title="` and its number
(`reelport.title_path(disc, n)`), and plays wherever a path is taken (`Player`, `probe`, `strip`); the disc's path
alone plays the title the disc starts with (its first-play title), else title 1. `Disc(path).titles()` lists the
titles: `"first_play_title"`, `"default_title"`, and per title its `"length"`, `"chapters"` (`start`, `length`),
`"cells"`, `"angles"`, `"video"` (`format`, `aspect`, `letterboxed`, `pan_scan`, `letterbox`), `"audio"` and
`"subpictures"` (language, format, a `name` such as "English (AC-3, 2 channels)").

A player on a title has `p.chapter(n)`, `p.chapter_next()`, `p.chapter_prev()` (within 1 s of a chapter's start, the
chapter before), `p.title(n)` (plays another title of the disc) and `p.titles()` (the list with `"playing"`);
`p.stats()["disc"]` gives the title and chapter playing. A disc whose sectors are marked scrambled raises
`ReelportError` with `Code.PROTECTED` and the message "This disc is copy-protected, and Latheport doesn't play
protected discs."

## DVD menus

DVD menus (interface version 14): a `Player` given the disc's own path (no `"|title="`) plays the disc as a whole: its
first-play commands, then its menus and titles as its commands say, in the same window.

`p.dvd_key(key)` presses a remote's key (`reelport.DvdKey` or its name: `"up"`, `"down"`, `"left"`, `"right"`,
`"activate"`, `"title_menu"`, `"root_menu"`, `"resume"`; `ReelportError` with `Code.NOT_FOUND` when the key has
nothing to act on there), `p.dvd_point(x, y, activate=False)` selects (or activates) the button at a point of the
picture's stored pixels (720 x 480 or 720 x 576) and returns its number (0: none there), `p.dvd_menu(n)` goes to menu
2 (title) to 7 (chapter), and `p.dvd_state()` gives the navigation (`"domain"`, `"title"`, `"chapter"`, `"button"`,
`"buttons"`, `"still"`, `"resume"`, `"stopped"`, `"error"`, the registers `"gprm"` and `"sprm"`). The selected button
is drawn in the disc's highlight colours.

A player on a title path (`"|title=N"`) has no menus: these calls raise `Code.UNSUPPORTED`.

## Blu-ray

Blu-ray (interface version 15): a Blu-ray or AVCHD disc's playlist is named by the disc's path, `"|playlist="` and its
file's number (`reelport.playlist_path(disc, 3)` plays `BDMV/PLAYLIST/00003.mpls`), and plays wherever a path is taken
(`Player`, `probe`, `strip`); the disc's path alone plays the playlist its first-play commands play, else the main
feature. `Disc(path).titles()` lists `"navigation"` (`"hdmv"` or `"bd-j"`), `"first_play"`, `"main"`, `"titles"`
(index.bdmv's titles), `"playlists"` (`"seconds"`, `"chapters"`, `"items"`, `"clips"`, `"audio"` and `"subtitles"`
with a `name` such as "English (AC-3, stereo)", `"folded"`: `"short"` under 20 s, `"same as N"` for a copy) and
`"list"`, the title list: longest first, the main feature first.

A player on a playlist has the chapter calls above, `p.playlist(n)` (another playlist of the disc), `p.title(n)` (the
playlist an HDMV title plays; `Code.UNSUPPORTED` for a BD-J title) and `p.titles()` (the list with `"playing"`). A
disc with an AACS or BDSVM folder raises `ReelportError` with `Code.PROTECTED` and the same sentence.

## Cameras and microphones

Cameras and microphones (interface version 16): `reelport.cameras()` lists `{"id", "name"}`,
`reelport.camera_formats(id)` a camera's formats (`width`, `height`, `fps`, `subtype`, `path`: `"direct"` for NV12,
`"repacked"` for YUY2, `"decoded"` for MJPEG and the rest). `reelport.Camera(id, hwnd=0, width=0, height=0, fps=0,
subtype="")` shows the camera through reelport's renderer, in the window `hwnd` or a window of its own
(`flags=Camera.HIDDEN`: never shown); `0`/`""` mean any, and a format the camera doesn't offer raises
`Code.UNSUPPORTED` rather than taking a near one.

`c.state()`, `c.stats()` (frames, shown, gaps, first frame and first present in ms from the open, the error once it
failed), `c.log()` (each frame's own time, arrival and present), `c.snapshot()` (the next frame, BGRA), `c.close()`.
`reelport.mics()` lists `{"id", "name", "default"}`; `reelport.Mic(id=None, loopback=False)` captures in the device's
own format: `m.level()` (peak, RMS over the last 50 ms), `m.read(frames)` (floats, interleaved, and the time of the
first), `m.stats()`. Frame and sound times are `time.perf_counter()` seconds (`reelport.clock()`). Errors:
`Code.NOT_FOUND`, `Code.BUSY` (another app has it), `Code.DENIED` (Windows' privacy settings, named in the message;
never changed by reelport), `Code.UNSUPPORTED`, `Code.GONE` (unplugged while open).

`reelport.debug_capture()` counts what is open (leak checks).

## Recording

Recording (interface version 17): `reelport.Recording(camera, path, mic=None, bitrate=0, software=False)` records the
camera (and the microphone) into an `.mp4` (H.264 on the graphics card when it can, AAC), fragmented so a file cut off
by a crash still plays; `r.stats()`, `r.stop()` (the numbers at the end: frames, dropped, encoder, finished, error).
A path already there raises `Code.UNSUPPORTED`. `camera.snapshot_png(path)` saves the next frame as a PNG. `reelport.PATTERN` and
`reelport.TONE` open reelport's test camera and test microphone (numbered frames, a click every second); `reelport.pattern_frame(w,
h, n, us)` draws frame n as NV12 for comparing; `reelport.debug_recordings()` counts recordings still writing.

## Finding the library

Where the DLL comes from, first match wins: the `REELPORT_DLL` environment variable, `reelport.dll` next to
this package (a wheel), then the repository's `target/release/reelport.dll` (an editable install). On Linux the file is `libreelport.so`.

Events are read by a Python thread that waits in `rp_next_event` (the GIL is let go while it waits), never by a
callback from reelport's own threads, so closing a player cannot deadlock on the GIL. `Player.on_event(fn)`
calls `fn` on that thread.
