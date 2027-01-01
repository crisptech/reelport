# Measured

Windows 11 (i5-12600K, RTX 4060), VLC 3.0.24, FFmpeg 9.0.1, players taking turns on the same files. Figures were taken at different points of development on this one machine. How correctness was checked is in [how-it-is-tested.md](how-it-is-tested.md).

## Video on the graphics card

H.264, VLC's default settings. First frame: median of 9 launches. Seek: median of 8 seeks, to the first picture on screen. CPU: % of one core over 30 s. Memory: private bytes.

| file | player | first frame | seek | CPU | memory | dropped |
|---|---|---|---|---|---|---|
| H.264 1080p30 | VLC 3.0.24 | 625 ms | 91 ms | 5.0 % | 84 MB | 0 of 892 |
| | reelport | **363 ms** | **11 ms** | **2.0 %** | **50 MB** | 0 of 900 |
| H.264 1080p60 | VLC 3.0.24 | 620 ms | 70 ms | 8.0 % | 88 MB | 0 of 1800 |
| | reelport | **360 ms** | **11 ms** | **3.3 %** | **49 MB** | 0 of 1800 |
| H.264 2160p60 | VLC 3.0.24 | 650 ms | 87 ms | 8.3 % | 187 MB | 0 of 1799 |
| | reelport | **366 ms** | **11 ms** | **3.5 %** | **65 MB** | 0 of 1800 |

Seeks into the middle of a keyframe interval, to the exact frame: 41 to 52 ms at 1080p30 (VLC 104 to 193) and 187 to 211 ms at 2160p60 (VLC 234 to 328).

### HEVC in Matroska

First frame: median of 9 launches; seek: median of 8, to the first picture and to the exact frame; CPU and memory over 55 s of playback.

| file | player | first frame | seek: first picture | seek: exact frame | CPU | memory | dropped |
|---|---|---|---|---|---|---|---|
| HEVC 1080p30 | VLC 3.0.24 | 562 ms | 105 ms | 105 ms | 5.9 % | 89 MB | 0 of 1644 |
| | reelport | **332 ms** | **7.5 ms** | **10.6 ms** | **1.8 %** | **37 MB** | 0 of 1650 |
| HEVC 1080p60 | VLC 3.0.24 | 571 ms | 66 ms | 79 ms | 9.3 % | 94 MB | 0 of 3290 |
| | reelport | **339 ms** | **5.8 ms** | **10.4 ms** | **3.1 %** | **38 MB** | 0 of 3300 |
| HEVC 2160p60 | VLC 3.0.24 | 601 ms | 104 ms | 104 ms | 9.9 % | 226 MB | 0 of 3295 |
| | reelport | **342 ms** | **5.9 ms** | **9.8 ms** | **3.0 %** | **47 MB** | 0 of 3300 |

In 3 of 8 runs the on-screen clock check read 0 s throughout while playback went on; the cause is not known.

### AV1 and VP9

| | reelport | VLC 3.0.24 |
|---|---|---|
| AV1: first picture | 333 to 337 ms | 545 to 555 ms |
| AV1: seek | 10.8 to 11.5 ms | 64 to 129 ms |
| AV1: CPU at 1080p30, 1080p60, 2160p60 | 1.5, 2.4, 2.5 % | 4.2, 6.6, 6.8 % |
| AV1: private memory at 1080p | 51, 54 MB | 59, 62 MB |
| AV1: private memory at 2160p60 | 105 MB | 97 to 121 MB |
| VP9: first picture | 380 to 385 ms | 599 to 620 ms |
| VP9: seek to the exact frame | 10.8 to 16.0 ms | 100 to 319 ms |
| VP9: CPU at 1080p30, 1080p60, 2160p60 | 1.95, 3.39, 3.64 % | 6.15, 9.52, 10.4 % |
| VP9: private memory | 39.3, 39.4, 52.6 MB | 59.5, 61.9, 116.6 MB |

At 2160p60 AV1 takes more memory than VLC in most runs: the RTX 4060's driver adds about 50 MB at the first AV1 inter frame.

## Video on the processor

VLC with its software decoder. CPU as % of one core over 10 s unless said; first picture: median of 3 launches (5 for H.264); seek: median of 9 seeks to the exact frame. No player dropped a frame.

### H.264

Playing, 30 s. reelport's CPU and memory figures do not include sound decoding; VLC decodes the AAC track.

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

