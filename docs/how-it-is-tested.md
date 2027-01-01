# How it is tested

`cargo test --release`, the Python tests in `python/tests` and CI on Windows and Ubuntu run from a clone. The larger comparisons below were run on the developer's machine against FFmpeg 9.0.1 as a program (never its source), with test films and discs that are not in the repository. Each comparison had a control that had to fail, such as the next frame, a planted fault or one byte changed.

## Video decoders

| decoder | compared | result |
|---|---|---|
| H.264, H.265, AV1, VP9 on the graphics card | frames against FFmpeg's, two vendors' cards | identical, except AV1 film grain on an Intel UHD 770 |
| H.264 on the processor | 67 libx264 streams and 206 JVT conformance streams | 64 and 100 identical; the rest refused by name; none differs |
| VP8 | 38 files | 3252 of 3252 pictures identical |
| VP9 | 41 files, against FFmpeg's `vp9` and `libvpx-vp9` | 4106 of 4106 identical |
| AV1 | 66 files, against `libdav1d` and `libaom-av1` | 5972 of 5972 identical |
| HEVC | 147 ITU conformance streams | published checksums match; 143 identical to FFmpeg, which differs from the checksums on the other 4 |
| HEVC | 31 libx265 streams and test files | 4134 of 4142 frames identical to FFmpeg |
| MPEG-2, MPEG-1 | 360 random valid streams and 16 encoded files | no sample more than 1 from FFmpeg's exact transform |
| Motion JPEG | 117 pictures in every layout | no sample more than 1 apart |
| ProRes | 422, Proxy, 4444, 4444 XQ, both field orders | no luma sample more than 1 level of 1,024 apart |

Not reached by any stream here: AV1 intra-only frames and the dual filter; VP9 shown-again, intra-only and reference size changes on the graphics card; Motion JPEG from a real capture card.

## Sound decoders

| decoder | result |
|---|---|
| PCM, FLAC, ALAC | bit-exact (ALAC: 111 of 111 files from known PCM) |
| Vorbis | within 3.6e-7 of full scale over 118 files |
| Opus | the 12 RFC 8251 test vectors pass `opus_compare`; against FFmpeg's libopus on 56 files, SNR 99.4 dB or better |
| AAC LC | SNR 135.8 dB or better; perceptual noise substitution is random by design |
| HE-AAC v1 and v2 | 500 made-up streams, worst frame 101.8 dB; no file from a real encoder was at hand |
| MP3, MP2, MP1 | 95 files from real encoders within 5e-6 of full scale |
| AC-3, E-AC-3, DTS core | 74 files, SNR 100.7 dB or better |

Not compared with another decoder, because no encoder here writes them: E-AC-3 spectral extension, enhanced coupling, AHT and short frames; DTS joint intensity, sum/difference, transients, Huffman-coded scale factors and dynamic range coefficients.

The AC-3 and DTS tables are generated from the ETSI standards by `tools/ac3_tables.py` and `tools/dts_tables.py`. Errors in the printed standards found on the way: TS 102 114 Table D65 lacks the codes of levels 31, -31, 32 and -32; Table D129 prints 37 twice; Table V.7 prints 47 for 147.

## Containers, discs and subtitles

- AVI, MPEG-TS and program streams, FLV: packets, sizes, keyframes and times against FFmpeg's on 22, 55 and 41 files, damaged copies included.
- File start times: 1226 of 1232 checks on 36 files; the other 6 are one AVI whose first chunk FFmpeg's muxer writes 100 s early.
- Probe: matches ffprobe on 20 files; stored pixel format and colour on 46 of 46 files where reelport gives them.
- Display shape: 31 of 31 files with non-square pixels within 1 px.
- Discs: 117 of 117 files on 9 images identical to Windows' own read; DVD and Blu-ray pictures identical to FFmpeg's decode of the same cells and clips. No real optical drive was tested.
- DVD menus: 38 of 38 buttons of the test discs land where their authoring says.
- Subtitles: 275 of 275 cues exact on 64 files; ASS drawing lands within 2 px of libass at 115 of 127 moments.
- Matroska text and picture subtitle tracks read cue for cue as FFmpeg extracts them.

## Network

All on 127.0.0.1 against test servers. The same frames come over HTTP, HLS and DASH as from the files on disk. Live streams, reconnects, DRM refusals, certificate refusals and lossy RTSP cameras are each driven by the server. RTSP was checked against FFmpeg's own RTSP publish: 40 of 40 joins show every picture in order.

## Damaged input and threads

Every reader and decoder has a mutation loop: thousands of damaged copies must end in pictures or an error, with no panic and no hang, and a planted panic must be caught. `storm.exe`, `sessions.exe` and `fuzz.exe` drive the interface from 8 threads, open files 100 times in a row and mix random calls with damaged files.

## Cameras and recording

A built-in test camera and microphone give numbered frames and clicks, so a recording is checked frame by frame. On a real webcam every received frame was shown. Not measured: frame-to-screen latency and dropped frames against known frames on a real camera. Cameras on Linux are tested against a stand-in for the kernel driver.

The Windows test camera in `examples/testcam.rs` registers for the current user, but Windows' camera service does not start it, so it is not used for measurements.

## Test switches

For tests only: `REELPORT_TEST_VP8`, `_MJPEG`, `_PRORES` (`ffmpeg` hands the codec to FFmpeg), `REELPORT_TEST_VP9`, `_AV1`, `_HEVC` (`own`, `gpu`, `ffmpeg`), `REELPORT_TEST_<codec>_NO_CARD=1`, `REELPORT_TEST_<codec>_THREADS=N`, `REELPORT_HEVC_SIMD=0|1`, `REELPORT_TEST_RTSP=noconceal`, `REELPORT_TEST_NET=noreconnect`, `REELPORT_TEST_RECORD=ffmpeg`. Tests that open this computer's camera and microphone run only with `REELPORT_CAMERA_TESTS=1`.
