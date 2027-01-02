# Changelog

## Unreleased

- XSPF playlists saved on disk decode percent-encoded characters, such as `%20`, in relative file names.
- AIFF and uncompressed AIFF-C sound files are read, played and searched without FFmpeg. Contributed by [@ccsdsg2001](https://github.com/ccsdsg2001) in [#7](https://github.com/crisptech/reelport/pull/7).
- WebVTT and SAMI subtitles show the characters that HTML names such as `&eacute;` and `&hellip;` stand for. Contributed by [@langrenlibai](https://github.com/langrenlibai) in [#8](https://github.com/crisptech/reelport/pull/8).

## 2026-12-26: reelport 0.1.0, the first release: a media library with its own readers and decoders

- Plays video and sound on Windows, and on Linux without a window of its own, with a C interface and a Python package.
- Decodes H.264, HEVC, AV1, VP9 and MPEG-2 on the graphics card, and has its own processor decoders for H.264, HEVC, AV1, VP9, VP8, MPEG-2, MPEG-1, Motion JPEG and ProRes.
- Reads MP4 and QuickTime, Matroska and WebM, AVI, MPEG transport and program streams and FLV with its own readers.
- Decodes FLAC, ALAC, Vorbis, Opus, MP3, MP2, MP1, AAC and HE-AAC, AC-3, E-AC-3, the DTS core and PCM itself; no sound goes through Windows' decoders.
- Plays WMV, DV, Xvid, DNxHR and other formats through FFmpeg when you give its path.
- Plays at 0.25x to 4x with the pitch kept, has a 10-band equalizer and a visualizer, and shows video at its display shape.
- Reads SubRip, WebVTT, ASS, TTML, MicroDVD and other subtitle files and embedded tracks, and draws text and picture subtitles, including Hindi, Thai and Arabic text.
- Plays files over HTTP and HTTPS, HLS (AES-128 included) and DASH, with adaptive quality and live playback; DRM is refused.
- Plays internet radio with song titles, IPTV channel lists, live MPEG-TS channels and RTSP cameras, showing damaged pictures rather than freezing.
- Opens DVD and Blu-ray images, folders and drives, with DVD menus and Blu-ray playlists; protected discs are refused.
- Gives frames to your own window, exact seeks and frame steps, a probe and timeline pictures.
- Has a stage for video editors: layers with 27 blend modes, keys, masks, transitions, noise removal and HDR input.
- Reads whole sound files and plays pushed sound for editors, with a slower, better time stretch and an effects rack.
- Opens cameras and microphones and records them to MP4 (with FFmpeg on Linux).