reelport needs slightly more processor time than VLC (FFmpeg's decoder). Decoding only, in frames per second:

| file | reelport, 1 thread | 4 threads | 8 threads | FFmpeg, 1 thread | 4 threads | reelport / FFmpeg, 1 thread |
|---|---|---|---|---|---|---|
| H.264 1080p30 | 256 | 502 | 571 | 345 | 1040 | 0.74 |
| H.264 1080p60 | 299 | 677 | 889 | 403 | 1256 | 0.74 |
| H.264 2160p60 | 86 | 143 | 145 | 117 | 367 | 0.73 |

### VP8

| file | player | first picture | CPU | memory | dropped | seek |
|---|---|---|---|---|---|---|
| VP8 1080p30 | VLC 3.0.24 | 586 ms | 13.5 % | 105.4 MB | 0 of 294 | 97 ms |
| | reelport, its own decoder | 394 ms | 12.0 % | 55.6 MB | 0 of 300 | 78 ms |
| | reelport through FFmpeg | 395 ms | 12.6 % | 100.8 MB | 0 of 300 | 220 ms |
| VP8 640 x 360 with alpha | VLC 3.0.24 | 634 ms | 6.3 % | 46.7 MB | 0 of 296 | 68 ms |
| | reelport, its own decoder | 375 ms | 3.8 % | 28.7 MB | 0 of 300 | 22 ms |
| | reelport through FFmpeg | 389 ms | 4.2 % | 36.1 MB | 0 of 300 | 67 ms |

Decoding only at 1080p on one thread reelport takes 1.28 to 1.47 times FFmpeg's time.

### VP9

| file | player | first picture | CPU | memory | dropped | seek |
|---|---|---|---|---|---|---|
| VP9 1080p30 | VLC 3.0.24, software | 941 ms | 13.0 % | 108.2 MB | 0 of 305 | 272 ms |
| | reelport, its own decoder | 364 ms | 14.6 % | 58.8 MB | 0 of 300 | 467 ms |
| | reelport through FFmpeg | 341 ms | 12.9 % | 101.7 MB | 0 of 300 | 490 ms |
| VP9 10-bit 1080p30 | VLC 3.0.24, software | 922 ms | 16.5 % | 171.8 MB | 0 of 304 | 297 ms |
| | reelport, its own decoder | 354 ms | 23.4 % | 92.0 MB | 0 of 300 | 479 ms |
| | reelport through FFmpeg | 354 ms | 18.5 % | 173.3 MB | 0 of 300 | 563 ms |
| VP9 640 x 360 with alpha | VLC 3.0.24, software | 956 ms | 5.9 % | 45.6 MB | 0 of 297 | 68 ms |
| | reelport, its own decoder | 350 ms | 4.1 % | 29.1 MB | 0 of 300 | 44 ms |
| | reelport through FFmpeg | 356 ms | 3.9 % | 37.2 MB | 0 of 300 | 67 ms |

VLC takes less processor time at 1080p and seeks faster there. Decoding only, one thread: 1.51 times FFmpeg's time.

### AV1

| file | player | first picture | CPU | memory | dropped | seek |
|---|---|---|---|---|---|---|
| AV1 1080p30 | VLC 3.0.24, software | 1557 ms | 16.5 % | 152.5 MB | 0 of 304 | 314 ms |
| | reelport, its own decoder | 414 ms | 50.6 % | 92.5 MB | 0 of 300 | 1130 ms |
| | reelport through FFmpeg | 362 ms | 14.2 % | 118.8 MB | 0 of 300 | 596 ms |
| AV1 10-bit 1080p30 | VLC 3.0.24, software | 1366 ms | 24.5 % | 236.5 MB | 0 of 304 | 327 ms |
| | reelport, its own decoder | 399 ms | 137.0 % | 145.2 MB | 0 of 300 | 2813 ms |
| | reelport through FFmpeg | 336 ms | 22.8 % | 213.0 MB | 0 of 300 | 804 ms |
| AV1 720p30 | VLC 3.0.24, software | 544 ms | 9.9 % | 86.7 MB | 0 of 300 | 165 ms |
| | reelport, its own decoder | 362 ms | 74.3 % | 51.7 MB | 0 of 300 | 1635 ms |
| | reelport through FFmpeg | 354 ms | 7.8 % | 67.3 MB | 0 of 300 | 284 ms |

VLC (dav1d) takes a third to an eighth of the processor time and seeks 3.6 to 10 times faster.

Decoding speed as a multiple of real time, pinned to the performance cores:

| file | 1 thread | 2 threads | 4 threads |
|---|---|---|---|
| AV1 1080p (2 tile columns) | 2.28x | 3.18x | 3.32x |
| AV1 10-bit 1080p | 0.84x | 1.38x | 1.85x |
| AV1 720p | 1.54x | 2.38x | 3.27x |
| 1080p with film grain | 1.57x | 2.37x | 2.74x |
| 2160p, 4 tile columns | 0.77x | 1.37x | 1.90x |
| 2160p, 1 tile column | 0.80x | 0.85x | 0.88x |

On one thread at 1080p dav1d is about 5 times as fast as reelport.

### HEVC

| file | player | first picture | CPU | memory | dropped | seek |
|---|---|---|---|---|---|---|
| HEVC 1080p30 | VLC 3.0.24, software | 971 ms | 20.1 % | 224.9 MB | 0 of 300 | 319 ms |
| | reelport, its own decoder | 373 ms | 44.4 % | 85.2 MB | 0 of 300 | 530 ms |
| | reelport through FFmpeg | 361 ms | 20.5 % | 116.4 MB | 0 of 300 | 852 ms |
| HEVC 10-bit 1080p30 | VLC 3.0.24, software | 1135 ms | 26.0 % | 318.6 MB | 0 of 305 | 359 ms |
| | reelport, its own decoder | 390 ms | 54.0 % | 102.2 MB | 0 of 300 | 573 ms |
| | reelport through FFmpeg | 388 ms | 33.4 % | 189.9 MB | 0 of 300 | 1048 ms |
| HEVC 720p30 | VLC 3.0.24, software | 972 ms | 10.0 % | 109.0 MB | 0 of 304 | 92 ms |
| | reelport, its own decoder | 373 ms | 21.1 % | 54.1 MB | 0 of 300 | 199 ms |
| | reelport through FFmpeg | 353 ms | 8.4 % | 67.9 MB | 0 of 300 | 297 ms |

VLC takes about half the processor time and seeks 1.6 to 2.2 times faster. Decoding speed:

| file | 1 thread | 4 threads | times FFmpeg's time, 1 / 4 threads |
|---|---|---|---|
| HEVC 1080p | 3.22x | 6.18x | 1.96 / 2.52 |
| HEVC 10-bit 1080p | 3.27x | 6.28x | 1.66 / 2.19 |
| 2160p, wavefronts | 1.28x | 3.03x | 1.79 / 2.38 |
| HEVC 720p | 11.25x | 14.96x | 1.99 / 3.15 |

### MPEG-2

Two grainy interlaced clips with MP2 sound. CPU over 8 s. "No card" is decoding on the processor; both players still draw with the card.

| clip | player | first picture | CPU | memory | shown a second | dropped |
|---|---|---|---|---|---|---|
| 1080i, 18 Mb/s (.ts) | VLC 3.0.24 | 634 ms | 6.5 % | 60 MB | 50 | 0 |
| | reelport | **460 ms** | **3.2 %** | **46 MB** | 50 | 0 |
| | VLC, no card | 1097 ms | **19.1 %** | 111 MB | 25 | 0 |
| | reelport, no card | **442 ms** | 36.0 % | **75 MB** | **50** | 0 |
| 576i, 6 Mb/s (.vob) | VLC 3.0.24 | 1317 ms | 12.3 % | 58 MB | 50 | 0 |
| | reelport | **450 ms** | **3.3 %** | **46 MB** | 50 | 0 |
| | VLC, no card | 1653 ms | 12.2 % | 55 MB | 25 | 0 |
| | reelport, no card | **411 ms** | **10.7 %** | **36 MB** | **50** | 0 |

Without the card VLC takes less processor time at 1080i and shows 25 pictures a second; reelport shows 50.

### ProRes

FFmpeg's decoder and reelport's behind the same player, pictures handed to the host, 12 s films, 12 jumps each.

| film | decoder | jump | processor | memory |
|---|---|---|---|---|
| 1080p30 HQ | FFmpeg | 88 ms | 60 % of a core | 286 MB |
| | reelport | **16 ms** | **39 %** | **139 MB** |
| 1080p30 4444 | FFmpeg | 119 ms | 90 % | 305 MB |
| | reelport | **20 ms** | **54 %** | **140 MB** |
| 1080i | FFmpeg, 30 pictures a second | 94 ms | 38 % | 312 MB |
| | reelport, a picture a field | **37 ms** | 40 % | **164 MB** |
| 2160p30 HQ, 930 Mb/s | FFmpeg | 351 ms | 430 % | 968 MB |
| | reelport | **51 ms** | **256 %** | **353 MB** |

In a window against VLC 3.0.24 at 1080p30: first picture after 284 ms against 681, 15 % of a core against 38, 66 MB against 196.

### Motion JPEG

Playing, FFmpeg's decoder and reelport's behind the same player: 1080p30 4:2:2 at 83 Mb/s takes 12 to 16 % of a core against 30 to 31 %, and 2160p30 4:2:0 at 150 Mb/s 37 to 38 % against 74 to 82 %, with 110 and 224 MB of memory against 162 and 374.

## Sound files

A PyInstaller + PySide6 program using reelport against VLC 3.0.24, both launched with the file, 3 runs each; the sound read from the speakers by loopback capture (medians). reelport's memory is the whole program, Python and Qt included.

| File | Launch to sound | CPU (one core) | Private memory | Seek to sound |
|---|---|---|---|---|
| FLAC 44.1 kHz | 163 ms (VLC 377) | 0.9 % (VLC 2.3) | 20.3 MB (VLC 19.2) | 18 ms (VLC 24) |
| Vorbis in Ogg 44.1 kHz | 172 ms (VLC 368) | 0.9 % (VLC 1.4) | 20.5 MB (VLC 19.1) | 19 ms (VLC: no sound, it stops) |
| WAV 16-bit 44.1 kHz | 154 ms (VLC 337) | 0.8 % (VLC 1.6) | 20.2 MB (VLC 20.8) | 18 ms (VLC 20) |
| Opus in Ogg 48 kHz, 128 kbit/s | 159 ms (VLC 331) | 0.9 % (VLC 1.5) | 20.3 MB (VLC 19.3) | 21 ms (VLC 611) |
| Opus in WebM 48 kHz, 128 kbit/s | 163 ms (VLC 335) | 1.0 % (VLC 2.5) | 20.2 MB (VLC 19.2) | 28 ms (VLC 30) |
| AC-3 5.1 48 kHz, 448 kbit/s (.ac3) | 154 ms (VLC 336) | 0.7 % (VLC 2.1) | 20.0 MB (VLC 19.9) | 24 ms (VLC 38) |
| AC-3 5.1 48 kHz, 448 kbit/s in Matroska | 157 ms (VLC 337) | 0.7 % (VLC 2.0) | 20.1 MB (VLC 20.0) | 23 ms (VLC 22) |
| E-AC-3 5.1 48 kHz, 448 kbit/s in MP4 | 150 ms (VLC 335) | 0.7 % (VLC 1.4) | 20.2 MB (VLC 19.8) | 18 ms (VLC 64) |
| DTS 5.1 48 kHz, 1536 kbit/s (.dts) | 196 ms (VLC 343) | 0.9 % (VLC 2.3) | 20.5 MB (VLC 21.3) | 28 ms (VLC 30) |

Memory is a tie within 1.4 MB. The AC-3, E-AC-3 and DTS files use a third to a half of VLC's processor time; the DTS file starts 40 to 45 ms later than the AC-3 files. AAC, MP3 and ALAC are not listed: their last comparison used Windows' decoders, which reelport no longer uses.

### Decoder speed

Times real time on one thread.

| 5.1 at 48 kHz | reelport | FFmpeg 9.0.1 |
|---|---|---|
| AC-3 448 kbit/s | 689 | 747 |
| E-AC-3 384 kbit/s | 745 | 793 |
| DTS 1536 kbit/s | 548 | 394 |

ALAC, five minutes of sound:

| | reelport | Windows' decoder |
|---|---:|---:|
| 16-bit 44.1 kHz stereo | 411 | 313 |
| 24-bit 96 kHz stereo | 190 | 120 |
| 16-bit 48 kHz 5.1 | 311 | 239 |

### Speed change and equalizer

reelport's sound pipeline against VLC 3.0.24 writing to a file, test signals at 48 kHz stereo.

| Speed | Pitch, 440 Hz / 1 kHz | Worst tone of a mix | Length error | Clicks (of 22) | Onset smear | Spectral distance | End |
|---|---|---|---|---|---|---|---|
| 0.25x (reported) | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.00 cents (VLC 16.61) | +0.001 % (VLC +0.001) | 22 (VLC 22, all doubled) | 0.0 ms (VLC 0.13) | 1.49 dB (VLC 4.49) | +0 frames (VLC -8180) |
| 0.5x | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.00 cents (VLC 19.76) | -0.003 % (VLC -0.002) | 22 (VLC 22, all doubled) | 0.0 ms (VLC 0.13) | 1.50 dB (VLC 4.45) | +0 (VLC -3380) |
| 1.5x | 0.00 / 0.00 cents (VLC -0.05 / 0.00) | 0.09 cents (VLC 20.36) | -0.009 % (VLC -0.101) | 22 (VLC 21) | 0.0 ms (VLC 0.13) | 1.61 dB (VLC 4.20) | +0 (VLC -1140) |
| 2x | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.00 cents (VLC 18.07) | +0.003 % (VLC -0.370) | 22 (VLC 13) | 0.0 ms (VLC 0.13) | 1.76 dB (VLC 4.81) | +0 (VLC -500) |
| 4x (reported) | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.01 cents (VLC 9.80) | +0.026 % (VLC -9.56) | 22 (VLC 4) | 0.0 ms (VLC 0.10) | 1.89 dB (VLC 4.83) | +0 (VLC +460) |

The equalizer is within 0.001 dB of its target at the 10 band centres in all 35 cases tried; VLC, whose bands overlap, is off by 0.04 to 20.9 dB.

Real-time processor use (% of one core, whole process), FLAC: 0.15 % at 1x (VLC 2.37), 0.84 % at 2x (VLC 3.72). VLC's figures include its interface.

## Subtitles

Picture subtitles against the pictures they were made from:

| | ink box (pass: 2 px) | PSNR over grey | start and end |
|---|---|---|---|
| Blu-ray (`.sup`, MKV, M2TS) | within 1 px | 40.8 to 41.8 dB | within 1 ms |
| DVB (MKV, TS) | within 1 px | 40.7 to 41.8 dB | within 1 ms |
| DVD (`.idx`, MKV, VOB) | within 1 px | 21 to 23 dB | within 9 ms (its steps are 11.4 ms) |
| XSUB (AVI) | exact | 15.6 to 16.9 dB | within 1 ms |

DVD and XSUB pictures have 4 colours, so smooth edges can't be kept; FFmpeg's decoders score the same within 0.01 dB on 8 of the 9 files.

Against VLC on a 10 s 720p clip, decoding on the processor:

| | CPU (VLC / reelport) | peak memory | first subtitle |
|---|---|---|---|
| heavy karaoke ASS | 8.19 / 6.59 s | 222 / 123 MB | 0.55 / 0.35 s |
| 50,000-cue SubRip | 2.33 / 1.23 s | 142 / 122 MB | 0.77 / 0.51 s |
| short SubRip | 1.25 / 1.17 s | 136 / 95 MB | 0.99 / 0.84 s |
| no subtitles | 1.30 / 1.53 s | 122 / 89 MB | |

## Frames for an editor

Against an earlier editor built on FFmpeg, the same Qt stage at 960 x 540, 13 videos, medians:

| | reelport | FFmpeg |
|---|---|---|
| seek to the frame shown | 2.8 to 13.2 ms | 37.1 to 129.8 ms |
| step back | 6.2 to 41.9 ms | 38.1 to 136.1 ms |
| step on | 2.3 to 3.8 ms | 0.7 to 1.2 ms |
| first open in a process | 209 to 229 ms | 129 to 192 ms |
| a later open | 12 to 48 ms | 59 to 127 ms |
| playing, CPU (one core = 100 %) | 15.5 to 39.3 % | 26.1 to 184.8 % |
| frames handed over, 15 s at 60 fps | 900 of 901 | 898 to 899 of 901 |
| private memory | 103 to 296 MB | 122 to 295 MB |
| probe | 0.3 to 2.8 ms (10 min MP4: 85 ms; 3.8 ms since) | 35 to 65 ms |
| 24 timeline pictures, 30 s / 10 min | 219 / 80 ms | 296 / 936 ms |

FFmpeg steps one frame on faster.

## Web files

Served on 127.0.0.1, 14 files of about 60 s, against VLC 3.0.24 as it comes and with software decoding (vlc-sw). Each cell is reelport / VLC / vlc-sw; stalls and the drop are reelport / VLC.

| File | First picture (ms) | CPU (% of a core) | Memory (MB) | Seek (ms) | Stalls at 2x / 1.2x | After the drop |
|---|---|---|---|---|---|---|
| h264-start.mp4 | 486 / 648 / 1,016 | 1.74 / 4.57 / 12.69 | 69.2 / 97.5 / 194.0 | 43 / 94 / 82 | 0 / 0 / 0 / 0 | plays on / plays on |
| h264-end.mp4 | 417 / 589 / 959 | 1.71 / 4.51 / 12.62 | 69.4 / 97.1 / 192.7 | 43 / 120 / 54 | 0 / 0 / 0 / 0 | plays on / plays on |
| h264.mkv | 400 / 580 / 950 | 1.76 / 5.52 / 13.66 | 69.2 / 96.8 / 192.3 | 49 / 100 / 51 | 0 / 0 / 0 / 0 | plays on / plays on |
| h264.ts | 466 / 580 / 945 | 1.75 / 4.56 / 12.60 | 67.0 / 97.4 / 192.8 | 67 / - / - | 0 / 0 / 1 / 1 | plays on / plays on |
| h264.flv | 452 / 576 / 954 | 1.82 / 5.33 / 13.65 | 66.5 / 99.3 / 195.0 | 70 / 102 / 60 | 0 / 0 / 0 / 0 | plays on / plays on |
| h264.avi | 520 / 579 / 964 | 1.83 / 9.86 / 17.95 | 66.3 / 101.2 / 196.6 | 56 / 729 / 736 | 0 / 0 / 0 / 1 | plays on / plays on |
| vp9.webm | 404 / 589 / 952 | 2.08 / 5.44 / 13.30 | 52.4 / 71.9 / 120.1 | 150 / 189 / 286 | 0 / 0 / 0 / 0 | plays on / plays on |
| av1.webm | 412 / 589 / 1,536 | 2.09 / 5.54 / 16.92 | 70.4 / 73.6 / 161.3 | 102 / 238 / 314 | 0 / 0 / 0 / 0 | plays on / plays on |
| hevc.mp4 | 413 / 587 / 973 | 1.75 / 4.71 / 19.74 | 54.3 / 112.6 / 234.7 | 75 / 125 / 315 | 0 / 0 / 0 / 0 | plays on / plays on |
| sound.mp3 | - / - / - | 0.34 / 1.68 / 1.72 | 16.4 / 22.2 / 22.4 | - / - / - | - / - | - / - |
| sound.m4a | - / - / - | 0.32 / 0.97 / 0.98 | 17.0 / 22.4 / 22.3 | - / - / - | - / - | - / - |
| sound.flac | - / - / - | 0.19 / 1.91 / 1.95 | 16.0 / 22.0 / 22.0 | - / - / - | - / - | - / - |
| sound.ogg | - / - / - | 0.19 / 1.08 / 1.20 | 15.3 / 21.1 / 21.4 | - / - / - | - / - | - / - |
| sound.wav | - / - / - | 0.15 / 1.27 / 1.26 | 20.1 / 26.4 / 26.5 | - / - / - | - / - | - / - |

Against vlc-sw one measure is worse: the FLV seek. Over HTTP reelport takes about 20 MB more than for the same file on disk (its cache).

## HLS

Each cell is reelport / VLC / vlc-sw.

| Stream | First picture (ms) | CPU (% of a core) | Memory (MB) | Dropped |
|---|---|---|---|---|
| TS master playlist | 399 / 614 / 1,180 | 1.83 / 5.92 / 14.06 | 64.2 / 105.9 / 192.7 | 0 / 0 / 0 |
| fMP4 master playlist | 402 / 615 / 1,069 | 1.66 / 5.31 / 13.43 | 62.9 / 126.5 / 210.5 | 0 / 0 / 0 |
| AES-128 | 398 / 628 / 1,145 | 1.59 / 5.83 / 9.02 | 51.6 / 77.2 / 112.6 | 0 / 0 / 0 |

| | reelport | VLC | vlc-sw |
|---|---|---|---|
| Seek in the 720p playlist (ms, median of 2) | 31.9 | 125.4 | 641.1 |
| Server held to 2 Mbit/s for 22 s: stalls (time frozen) | 2 (1.27 s) | 7 (15.74 s) | 8 (15.60 s) |
| Live: seconds behind the window's end (median, 25 s) | 6.1 | 8.19 | 8.70 |
| Live: stalls | 0 | 0 | 0 |
| Live: first picture (ms) | 412 to 417 | 625 to 631 | 1,005 |

Under the 2 Mbit/s hold reelport's first picture is later: 2,734 ms against VLC's 1,540, because it starts on the first variant listed.

## DASH

Each cell is reelport / VLC / vlc-sw.

| Stream | First picture (ms) | CPU (% of a core) | Memory (MB) | Dropped |
|---|---|---|---|---|
| `$Number$` (ABR, 3 sizes) | 395 / 602 / 1,111 | 1.63 / 5.26 / 13.45 | 73.8 / 122.0 / 211.1 | 0 / 0 / 0 |
| `SegmentBase` | 395 / 642 / 1,152 | 1.50 / 5.05 / 5.50 | 52.0 / 65.7 / 63.7 | 0 / 0 / 0 |
| WebM (VP9, Opus) | 391 / none / none | 1.62 / none / none | 40.1 / none / none | 0 / none / none |

| | reelport | VLC | vlc-sw |
|---|---|---|---|
| Seek at 720p (ms, median of 6 seeks) | 32.4 | 91.3 | 91.6 |
| Seeks landing on the frame asked for | 6 of 6 | 0 of 6 (2 frames early) | 0 of 6 (2 frames early) |
| Server held to 1.5 Mbit/s for 22 s: stalls (time frozen) | 0 | 3 (9.77 s) | 4 (9.95 s) |
| First picture under that hold (ms) | 3,382 | 8,946 | 8,971 |
| Live: seconds behind the server's edge (median, 25 s) | 5.27 | 11.43 | 11.8 |
| Live: stalls | 0 | 0 | 0 |
| Live: first picture (ms) | 382 | 667 | 1,121 |

VLC shows no picture from the WebM stream.

## Radio

Each cell is reelport / VLC.

| Station | First sound (ms) | CPU (% of a core) | Memory (MB) |
|---|---|---|---|
| MP3 | 252 / 442 | 0.84 / 1.51 | 17.6 / 21.2 |
| AAC | 219 / 544 | 0.84 / 1.46 | 18.5 / 21.3 |
| Opus | 1,735 / 2,169 | 0.47 / 1.10 | 19.8 / 21.7 |

| | reelport | VLC |
|---|---|---|
| Titles missed or wrong (of 5 sent, read from VLC's window) | 0 | 4 |
| A title's block sent to shown (s, median) | 0.38 | 0.05 |
| Sound lost when the station drops the connection | 0 s | none seen (its clock has 1 s steps) |
| 60 s steady: underruns | 0 | 0 |

VLC shows a title sooner after the server sends it: it shows it when its block arrives, reelport when its sound plays.

## IPTV lists

Latheport, the player built on reelport, where a window is involved.

| | reelport or Latheport | VLC |
|---|---|---|
| The 50-channel trick list: names as written | 50 of 50 | 44 of 50 |
| The same list: groups | 19 of 19 | none |
| The list served as `application/vnd.apple.mpegurl` | read | not opened |
| 5,000 channels listed (3 runs) | 38 to 45 ms, 30.6 MB peak | 1.6 to 1.7 s, 86 to 87 MB |
| 50,000 channels listed (3 runs) | 256 to 288 ms, 82 MB peak | 32 to 64 s, 228 to 242 MB |
| 50,000 channels in Latheport: read, shown, slowest filter keystroke | 297 to 341 ms, 25 to 26 ms, 43 to 51 ms | |
| First picture opening a list of 50 channels (ms, median of 7) | 1,588 | 1,912 |
| ... of 5,000 channels | 1,690 | 3,408 |
| ... of 50,000 channels | 2,799 | none in 15 s (14 of 14 launches) |
| 5,000 channels loaded, a channel playing: CPU (% of a core), memory (MB) | 2.4, 100.3 | 6.8, 82.5 |
| Channel switch, live MPEG-TS (ms, median of 24) | 1,223 | 3,521 |
| ... live HLS | 43 | 527 |
| ... live DASH | 54 | 607 |
| ... radio (to 1 s of sound, less that second) | 79 | 359 |
| A live MPEG-TS channel opened by its address: first picture (ms, median of 7) | 1,602 | 1,865 |

With 5,000 channels loaded VLC takes less memory.

## RTSP cameras

A 1280 x 720 H.264 camera at 25 fps with a keyframe every 2 s, VLC with `--rtsp-tcp`.

| Over TCP | reelport | VLC |
|---|---|---|
| First picture (median of 5, joined at the same places) | 1,267 ms | 1,511 ms |
| Latency on screen, median and worst | 577 and 653 ms | 1,270 and 1,286 ms |
| CPU while playing | 2.0 % of a core | 3.6 % |
| Private memory | 79.2 MB | 59.3 MB |
| Recovery after a dropped connection | 0.12 s | 0.08 s |
| 1 % of packets lost and reordered, 30 s: freezes over 1 s a run | 0.33 (6 runs) | 0.5 (4 runs) |
| The same: longest gap, and frames shown | 2.05 s, 86 to 99 % | 1.09 s, 81 to 83 % |
| The same: pictures until the frame number reads right again, median and worst | 1.5 and 49 | 1.1 and 10 |

VLC takes less memory, and under loss its longest gap and worst healing were shorter in these runs. Joined 0.1 s before a keyframe VLC is sooner (705 against 904 ms).

## DVD titles

Each cell is reelport / VLC.

| disc | title's first picture (ms) | chapter next | chapter previous | seek to 60 % | title switch | CPU (% of a core) | memory (MB) | dropped |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| NTSC, folder | 501 / 617 | 45 / 579 | 14 / 495 | 23 / 535 | 69 / 583 | 1.6 / 15.5 | 45 / 51 | 0 / 0 |
| NTSC, image | 505 / 612 | 46 / 576 | 19 / 496 | 23 / 541 | 65 / 581 | 1.6 / 15.7 | 46 / 51 | 0 / 0 |
| PAL, folder | 496 / 615 | 40 / 634 | 14 / 525 | 23 / 559 | 79 / 104 | 1.4 / 17.5 | 44 / 51 | 0 / 0 |
| PAL, image | 528 / 625 | 44 / 634 | 23 / 519 | 27 / 554 | 85 / 96 | 1.5 / 16.9 | 43 / 51 | 0 / 0 |
| first play, folder | 507 / 631 | 33 / 605 | 23 / 506 | 24 / 511 | 60 / 571 | 1.6 / 15.9 | 44 / 51 | 0 / 0 |
| first play, image | 522 / 628 | 34 / 584 | 27 / 506 | 24 / 506 | 56 / 574 | 1.7 / 16.1 | 44 / 51 | 0 / 0 |
| CHP training (public) | 3,482 / 3,929 | | | | | 1.7 / 14.3 | 44 / 52 | 0 / 0 |
| JROTC (public) | 504 / 638 | | | | | 2.4 / 15.0 | 50 / 55 | 0 / 0 |
| Workin' Stiff (public) | 1,843 / 2,158 | | | | | 2.0 / 19.6 | 45 / 53 | 0 / 0 |

## DVD menus

Each cell is reelport / VLC.

| disc | first menu picture (ms) | button lit after a key | menu to title | menu key from a title | resume | CPU, moving menu (% of a core) | CPU, still menu | memory, moving / still (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| NTSC, folder | 514 / 640 | 11.7 / 10.1 | 80 / 104 | 49 / 105 | 80 / none | 2.4 / 15.5 | 0.39 / 1.86 | 55 / 55, 48 / 55 |
| NTSC, image | 501 / 622 | 11.9 / 10.4 | 81 / 102 | 48 / 93 | 81 / none | 2.4 / 15.6 | 0.40 / 1.86 | 55 / 55, 48 / 55 |

A button lights about 1.6 ms later in reelport, partly from how the key is sent in the test.

## Blu-ray

Each cell is reelport / VLC.

| disc | playlists reached | first picture (ms) | chapter next | chapter previous | seek to 60 % | playlist switch | CPU (% of a core) | memory (MB) | dropped |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| H.264, folder | 4 / 1 of 4 | 520 / 630 | 34 / 1,546 | 24 / 1,464 | 24 / 1,546 | 74 / not in VLC's list | 1.6 / 4.8 | 60 / 90 | 0 / 0 |
| H.264, tsMuxeR's image | 1 / 1 of 1 | 507 / 639 | | | | | 1.5 / 4.9 | 54 / 91 | 0 / 0 |
| H.264, whole-folder image | 4 / none | 512 / no picture | 39 / | 24 / | 24 / | 56 / | 1.6 / | 59 / | 0 / |
| HEVC, folder | 2 / 1 of 2 | 511 / 666 | 35 / 1,704 | 27 / 461 | 23 / 462 | 60 / not in VLC's list | 1.6 / 4.7 | 42 / 107 | 0 / 0 |
| HEVC, tsMuxeR's image | 1 / 1 of 1 | 529 / 665 | | | | | 1.6 / 4.6 | 42 / 112 | 0 / 0 |
| Big Buck Bunny (AVCHD) | 1 / 1 of 1 | 4,932 / 5,495 | | | | | 1.7 / 4.4 | 57 / 74 | 0 / 0 |
| Sita Sings the Blues | 1 / 1 of 1 | 8,605 / 9,697 | | | | | 2.2 / 5.5 | 49 / 56 | 0 / 0 |

VLC reaches only the playlist the disc's index plays.

## Cameras

A webcam at 1920x1080 NV12, against VLC 3.0.24 through DirectShow, 5 runs of 60 s:

| | reelport | VLC |
|---|---|---|
| first picture, from launch | 1.043 s (0.861 s from the open) | 1.102 s |
| processor | 1.47 % of a core | 20.51 % |
| private memory | 26.8 MB | 110.6 MB |
| frames presented of those received | 1080 of 1080 in each run | not counted |
| a frame's own time to its present | 34.2 ms (90 % within 34.6) | not measured |

## Recording

A test pattern and tone recorded for 60 s. VLC can't see the pattern as a camera, so its column is VLC transcoding a lossless copy of the same frames at the same bit rate.

| 1280x720 30 fps | reelport | VLC stand-in |
|---|---|---|
| frames in the file of those sent | 1800 of 1800, each once, in order | 1798 of 1800 (its last 2 lost) |
| PSNR Y / SSIM / VMAF | 42.66 dB / 1.000 / 99.998 | 78.78 dB / 1.000 / 99.994 |
| sound against picture (60 clicks) | +30.8 ms (runs 21.9, 30.8, 33.3), no drift | 0.0 ms, one stretch +34 ms |
| file size | 2.13 MB | 1.85 MB |
| processor | 6.4 % of a core, 3.85 core-seconds for 60 s | 14.93 core-seconds |
| peak private memory | 59.9 MB | 178.9 MB |

| 1920x1080 60 fps | reelport | VLC stand-in |
|---|---|---|
| frames in the file of those sent | 3600 of 3600, each once, in order | 3596 of 3600 (its last 4 lost) |
| PSNR Y / SSIM / VMAF | 42.68 dB / 1.000 / 99.998 | 74.18 dB / 1.000 / 99.997 |
| sound against picture (60 clicks) | +4.4 ms (runs 2.6, 4.4, 11.1), no drift | 0.0 ms, one stretch +16 ms |
| file size | 3.59 MB | 2.61 MB |
| processor | 13.3 % of a core, 7.98 core-seconds | 58.51 core-seconds |
| peak private memory | 68.6 MB | 358.7 MB |

x264 (VLC) keeps a higher PSNR in a smaller file on these mostly flat frames, and its sound sits closer to the picture.

## Other figures

| what | figure |
|---|---|
| Visualizer on a 60 s MP3 | 2.5 % of a core, 0.08 % of the 3D engine, 9.4 MB (VLC's spectrum: 2.9 %, 3.3 %, 32.6 MB) |
| First video frame after `rp_warm` | about 31 ms instead of 246 ms |
| Stage, RTX 4060 | 4K60 H.264 drawn at 4K 209 times a second, 27 with noise removal; 1080p 741 and 107 |
| Stage noise removal, 8 made films, against FFmpeg 9.0.1 | 2.4 to 3.5 dB closer to the clean picture than `hqdn3d`, 0.8 to 2.0 dB than `fftdnoiz`; 0.6 dB behind to 0.5 dB ahead of `nlmeans` |
