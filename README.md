# reelport

A media library that plays sound and video, for programs that embed a player. It runs on Windows, and on Linux without a window of its own. It reads and decodes the common formats itself, on the graphics card or the processor, and plays the rest through FFmpeg if you give its path. It has a C interface and a Python package, and it is the player under [Latheport](https://github.com/crisptech/Latheport) 2.0.

## Install

On Windows, for 64-bit Python 3.10 or newer:

```
pip install https://github.com/crisptech/reelport/releases/download/v0.1.0/reelport-0.1.0-py3-none-win_amd64.whl
```

For Linux or the C interface, build it. reelport needs [typeport](https://github.com/crisptech/typeport) in the folder beside it:

```
git clone https://github.com/crisptech/typeport
git clone https://github.com/crisptech/reelport
cd reelport
cargo build --release
```

On Linux, then copy `target/release/libreelport.so` into `python/reelport/` and run `pip install ./python`.

## Use

Play a file in a window of its own, to the end:

```python
import reelport

with reelport.Player("film.mkv") as p:
    p.wait_state(reelport.State.ENDED, timeout=600)
```

Read a file's facts without playing it:

```python
import reelport

facts = reelport.probe("film.mkv")   # container, duration and tracks
print(facts["duration"], [t["codec"] for t in facts["tracks"]])
```

More, including frames for your own window: [docs/python.md](docs/python.md).

## What it plays

| area | own readers and decoders |
|---|---|
| Video | H.264, HEVC, AV1, VP9, VP8, MPEG-2, MPEG-1, Motion JPEG, ProRes |
| Video containers | MP4 and QuickTime, Matroska and WebM, AVI, MPEG transport and program streams, FLV |
| Sound | PCM, FLAC, ALAC, Vorbis, Opus, MP3, MP2, MP1, AAC and HE-AAC, AC-3, E-AC-3, the DTS core |
| Sound files | WAV, FLAC, Ogg, MP3, ADTS AAC, AC-3, E-AC-3, DTS, M4A and more |
| Subtitles | SubRip, WebVTT, ASS and SSA, SAMI, TTML, SBV, SubViewer, MicroDVD, MPL2, LRC; picture subtitles from Blu-ray, DVD, DVB and DivX |
| Network | HTTP and HTTPS, HLS, DASH, internet radio, IPTV lists and live MPEG-TS, RTSP cameras |
| Discs | DVD with menus, Blu-ray playlists, from images, folders or drives; unprotected discs only |
| Also | speed 0.25x to 4x with pitch kept, a 10-band equalizer, a visualizer, frames for your own window, a layered stage for video editors, cameras, microphones and recording |

H.264, HEVC, AV1, VP9 and MPEG-2 decode on the graphics card; each, and the others, has a decoder of reelport's own for the processor. Where the card can't decode HEVC, AV1 or VP9, FFmpeg is preferred when its path is set. Details: [formats](docs/formats.md), [video](docs/video.md), [streams](docs/streams.md), [discs](docs/discs.md), [capture and editing](docs/capture-and-editing.md).

## What it does not do

- WMV, DV, Xvid and other MPEG-4 Part 2, DNxHR and Theora need FFmpeg (`reelport.set_ffmpeg`).
- On the processor, interlaced H.264 (field pictures), more than 8-bit H.264, and 4:2:2 or 4:4:4 video go to FFmpeg.
- No HDR output: HDR video is shown in an ordinary screen's colours.
- Protected discs and DRM streams are refused. Blu-ray BD-J menus never run, and HDMV menus are not drawn yet.
- On Linux there is no window of its own: your program takes the pictures and draws them.
- No Mac version: nothing has been built or run on a Mac.

## Results

Windows 11, i5-12600K, RTX 4060, against VLC 3.0.24. Bold is better.

| measure | reelport | VLC |
|---|---|---|
| H.264 1080p30 on the card: first picture | **363 ms** | 625 ms |
| the same: processor use, private memory | **2.0 %, 50 MB** | 5.0 %, 84 MB |
| HEVC 1080p30 on the processor: first picture, memory | **373 ms, 85 MB** | 971 ms, 225 MB |
| the same: processor use, seek | 44.4 %, 530 ms | **20.1 %, 319 ms** |
| AV1 1080p30 on the processor: processor use, seek | 50.6 %, 1,130 ms | **16.5 %, 314 ms** |
| FLAC file: launch to sound | **163 ms** | 377 ms |
| RTSP camera: camera to screen | **577 ms** | 1,270 ms |
| the same: private memory | 79.2 MB | **59.3 MB** |

All figures and how they were taken: [docs/measured.md](docs/measured.md). How correctness is checked: [docs/how-it-is-tested.md](docs/how-it-is-tested.md).

## Documents

- [Session interface](docs/session-interface.md) and the header [reelport/reelport.h](reelport/reelport.h)
- [Python](docs/python.md)
- [Building](docs/building.md)
- [Changes](CHANGELOG.md), [contributing](CONTRIBUTING.md), [security](SECURITY.md)

## Requirements

- Windows 10 or 11 with Direct3D 11. Decoding on the card needs a card that has the codec (NVIDIA and Intel tested).
- Linux: a 64-bit PC, glibc, and `libcurl.so.4` for web addresses. Tested on Ubuntu 26.04. Sound goes to PulseAudio or PipeWire.
- Python 3.10 or newer, 64-bit, with no other packages.
- Optional: FFmpeg (`ffmpeg` with `ffprobe` beside it, tested with 9.0.1) for the formats above, and for recording on Linux.
- Cameras and recording on Windows use Media Foundation; the N editions need the Media Feature Pack. Playing does not.

## License

MIT, see [LICENSE](LICENSE). Notices for code and data it builds on: [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
