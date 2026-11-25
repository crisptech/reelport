# reelport

A media library for playing sound and video on Windows without FFmpeg, for Latheport 2.0.

**Status: M6 stage 11, four video codecs in seven containers, nine sound codecs, speed with the pitch kept, an equalizer, a session interface for hosts and a Python package.** reelport plays **H.264, HEVC, AV1 and VP9 video
in MP4, Matroska (.mkv) and WebM, H.264 in AVI, H.264 and HEVC in MPEG transport streams (.ts, .m2ts) and program streams (.mpg, .vob), and all four in FLV**: its own MP4, Matroska, AVI, MPEG and FLV readers, its own H.264, HEVC, AV1 and VP9 bookkeeping,
and

- decoding on the graphics card through Direct3D 11 video (D3D11VA), the decoded pictures staying on the card
  from the decoder to the screen (the default; H.264, HEVC Main and Main 10, AV1 Main at 8 and 10 bits, VP9
  profiles 0 and 2), or
- its own **software H.264 decoder**, written from the ITU-T H.264 standard, when the graphics card cannot decode
  an H.264 stream or when it is asked for (flag 2048). Each picture shown is then copied to a texture for the
  same renderer. There is no software HEVC, AV1 or VP9 decoder: a graphics card that cannot decode them stops
  the file with a message that says so.

Pictures are shown on the vertical blank against the sound device's clock.

## Times

Every time reelport gives or takes (the position, the length, seeks, `start`, `rp_pause_at`, the frames handed to
a host, snapshots, timeline pictures, chapters and the JSON) is in seconds from the file's start, as ffprobe's
start time gives it: the earliest sound or picture, whatever clock the file keeps. A file whose time stamps begin
at 100 s (FFmpeg's `-output_ts_offset`, a part cut out with `-copyts`, a recording that started late) plays from
0, as in FFmpeg and VLC, and a picture that comes after the sound shows that much after 0. Each reader takes the
start off where it builds its times, so the video, the sound, the probe and the timeline pictures share it:

- **MP4 and MOV**: each sound and video track starts at its first picture or sound shown, or where its edit list
  puts it if that is later; the earliest of them is the start, taken off every track in its own time scale.
- **Matroska and WebM**: the earliest block time among the first 16 frames of each video and sound track (read
  up to 8 MB in), taken off every block and every Cue. The length is the Duration element less the start.
- **MPEG-TS and program streams**: the smallest first PTS of the program's tracks, across the 33-bit wrap (as before).
- **FLV**: the earliest of the first sound and picture shown (a picture's decoding time plus its composition time
  offset).
- **AVI**: the streams' `dwStart` places them, the sound's as the video's, and H.264 pictures with B-frames show as
  late as the stream reorders (2 pictures for x264), where FFmpeg places them.

Chapters are counted from the start too: one that begins before it begins at 0, and one that ends by then is left
out. When that would leave none (FFmpeg keeps chapters on the content's clock when it shifts the times), they are
given as the file has them.

Checked on 36 files made with FFmpeg (MP4, MOV, Matroska, WebM, MPEG-TS, FLV and AVI starting at 0 and at 100 s,
MPEG-TS at 26 h and across the wrap, video that starts 1 s after the sound, MP4 without an edit list and with
negative composition offsets, chapters, a subtitle track, parts cut with `-copyts`): opening at a time, 12 seeks,
steps on and back, `rp_pause_at`, the position, the length, the probe, snapshots, timeline pictures and chapters
against FFmpeg's frames (output-side `-ss`) and against the same file starting at 0: 1226 of 1232 checks pass,
against 716 before (17 that could not be graded are counted apart); the 6 left are on an AVI whose first chunk FFmpeg's own muxer writes 100 s before the rest.
The sound against the pictures (a click every second against the frame of that second, from reelport's readers)
is within 2 ms of FFmpeg on 20 of 22 files (18 before) and the same on every offset file as on its control
(0.00 to 0.02 ms apart, 0.67 ms on a Matroska copy whose millisecond time stamps round it, as in FFmpeg). The 2 left are MP4 files without an edit list: their AAC encoder delay plays (21 ms),
where FFmpeg drops it.

## Sound

reelport reads and decodes sound itself:

- **Files**: WAV (RIFF, RF64 and BW64; PCM of 8, 16, 24 and 32 bits, 32- and 64-bit floats, WAVE_FORMAT_EXTENSIBLE
  with its channel mask), native FLAC (with or without an ID3 tag in front), Ogg (RFC 3533: pages checked by
  their CRC, packets across pages, damaged pages skipped, seeking by bisection on the granule position) with
  Vorbis, FLAC or Opus (RFC 7845: pre-skip, end trimming by the last granule position, output gain, seeking
  80 ms early), MP3, ADTS AAC, AC-3, E-AC-3 and DTS files, and the sound tracks of Matroska/WebM (FLAC, Vorbis,
  Opus, PCM, AAC, MP3, ALAC, AC-3, E-AC-3, DTS; CodecDelay, SeekPreRoll and DiscardPadding are honoured) and MP4
  or QuickTime (FLAC, Opus, AAC, MP3, ALAC, AC-3, E-AC-3, DTS; the edit list's start and end are honoured). CAF
  files are refused by name.
- **Decoders**: PCM; FLAC from RFC 9639 (every subframe type, fixed orders 0 to 4, linear prediction of orders
  1 to 32, wasted bits, the three stereo decorrelations, 4 to 32 bits, 1 to 8 channels, CRC-8 and CRC-16
  checked); Vorbis I from the Xiph.Org specification (floor 1, residues 0 to 2, coupling, inverse MDCT through
  a complex FFT); Opus from RFC 6716 with the decoder changes of RFC 8251: SILK (narrow, medium and wide band),
  CELT and hybrid frames, mono and stereo, every frame size from 2.5 to 60 ms, all four packet codes (up to
  120 ms a packet), the mode transitions with their redundant frames, and up to 8 channels in channel mapping
  families 0 and 1 (Vorbis order, given out in WAVE order). Floor 0 Vorbis streams and Opus mapping families
  other than 0 and 1 (ambisonics, unnamed channels) are refused. AAC, MP3 and ALAC are decoded by Windows
  Media Foundation (see below). AC-3, E-AC-3 and the DTS core are decoded by reelport's own decoders, written from the
  ETSI standards (see below).
- **Accuracy**: PCM and FLAC are bit-exact with FFmpeg's decoders and Vorbis is within 3.6e-7 of full scale
  (SNR 135.7 dB or better) over 118 test files, whole and after a seek. Opus against FFmpeg's libopus decoder
  (float output) on 56 files made with FFmpeg's libopus encoder (every mode, bandwidth and frame size, mono,
  stereo, 3.0 to 7.1, 6 to 510 kbit/s, VBR, constrained VBR and CBR, in-band FEC, DTX, the encoder's own mode
  switches, output gain; in Ogg, WebM, Matroska and MP4): `opus_compare` (RFC 6716 section 6) passes on all of
  them (quality 95.4 % or more, 99.3 % or more without DTX), SILK-only files are bit-exact, the others are within
  1.2e-5 of full scale (SNR 99.4 dB or better); 7 seeks match too. Controls that must fail do: the output 2.5 ms
  late, one SILK step and one CELT step broken on purpose, and a wrong channel order.
- **Opus conformance**: the 12 official test vectors of RFC 8251 pass `opus_compare` both ways, stereo against
  the `.dec` files (quality 99.25 % or more, 4 of them bit-exact) and mono against the `m.dec` files (96.17 % or
  more), and the decoder's final range coder state matches the encoder's on every packet where the reference
  checks it (20063 packets a mode, 0 wrong). A mono downmix leaves out CELT's phase inversion, as RFC 8251
  section 10 allows; with the inversion the mono files fail (quality 39.2 %). Controls that must fail do: a SILK
  fault and a CELT fault fail 9 of the 12 vectors each (the other 3 do not use that part), the output 2.5 ms
  late fails all 12, and a copy with one range value changed is caught.
- **Lost Opus frames** are concealed. SILK frames are concealed as the RFC's reference decoder does (identical to
  libopus's output, or within 4e-3 of full scale where libopus differs, and identical again two frames on); CELT
  frames by shaped noise, the simplest concealment the RFC allows, where libopus extrapolates the pitch, so a
  lost CELT frame sounds different and the difference fades over a few frames. In-band FEC data is read past, not
  used to rebuild a lost packet.
- **Opus in MP4** (`Opus` sample entry, `dOps` box) is read as the Opus in ISOBMFF encapsulation (version 0.6.8)
  says: a `dOps` box of a version other than 0 is refused without reading further, the edit list (not the
  PreSkip field, which is informative there) decides where the sound starts and ends, a track with no edit list
  ends where its last sample's duration says, and a seek starts as far back as the `roll` sample group asks
  (or 80 ms, whichever is earlier).
- **Damaged files**: 20000 damaged copies of 34 small sound files (WAV, FLAC, Ogg, Matroska, WebM, MP4,
  QuickTime, MP3, ADTS, AC-3, E-AC-3, DTS; six of them Opus, seven AAC or MP3, eight AC-3, E-AC-3 or DTS, five
  ALAC) decode, seek and play through the mixer and resampler with no crash, no lost samples, no leak and none
  slower than 2 s (12794 played to the end, 7206 refused with a message).
- **Playback**: the sound is mixed to the device's channels (centre and surrounds folded in at -3 dB, LFE
  dropped when the device has none) and resampled to the device's rate by a polyphase windowed-sinc filter
  (flat to 0.01 dB up to 20 kHz between 44.1 and 48 kHz, aliases below -90 dB), then written into the WASAPI
  stream that is the clock: pictures follow the sound device. The device's own format is used and never
  changed. A file with no sound reelport decodes plays against silence, as before.
- **Sound files** (WAV, FLAC, Ogg, MP3, ADTS AAC, and Matroska, WebM or MP4 files with sound and no video, .m4a
  among them) play without a graphics device: the window opens and the sound starts about 30 to 40 ms after
  `rp_quickstart` (FLAC 34.9 ms, MP3 37.8 ms, AAC 40.3 ms in one measurement; opening a Media Foundation
  decoder takes about 6 ms of that).

### AAC and MP3 through Windows Media Foundation

reelport reads AAC and MP3 itself (the containers, the frames, the tags, the encoder delay and padding, seeking)
and hands the compressed frames to the AAC and MP3 decoders that come with Windows (Media Foundation transforms,
called through their documented COM interfaces; no crates). Media Foundation decodes; reelport decides what is
played.

| Format | Containers | Read by reelport | Decoded by |
|---|---|---|---|
| AAC LC, 8 to 48 kHz, 1 to 6 channels (mono to 5.1) | MP4/M4A (`esds`), Matroska/WebM (`A_AAC`), ADTS (.aac) | AudioSpecificConfig, edit list, CodecDelay, ADTS headers (7 and 9 octets) | Windows' AAC decoder |
| HE-AAC v1 and v2 (SBR, PS) | same | the configuration (explicit and backward-compatible signalling) | Windows' AAC decoder; not tested here |
| MP3 (MPEG-1, 2 and 2.5 layer III), CBR and VBR | .mp3, MP4 (`mp4a`, 0x6B and 0x69), Matroska (`A_MPEG/L3`) | frame sync (also after junk), ID3v2 and ID3v1 (and APE) tags, Xing/Info, LAME and VBRI headers, LAME encoder delay and padding, seeking | Windows' MP3 decoder |

- **Gapless**: the length played matches FFmpeg's on every test file. MP3 with a LAME tag starts 529 samples
  after the tag's encoder delay and ends at its padding, as FFmpeg does; MP3 without a tag is played whole.
  Where FFmpeg differs from what a file says (it misses the Info tag of an MP3 with junk before its first
  frame), the file's own fields decide.
- **Duration**: from the frame count of the Xing, Info or VBRI header, the MP4 or Matroska headers, or, for
  files that have none (every ADTS file, MP3 without such a header), from counting the frames at open (the
  first 8 MB, about 7 minutes of AAC at 160 kbit/s; a longer file is estimated from the average frame size
  there: 3604.5 s for a 3602.8 s file). Counting adds no measurable time to opening a 30 s file (5.4 to 6.0 ms
  with the decoder, as before) and about 2 ms for 8 MB. The duration reported is within one frame of what
  plays on all 63 files that play (the build before this counting was 0.3 to 1.3 s off on all 4 ADTS files,
  the control).
- **Refused with a message**: AAC above 48 kHz, more than 6 channels or channel configurations other than 1 to
  6 (Windows' decoder does not take them, and channel configuration 12 crashed it, so reelport checks every
  configuration before it reaches the decoder: all 65536 two-octet configurations were tried, 120 reach it),
  AAC object types other than LC (with or without SBR and PS), and MP3 layers I and II and free-format MP3.
- **Without Media Foundation** (the N and KN editions of Windows without the Media Feature Pack), AAC and MP3
  files are refused with "Windows Media Foundation is not available on this PC (Windows N editions need the
  Media Feature Pack), so AAC, MP3 and ALAC sound cannot be played", which `rp_stats` gives as the reason there is no
  sound; the file still opens and a video with such a sound track plays without sound, with no crash.
  Nothing else needs Media Foundation, and it is loaded only when an AAC, MP3 or ALAC track is opened. The
  test-only switch `REELPORT_TEST_NO_MEDIA_FOUNDATION=1` makes reelport act as if it were missing.
- **How the layouts were worked out**: the standards were not at hand, so the layouts were inferred black-box
  from files FFmpeg writes (libmp3lame, libshine, its AAC encoder, its MP3, MP4 and Matroska muxers) and from
  FFmpeg's own reading of them (packet and frame listings, decoded lengths): the MP3 and ADTS frame headers, the
  Xing/Info tag and its LAME extension (with its CRC), the VBRI header, the `esds` box, and FFmpeg's trimming.
  The AudioSpecificConfig fields read are the ones Microsoft's page on its AAC decoder names. Everything is
  checked by decoding against FFmpeg; nothing was taken from any decoder's or muxer's source. The documents that
  would settle it are ISO/IEC 11172-3 and 13818-3 (MP3) and 14496-3 and 14496-1 (AAC and its MP4 boxes), all
  paid; the free descriptions are the LAME project's "Mp3 Info Tag rev 1 specifications" page for the LAME tag
  and the many public descriptions of the MPEG audio frame header.
- **Accuracy** against FFmpeg's own decoders (float output) on 67 test files, pass marks set before the run:
  SNR 60 dB or more and the largest difference 2^-8 of full scale or less.

  | Group | Files | Passed | Worst SNR | Largest difference |
  |---|---|---|---|---|
  | AAC LC, 8 to 48 kHz | 9 | 9 | 135.8 dB | 1.5e-7 |
  | AAC LC, 1 to 6 channels | 7 | 7 | 136.1 dB | 1.2e-7 |
  | AAC LC, 32 to 320 kbit/s | 6 | 6 | 135.8 dB | 1.7e-7 |
  | AAC LC in M4A, MP4, ADTS, Matroska | 5 | 5 | 135.9 dB | 1.2e-7 |
  | MP3 CBR | 7 | 7 | 74.3 dB | 3.1e-5 |
  | MP3 VBR | 5 | 5 | 74.7 dB | 3.1e-5 |
  | MP3 8 to 48 kHz (MPEG-1, 2 and 2.5) | 8 | 8 | 75.1 dB | 3.1e-5 |
  | MP3 mono, stereo, joint stereo | 3 | 3 | 75.0 dB | 3.1e-5 |
  | MP3 with ID3 tags, without Xing, after junk | 3 | 3 | 74.7 dB | 3.1e-5 |
  | MP3 from a second encoder (shine) | 2 | 2 | 76.5 dB | 3.1e-5 |
  | MP3 in MP4 and Matroska | 3 | 3 | 74.7 dB | 3.1e-5 |
  | AAC above 48 kHz and 7.1 (must be refused) | 4 | 4 refused | | |
  | 10 seeks (AAC and MP3) | 10 | 10 | 136 dB (AAC), 75 dB (MP3) | |

  0 failed. Windows' MP3 decoder gives out about 16 bits of resolution, which is why MP3 stops near 75 dB.
  Not judged by the mark: 2 AAC files that use perceptual noise substitution (the decoder makes its own random
  noise there, so SNR is 19.7 to 20.1 dB by design; their band energies agree within a median of 0.06 dB) and
  3 files from Windows' own AAC encoder (48.5 to 50.9 dB, band energies within 0.004 dB). Not tested: HE-AAC v1
  and v2 (no encoder for them here). Controls that must fail do: the output one sample late (63 of 63 files
  fail), the channels swapped (56 of 56) and a wrong encoder delay (57 of 57).
- **Damaged input**: Windows' decoders get only frames reelport has checked; in the 20000 damaged files above,
  none crashed them, and a control that loses each decoder's output buffers on purpose is caught (38.8 MB grown
  against under 8 MB normally).
- **Gaps**: HE-AAC is not tested; the iTunes gapless tag (`iTunSMPB`) is not read (the edit list is); a jump of
  more than 64 MB in an MP3 file without a frame index lands by the Xing table of contents, so it is close but
  not sample-exact; the VBRI header's delay field is not used (FFmpeg does not use it either); Windows' MP3
  decoder does not give out the first 528 samples of a stream, so an MP3 file without a LAME tag starts with
  that much silence; an ADTS file, or an MP3 file without a Xing, Info or VBRI header, longer than 8 MB has an
  estimated duration (0.05 % off in the one measured), and seeking near its end is clamped to that estimate.
- **Wanted downloads** to test more: the ISO/IEC 14496-26 AAC conformance bitstreams (HE-AAC v1 and v2 among
  them), an HE-AAC encoder (FFmpeg built with libfdk_aac), and ISO/IEC 11172-3, 13818-3, 14496-3 and 14496-1.

### ALAC (Apple Lossless) through Windows Media Foundation

reelport reads ALAC itself (the magic cookie, the MP4, QuickTime and Matroska tracks, the edit list, seeking) and
hands each packet to the ALAC decoder that comes with Windows 10 and 11 ("Microsoft ALAC Audio Decoder MFT",
`MSAlacDecoder.dll`, called through IMFTransform like the AAC decoder). Its output is integer PCM and stays
integer all the way to the mixer, so the samples are the ones that were encoded.

| Format | Containers | Read by reelport | Decoded by |
|---|---|---|---|
| ALAC 16, 24 and 32 bits (20 bits passed on, not tested), 1 to 8 channels, 8 to 384 kHz | MP4/M4A (`alac` sample entry and box), QuickTime .mov (the box inside `wave`), Matroska (`A_ALAC`) | the magic cookie, the edit list and the last sample's length, packet times, seeking | Windows' ALAC decoder |

- **Gapless and lossless**: test files made by FFmpeg from known PCM (sines, noise, silence, sweeps, full
  scale; 16 and 24 bits; 8 to 384 kHz; mono to 7.1; 1 sample to 5 minutes long, lengths around the 4096-sample
  packet) decode to exactly the source samples, the count included, in M4A, MOV and Matroska: 83 of 86 files,
  the other 3 being the one file (in three containers) with the packet Windows' decoder drops (below); 92,809,566
  sample values compared in all. 16, 24 and 32-bit stereo files made with Windows' own ALAC encoder (FFmpeg
  writes only 16 and 24 bits) are bit-exact too (6 of 6); its 5.1 files decode the same as FFmpeg decodes them
  (3 of 3), as that encoder takes its input in ALAC's channel order. Controls that must fail do (272 of 272):
  one sample changed, the output one sample late, and the first two channels swapped (a shift or a swap cannot
  show on silence, so those are not counted there).
- **Channel order**: Windows' decoder gives the channels in ALAC's own order (centre first); reelport puts them in
  WAVE order (measured with a different tone on every channel: 3.0, 4.0, 5.0, 5.1, 6.1 and 7.1 as FFmpeg lays
  them out) with the matching channel mask.
- **Seeking** lands on the packet that holds the target (ALAC packets stand alone, so no pre-roll) and the samples
  from the target on are exact: 176 of 176 seeks (11 targets in each of 16 files, M4A, MOV and Matroska, among
  them packet edges, one sample either side, and past the end) start at the packet holding sample
  round(target x rate) and give 0.2 s exactly equal to the source from that sample (a one-sample shift fails
  each one). FFmpeg's own `-ss` gives that same slice in 130 of the 176. In Matroska, whose block times are
  rounded to the millisecond, the packets are put back on their 4096-sample grid (the seek test's control,
  without it, lands in the wrong place).
- **Refused with a message**: CAF files (Apple's Core Audio Format: "CAF (Core Audio Format) files are not
  supported", by name, as its specification is not at hand), a magic cookie that is short or has impossible
  fields (version, depth, channels, packet length, rate), an `alac` box of a version other than 0, and, without
  Media Foundation (Windows N editions without the Media Feature Pack), every ALAC track, with the same message
  as AAC and MP3. Windows' decoder takes every depth, 1 to 8 channels and 8 to 384 kHz (160 of 160 combinations
  tried), so nothing else is refused.
- **Found in Windows' decoder**: it gives no samples for some valid packets. The one found: a packet where a long
  run of the most negative value (-32768, or -2^23 in 24 bits) turns to 0 (FFmpeg decodes it). reelport keeps
  the packets after it in their places and plays silence for that packet (93 ms at 44.1 kHz), and counts it
  (`sound.exe` `bad_frames`). Before this was found, the packets after such a gap were placed one packet early.
- **Damaged files**: 20000 damaged copies of the five ALAC test files (M4A, MOV, Matroska; 16 and 24 bits;
  stereo and 5.1) open, decode, seek and play through Windows' decoder with no crash, no leak and none slower
  than 2 s (8752 played to the end, 11248 refused with a message); Media Foundation's private memory grows
  0.0 MB over 150 AAC, MP3 and ALAC decodes.
- **How the layout was worked out**: Apple's "Magic Cookie" description (which the Matroska codec specification
  cites for `A_ALAC`) was not at hand; the 24-octet layout was read black-box from FFmpeg's files of known depth,
  rate and channels, and the decoder told what it takes (the cookie alone, or after `frma` and `alac` boxes;
  not after the `alac` box's version and flags). Nothing was taken from any decoder's source.
- **Gaps**: 20-bit ALAC is passed to the decoder (which takes it) but not tested, for want of an encoder; a
  channel layout box (`chan`) other than ALAC's default layout for the channel count is passed to the decoder
  but its order is not applied; CAF is refused. Wanted download: Apple's ALACMagicCookieDescription.txt (from
  the macosforge/alac repository, about 10 KB, the description only) and the CAF specification.

### AC-3, E-AC-3 and DTS

reelport decodes these itself, from ETSI TS 102 366 V1.4.1 (AC-3, E-AC-3 in its Annex E, their MP4 boxes in
Annex F) and ETSI TS 102 114 V1.6.1 (DTS Coherent Acoustics, its MP4 boxes in Annex E). Every table is generated
from the standards' text by `tools/ac3_tables.py` and `tools/dts_tables.py`, each one checked as it is read
(sizes, Huffman books prefix-free and complete, block codes against the standard's rule). No other decoder's
source was read; FFmpeg was used only as a program, to make test files and to compare against.

| Format | Files and containers | Decoded |
|---|---|---|
| AC-3 | .ac3 (big- or little-endian), MP4 (`ac-3`, `dac3`), Matroska (`A_AC3`) | every channel mode (1+1 to 3/2) with LFE, 32, 44.1 and 48 kHz, 32 to 640 kbit/s, coupling with phase flags, rematrixing, block switching, dither, dynamic range (`dynrng`) and dialogue normalization, CRC-checked |
| E-AC-3 | .eac3/.ec3, MP4 (`ec-3`, `dec3`), Matroska (`A_EAC3`) | independent substream 0 with its dependent substreams (up to 7.1 by `chanmap`), frames of 1, 2, 3 or 6 blocks, AHT, spectral extension, enhanced coupling, the frame exponent strategies, mixing and informational metadata read past; other programmes skipped |
| DTS | .dts (16-bit and 14-bit forms, either byte order), MP4 (`dtsc`, `dtsh`, `dtsl`, `dtse`; `mp4a` with object types 0xA9 to 0xAC), Matroska (`A_DTS`) | the core: 1 to 5 channels and LFE (AMODE 0 to 9), 8 to 48 kHz, every core bit rate, Huffman, block and plain codes, transients, joint intensity, sum/difference, both synthesis filters, LFE interpolation, dynamic range and dialogue normalization; XCh, X96, XXCH and DTS-HD extension substreams are skipped, so the core of a DTS-HD stream plays |

- **Output**: the stream's own layout in WAVE order (an E-AC-3 dependent substream's Lrs/Rrs are back left and
  right, Lc/Rc front left and right of centre). A device with six speakers or fewer gets substream 0 alone
  (E.2.8.2); a stereo or mono device gets AC-3's Lo/Ro downmix of clause 6.8 with the stream's centre and
  surround levels (the LFE added at E-AC-3's `lfemixlevcod` when the stream gives one), normalized so it cannot
  clip. Other DTS layouts go through the player's mixer.
- **Damage**: an AC-3 or E-AC-3 frame whose CRC fails (crc1, crc2) or that cannot be parsed is concealed (the
  last good block repeated and halved each block) and counted; a DTS frame without its DSYNC words, or with
  impossible side information, is replaced by silence and counted (the DTS core carries no checksum over its
  audio).
- **Duration and seeking** in the raw files: the frames are indexed at open for the first 8 MB (about 2.5 minutes
  of 448 kbit/s AC-3, 43 s of 1536 kbit/s DTS), past that the duration is estimated from the average frame size;
  a seek decodes from one frame before the target, so the transform's overlap is right at the target.
- **Refused with a message**: DTS that uses ADPCM prediction or high-frequency vector quantization (their code
  books, D.10.1 and D.10.2, are not printed in TS 102 114: such a stream is refused at open, or decoding stops
  at the first frame that needs them), DTS-HD without a core, DTS AMODE 10 and above, E-AC-3 at half sample
  rates (`fscod` 3, reserved in this version), and AC-3 or DTS carried in a WAV file (the S/PDIF form).
- **Errors in the standards' tables, as printed**, found while generating them: Table D65 of TS 102 114 lacks
  the codes of levels 31, -31, 32 and -32 (a code in their place is treated as damage), Table D129 prints level
  37 twice (the second is -37), and Table V.7 prints 47 for 147. The DTS synthesis filter's output scale is not
  stated (clause C.3.6): 2^7.5 makes a decoded file as loud as its source (measured 2^7.499).
- **Accuracy** against FFmpeg 9.0.1's ac3, eac3 and dca decoders, both with dynamic range control off, on 74
  files made with FFmpeg's ac3, eac3 and dca encoders (pass marks set before the run: SNR 90 dB or more, the
  largest difference 2^-14 of full scale or less, the same length). FFmpeg's AC-3 and E-AC-3 encoders turn dither
  on, and each decoder draws its own random dither, so the judged files are copies with dither turned off
  (`sound undither`, CRCs remade); the files as made agree to 14.6 to 69.0 dB, the dither's level.

  | Group | Files | Passed | Worst SNR | Largest difference |
  |---|---|---|---|---|
  | AC-3, 10 channel modes with and without LFE | 10 | 10 | 100.7 dB | 1.3e-5 |
  | AC-3 at 44.1 and 32 kHz | 4 | 4 | 100.9 dB | 1.2e-5 |
  | AC-3 32 to 640 kbit/s | 5 | 5 | 101.8 dB | 8.8e-6 |
  | AC-3 coupling off and on | 4 | 4 | 102.2 dB | 1.4e-5 |
  | AC-3 dialogue normalization -21 dB | 1 | 1 | 100.7 dB | 1.2e-5 |
  | E-AC-3, 6 channel modes | 6 | 6 | 101.1 dB | 1.2e-5 |
  | E-AC-3 at 44.1 and 32 kHz, 48 to 1024 kbit/s, coupling off and on | 7 | 7 | 102.6 dB | 1.2e-5 |
  | E-AC-3 7.1 with a dependent substream (rear and wide) | 2 | 2 | 103.1 dB | 1.2e-5 |
  | DTS, 1 to 5.1 channels | 5 | 5 | 114.2 dB | 2.0e-6 |
  | DTS at 8 to 44.1 kHz | 8 | 8 | 112.8 dB | 2.1e-6 |
  | DTS 384 to 1536 kbit/s | 2 | 2 | 113.3 dB | 1.9e-6 |
  | AC-3, E-AC-3 and DTS in MP4, Matroska and .mka | 9 | 9 | 100.7 dB | 1.2e-5 |
  | AC-3 little-endian; DTS 16-bit little-endian, 14-bit either order | 7 | 7 | 103.9 dB | 1.2e-5 |
  | DTS with DTS-HD extension substreams after each frame | 2 | 2 | 114.2 dB (identical to the core alone) | 2.0e-6 |
  | DTS with ADPCM, AC-3 in a WAV file (must be refused) | 2 | 2 refused | | |

  0 failed; 1 not tested (FFmpeg's DTS encoder does not make mono at 128 kbit/s). The 7.1 programmes are made
  from two FFmpeg streams (`sound eac3dep`: the second made a dependent substream) and each channel is compared
  with FFmpeg's decoding of the substream it comes from; FFmpeg's own decoding of the whole programme agrees on 6
  of the 8 channels and gives out silence and a copy of the back left channel for the other two. Durations: all
  72 files report a duration within one frame of what plays (worst 0.7 ms). Seeks: 6 of 6 (raw, MP4 and
  Matroska) match FFmpeg at the target, 104.2 dB or better. The stereo downmix equals clause 6.8 applied to the
  5.1 output within 3.6e-8 (FFmpeg's own downmix of the same file: 71.3 dB). A file with dialogue normalization
  at -21 dB plays 10.00 dB quieter than with it off. Controls that must fail do: the output one sample late (72
  of 72), two channels swapped (68 of 68), a broken exponent step (37 of 37), coupling coordinates broken (20 of
  20 files that use coupling), the wrong DTS synthesis filter (15 of 15), and one flipped bit in a frame is
  caught by the CRC (37 of 37).
- **Speed** (one core, 30 s of 5.1 at 48 kHz, taking turns with FFmpeg -threads 1, medians of 5): AC-3 448
  kbit/s 327 times real time (FFmpeg 711), E-AC-3 448 kbit/s 335 (FFmpeg 711), DTS 1536 kbit/s 223 (FFmpeg 325).
- **Not checked against another decoder**, because no encoder here writes them: E-AC-3 spectral extension,
  enhanced coupling, AHT and frames of 1, 2 or 3 blocks (FFmpeg's E-AC-3 encoder writes 6-block frames without
  them), and DTS joint intensity, sum/difference, transients, Huffman-coded scale factors and dynamic range
  coefficients (FFmpeg's DTS encoder uses none of them). They are decoded as the standards say, and tested
  only by the damaged-file loop (no crash).
- **Gaps**: DTS ADPCM and high-frequency VQ (refused, above); DTS termination frames with a partial subsubframe;
  DTS's embedded downmix coefficients are not used (the player's mixer folds DTS down); E-AC-3 substreams of
  other programmes are skipped; only DTS-HD's core plays (no XLL, XBR, X96 or LBR).
- **Wanted downloads** to test more: the D.10.1 and D.10.2 code books (in an earlier edition of ETSI TS 102 114,
  such as V1.2.1, or from DTS); E-AC-3 streams with spectral extension, AHT, enhanced coupling and short frames
  (Dolby's or ATSC's test streams); DTS streams with XCh and with DTS-HD from a disc or DTS's test set.

### Measured (M6: sound files against VLC 3.0.24)

Host A (PyInstaller + PySide6) launched with the file, against VLC 3.0.24 with its own settings, taking turns, 3
runs each; what reaches the speakers is read by WASAPI loopback capture (medians):

| File | Launch to sound | CPU (one core) | Private memory | Seek to sound |
|---|---|---|---|---|
| FLAC 44.1 kHz | 163 ms (VLC 377) | 0.9 % (VLC 2.3) | 20.3 MB (VLC 19.2) | 18 ms (VLC 24) |
| Vorbis in Ogg 44.1 kHz | 172 ms (VLC 368) | 0.9 % (VLC 1.4) | 20.5 MB (VLC 19.1) | 19 ms (VLC: no sound, it stops) |
| WAV 16-bit 44.1 kHz | 154 ms (VLC 337) | 0.8 % (VLC 1.6) | 20.2 MB (VLC 20.8) | 18 ms (VLC 20) |
| Opus in Ogg 48 kHz, 128 kbit/s | 159 ms (VLC 331) | 0.9 % (VLC 1.5) | 20.3 MB (VLC 19.3) | 21 ms (VLC 611) |
| Opus in WebM 48 kHz, 128 kbit/s | 163 ms (VLC 335) | 1.0 % (VLC 2.5) | 20.2 MB (VLC 19.2) | 28 ms (VLC 30) |
| AAC-LC in M4A 44.1 kHz, 160 kbit/s | 148 ms (VLC 351) | 0.9 % (VLC 1.4) | 21.1 MB (VLC 19.0) | 18 ms (VLC 37) |
| MP3 CBR 44.1 kHz, 192 kbit/s | 151 ms (VLC 371) | 0.9 % (VLC 1.9) | 20.4 MB (VLC 19.2) | 18 ms (VLC 57) |
| MP3 VBR 44.1 kHz (LAME -q:a 2) | 162 ms (VLC 385) | 0.9 % (VLC 1.3) | 20.2 MB (VLC 19.0) | 17 ms (VLC 241) |
| AAC-LC in ADTS 44.1 kHz, 160 kbit/s | 183 ms (VLC 344) | 0.9 % (VLC 1.4) | 21.0 MB (VLC 19.0) | 41 ms (VLC 857) |
| AC-3 5.1 48 kHz, 448 kbit/s (.ac3) | 154 ms (VLC 336) | 0.7 % (VLC 2.1) | 20.0 MB (VLC 19.9) | 24 ms (VLC 38) |
| AC-3 5.1 48 kHz, 448 kbit/s in Matroska | 157 ms (VLC 337) | 0.7 % (VLC 2.0) | 20.1 MB (VLC 20.0) | 23 ms (VLC 22) |
| E-AC-3 5.1 48 kHz, 448 kbit/s in MP4 | 150 ms (VLC 335) | 0.7 % (VLC 1.4) | 20.2 MB (VLC 19.8) | 18 ms (VLC 64) |
| DTS 5.1 48 kHz, 1536 kbit/s (.dts) | 196 ms (VLC 343) | 0.9 % (VLC 2.3) | 20.5 MB (VLC 21.3) | 28 ms (VLC 30) |
| ALAC 16-bit 44.1 kHz stereo in M4A | 138 ms (VLC 408) | 0.8 % (VLC 0.9) | 20.7 MB (VLC 19.1) | 16 ms (VLC 82) |
| ALAC 24-bit 96 kHz stereo in M4A | 136 ms (VLC 312) | 1.2 % (VLC 1.4) | 20.9 MB (VLC 21.2) | 18 ms (VLC 64) |
| ALAC 16-bit 48 kHz 5.1 in M4A | 136 ms (VLC 314) | 0.7 % (VLC 1.1) | 21.0 MB (VLC 19.5) | 18 ms (VLC 58) |

Memory is a tie within 1.4 MB (reelport's figure is the whole host process, Python and Qt included). The Opus rows
were measured the same way later (M6 stage 5, same controls, all passing); a seek in Opus decodes from 80 ms
before the target, which is most of the WebM seek's time; reelport decodes these files at 185 to 193 times real
time on one core. VLC 3.0.24
stops playing after a seek in these Ogg Vorbis files. A/V sync (a white frame and a click every second, the screen
read at 168 times a second): sound 6 to 9 ms ahead of the picture with a spread of 3 to 6 ms (VLC: 12 to 14 ms
behind, spread 3 to 15 ms).

The AAC and MP3 rows (M6 stage 6, same method and controls, all 6 passing) are decoded by Windows Media
Foundation's decoders; reelport's memory there is 1.2 to 2.1 MB above VLC's. The ADTS file starts with the
encoder's 1024 samples of priming (23 ms), which ADTS has no field to take off (FFmpeg plays them too), so its
tone is heard 23 ms later after the start and after every seek; beyond that its seek time is the
same as the M4A file's and its start 12 ms longer. A first run of this scorecard found ADTS seeks taking 634 ms: the duration had been
estimated from the first frame's size (8.4 s for a 30 s file) and the player held seeks to it; frames are now
counted at open (see Duration above).

The AC-3, E-AC-3 and DTS rows (M6 stage 7, same method and controls, all 6 passing) are played by reelport's own
decoders; reelport uses a third to a half of VLC's CPU on each, memory is within 0.8 MB of VLC's, and the
Matroska and DTS seeks are a tie (within 2 ms). The DTS file starts 40 to 45 ms later than the AC-3 files (not
looked into yet).

The ALAC rows (M6 stage 10, same method, 6 of 6 controls passing, on an idle PC: the busy-loop control read
99.5 % of a core just before the run) are decoded by Windows Media Foundation's ALAC decoder. reelport wins the
start (by 176 to 270 ms) and the seek (by 39 to 66 ms) on all three files; CPU is a win on the 5.1 file and a
tie on the stereo ones (0.1 and 0.2 points lower); memory is a tie, 1.5 to 1.6 MB above VLC's on two files and
0.3 MB below on the third.

## Speed and equalizer

- **Speed** from 0.25x to 4x in steps of 0.05 with the pitch kept, by reelport's own time stretch. Frames of two
  21.3 ms hops are overlapped and added under Hann windows. Most frames come from a phase vocoder: a spectrum over
  a 170 ms window (shorter, down to the frame, when an onset is near), each peak's frequency from how far its
  phase moved since the last frame, and the bins around a peak turned with it (identity phase locking, Laroche
  and Dolson 1999), one turn per peak for all channels so the stereo image holds. Unlike splicing (WSOLA, which
  stage 8 used and VLC uses), this keeps every tone of a mix in pitch, not only the loudest. A frame that would
  cut through an onset is copied whole from the input instead (WSOLA's search for the best join, 10 ms on a 4:1
  decimated copy refined at full rate), placed so the onset is heard at its time, so each onset is laid down once
  at full strength instead of doubled or smeared. The output ends where the input does: its length is the
  input's over the speed, to within a frame. The speed can be changed while playing without a gap or a click; at
  exactly 1x the sound is passed through untouched. The
  picture follows the sound clock, which follows the stretched sound: at 4x a 30 fps film has frames dropped
  (599 media frames in 5 s: 424 shown, 175 dropped, all counted in `rp_stats`), at 0.25x each frame stays on
  screen for its time (37 of 37 shown). A picture the decoder could not deliver in time is counted as held.
- **Equalizer**: 10 bands at VLC's centres (60, 170, 310, 600 Hz, 1, 3, 6, 12, 14, 16 kHz), a preamp and 14
  named presets, from peaking filters after the RBJ Audio EQ Cookbook's equations, in 64-bit floats. The filter
  gains are solved so that the whole cascade is on target at every band centre (the bands' overlap is taken
  into account), between the centres it ripples (all bands +6 dB: 4.5 to 6.1 dB). Changes glide over 30 ms.
  A limiter at -0.01 dBFS (instant attack, smooth release) keeps boosts and volumes above 1 from clipping.

### Measured (M6 stage 8b: against VLC 3.0.24)

reelport's sound pipeline (the decoder, mixer, resampler, stretcher, equalizer and limiter code the sound thread
runs, through `dsp.exe`) against VLC 3.0.24 through its command line (`--rate`, `--audio-filter=equalizer`)
writing what it would play to a file, on test signals at 48 kHz stereo
(`benchmarks/scorecard/m6dsp.py` in ConvertAll; marks set before measuring). Judged at 0.5x, 1.5x and 2x:

| Speed | Pitch, 440 Hz / 1 kHz | Worst tone of a mix | Length error | Clicks (of 22) | Onset smear | Spectral distance | End |
|---|---|---|---|---|---|---|---|
| 0.25x (reported) | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.00 cents (VLC 16.61) | +0.001 % (VLC +0.001) | 22 (VLC 22, all doubled) | 0.0 ms (VLC 0.13) | 1.49 dB (VLC 4.49) | +0 frames (VLC -8180) |
| 0.5x | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.00 cents (VLC 19.76) | -0.003 % (VLC -0.002) | 22 (VLC 22, all doubled) | 0.0 ms (VLC 0.13) | 1.50 dB (VLC 4.45) | +0 (VLC -3380) |
| 1.5x | 0.00 / 0.00 cents (VLC -0.05 / 0.00) | 0.09 cents (VLC 20.36) | -0.009 % (VLC -0.101) | 22 (VLC 21) | 0.0 ms (VLC 0.13) | 1.61 dB (VLC 4.20) | +0 (VLC -1140) |
| 2x | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.00 cents (VLC 18.07) | +0.003 % (VLC -0.370) | 22 (VLC 13) | 0.0 ms (VLC 0.13) | 1.76 dB (VLC 4.81) | +0 (VLC -500) |
| 4x (reported) | 0.00 / 0.00 cents (VLC 0.00 / 0.00) | 0.01 cents (VLC 9.80) | +0.026 % (VLC -9.56) | 22 (VLC 4) | 0.0 ms (VLC 0.10) | 1.89 dB (VLC 4.83) | +0 (VLC +460) |

The mixes are 220 + 1000 + 3000 Hz, 110 + 2000 Hz and a chord of 131, 165, 196, 262 and 330 Hz; the table gives
the worst tone over all three (VLC's splicing keeps the loudest tone and lets the others drift by up to 20
cents; stage 8's did the same, up to 22 cents). Pitch is within 1 cent and the length within 0.01 % at every
judged speed, every click is found once at every speed (4x included; stage 8 kept 16), the onset smear is 0 ms,
and the spectral distance (a 3-note chord against its ideal synthesis at the new length) is 1.50 to 1.76 dB
against a mark of 2.0 dB (stage 8: 2.31 to 2.83; VLC 4.20 to 4.81). The output ends within a frame of the
input's length over the speed (stage 8 left 480 to 800 frames of its last fade after the end). A speed change
every 0.5 s (1, 1.5, 0.75, 2, 1x) leaves no gap and no click (energy above 3 kHz at -73.1 dB, mark -60; stage 8
-129.7). Controls that must fail do: plain resampling moves every tone of every mix by 1200 log2(speed) cents and
scores 10.5 to 19.5 dB, the stretcher 1 % off the speed misses the length by 0.99 to 1.00 %, the onset rule off
doubles 20 of 22 clicks at 0.5x, a stretcher restarted at each speed change clicks (-5.8 dB), and the stretcher
run to whole hops at the end (stage 8's way, a unit test) misses the length at 76 of 76 speeds.

The equalizer, measured with stepped sines at the 10 centres for all 14 presets, each band alone at +12 and -12
dB and alternating +-12 dB (35 cases): within 0.001 dB of the target everywhere (VLC, with the same gains: off
by 0.04 to 20.9 dB, since its bands overlap and are not compensated). One band set 1 dB wrong is caught (1.0 dB).
Pink noise and a full-scale sweep through the bass, rock and loudness presets: 0 samples above full scale (peak
-0.01 dBFS), where the limiter turned off gives 89231 to 106217 and VLC 108616 to 143610 (peaks +7.4 to +9.2
dBFS). Switching presets and turning the equalizer on and off while a tone plays: energy above 3 kHz at -72.3 dB
below the tone (an instant switch with the filters reset: -13.3 dB). VLC's preamp has its unity at 12 dB (flat
bands with preamp 0 come out 12.04 dB down), so reelport's preamp p was given to VLC as p + 12.

CPU: offline, on one thread, the pipeline runs at 127 times real time stretching to 2x, 131 at 0.5x, 619 with the
rock preset and 108 with both (stage 8's splicing: 475, 558, 633 and 289; the vocoder costs about 4 times as
much per hop). Playing a FLAC file in real time (whole process, % of one core, 4 turns each, taking turns): 0.15
% at 1x (VLC 2.37), 0.84 % at 2x (VLC 3.72), 0.28 % with the rock preset (VLC 2.38) and 0.96 % at 2x with it
(VLC 3.70); a 1080p30 H.264 file at 2x: 3.9 % (VLC 9.1), 641 to 642 frames shown and 1 dropped in each turn
(stage 8: 3.3 %, none dropped; stage 9a: none dropped, see below). VLC's
figures include its Qt interface; reelport's are a Python process playing through the package, with no window
for the sound file.

### Stage 9a: no dropped pictures at any speed, the clock on time at 0.25x

H.264 1080p30 played through the Python package (hidden window, 11 s, fresh process each run), 4 turns per speed
taking turns with the stage 8b library (frames shown / dropped in each turn):

| Speed | 0.25x | 0.5x | 1x | 1.5x | 2x | 4x |
|---|---|---|---|---|---|---|
| Stage 8b | 81 / 0 | 162 / 0 | 322 / 0 | 483 / 0 | 636 to 644 / 1 | 819 to 880 / 406 to 467 |
| Now | 81 / 0 | 161 to 162 / 0 | 322 to 323 / 0 | 483 to 485 / 0 | 644 to 645 / 0 | 1287 to 1289 / 0 |

Three causes were fixed: the first block of sound after a start counted as an onset, so the first hop played at
1x and the next at 3x (the clock jumped and a picture was passed at 2x); the render loop's waits were in media
time, so at 4x it slept four times too long; and when a wait for the vertical blank overran by a refresh, two
pictures were due at once and only the newer one was shown (one that is less than a frame late is now shown and
the next follows at the next refresh). Test flags bring each back (`TEST_START_ONSET`, `TEST_MEDIA_PACING`,
`TEST_SHOW_NEWEST`, with `TEST_LATE_WAKE` to make the overrun happen on cue): all three together drop the stage
8b picture at 2x again in 4 of 4 turns, and the old waits drop 66 to 89 pictures at 4x.

What is heard against what the sound clock reads, on the click signal (median / worst): 0.25x +0.04 / -0.52 ms
(stage 8b: -14.33 / -24.54), 0.5x +0.09 / -0.60 (+0.02 / -3.98), 1.5x to 4x unchanged (within 0.62 ms). The
stretcher's frames on the nominal time line put its drift back to 0 at once instead of 0.9 of a hop at a time;
`dsp.exe --old-clock` (the stage 8b accounting) gives -14.33 / -24.54 again.

## AVI

The AVI reader is written from Microsoft's AVI RIFF File Reference (AVIMAINHEADER, AVISTREAMHEADER, AVIOLDINDEX,
AVISUPERINDEX, AVISTDINDEX, BITMAPINFOHEADER, WAVEFORMATEX and WAVEFORMATEXTENSIBLE, MPEGLAYER3WAVEFORMAT). It
reads classic AVI (one RIFF list, the `idx1` index, offsets from the `movi` list or from the file's start) and
OpenDML (the `AVIX` lists after the first, each stream's `indx` super index with its standard or field index
chunks, the `dmlh` frame count), so files over 1 GB and over 4 GB play and seek.

- **Video**: H.264 (`H264`, `X264`, `AVC1` and the other common codes), Annex B byte streams or length-prefixed,
  decoded on the graphics card. AVI keeps only decoding times, so the presentation times are worked out from
  each picture's order count from the last IDR picture (B-frames and packed streams play in the right order).
  The picture rate is the stream's time scale times the commonest step between chunks that hold a picture, so
  a file whose time scale is finer than its pictures (FFmpeg writes 1/600 s when it copies video out of an MP4,
  with empty chunks in between) plays at 30 pictures a second, not 600: 229 to 233 shown and 0 dropped in 8 s
  on four such files, 3 runs each (before: 85 to 114 shown, 104 to 127 dropped). Pictures with B-frames show as
  late as the stream reorders (its SPS says how many pictures), where FFmpeg places them, and a stream's
  `dwStart` places its sound as well as its video.
  MPEG-4 Part 2 (DivX, Xvid and the like) is recognised and named, and refused with a message: its decoder comes
  with milestone M12. Other video codecs are named in the message.
- **Sound**: PCM (8 to 32 bits, floats, WAVEFORMATEXTENSIBLE with its channel mask), MP3 (CBR and VBR, the
  `nBlockAlign` 1152 convention for VBR, chunks that do not follow the frames), AC-3, DTS, and AAC raw (one
  access unit a chunk, the AudioSpecificConfig from the format's extra data) or in ADTS frames. Every sound
  stream is a track, named from its `strn` chunk; `rp_select_track` switches between them.
- **Indexes**: a file without `idx1`, or with one cut short, is read by walking the `movi` lists (into `rec `
  lists, past damaged chunk headers), and `rp_media_json` says so in its `note` ("no index: rebuilt by scanning
  the movi list (308 chunks)"). Entries listed out of file order are put back in order, an index that points at
  the wrong places is not used, and every chunk read is checked against the stream and size its header gives.
- **Seeking** lands on the last keyframe at or before the target (from the index's keyframe flags, or from the
  data itself when the index was rebuilt); the duration comes from the stream headers and the chunk counts.
- **Damaged files**: the headers' sizes, counts and rates are checked before anything is allocated by them (a
  header list over 16 MB, more than 64 streams or 4 million chunks, a format over 1 MB or index chunks over
  256 MB are refused). 20000 damaged copies of 12 test files went through the reader, the video packets and the
  sound decoders: 0 crashes, at most 2.3 MB held by any one case.

### Checked against FFmpeg

On 20 small files made with FFmpeg and from the reference (H.264 with B-frames and each sound codec, two named
sound tracks, no index, a cut or half index, two index entries swapped, OpenDML with standard and with field
indexes, MPEG-4 Part 2) and two OpenDML files of 1.2 GB (2 RIFF lists) and 4.4 GB (5 RIFF lists):

- Video: 3040 of 3040 frames of the small files and 700 of 700 checked in the big ones (from the start and past
  every RIFF list boundary) are bit-exact with FFmpeg's, in FFmpeg's order; packet counts and keyframe flags are
  FFmpeg's on every file (12000 and 21600 packets in the big ones); 264 seeks land on the right keyframe.
- Sound: PCM is bit-exact on 12 of 12 tracks (and in 9 windows across the RIFF boundaries of the big files);
  AAC (raw and ADTS) 136.1 dB SNR, MP3 81.5 to 82.1 dB (max 3.1e-5), AC-3 5.1 109.6 dB with dither off, DTS
  118.7 dB, each identical to reelport decoding the stream FFmpeg copies out.
- Durations are within one video frame of FFmpeg's on every file; the index variants give the same packets and
  sound as the whole file.
- FFmpeg puts the first picture of these files at 66.7 ms (it adds the reorder delay); reelport puts it at 0,
  the IDR picture's own time, with the sound starting at 0 in both.

## MPEG transport streams and program streams

The MPEG reader is written from ITU-T H.222.0 (08/2023). It reads:

- **Transport streams** (.ts, .mts, .m2ts): 188-octet packets and the 192-octet M2TS form (told apart by the
  spacing of the sync bytes; the 4 leading octets are skipped), the PAT and every PMT (sections checked by their
  CRC_32), PES packets put back together per PID, the PCR and the PTS and DTS with their 33-bit wrap (a file whose
  time stamps pass 2^33, 26.5 hours, plays and seeks across it). The first program plays; the others are listed in
  the media info as tracks named "program N". Stream types: H.264 (0x1B), HEVC (0x24), AAC in ADTS (0x0F),
  MPEG audio (0x03, 0x04), and AC-3, E-AC-3 and DTS as broadcasters and FFmpeg mark them (0x81, 0x87, 0x82, or
  0x06 with a registration or AC-3/E-AC-3 descriptor); the codec is checked against the data when the file opens.
- **Program streams** (.mpg, .mpeg, .vob): pack headers, the system header, the program stream map when there is
  one, PES packets by stream_id, and private stream 1 sub-streams by their number: AC-3 (0x80 to 0x87), DTS
  (0x88 to 0x8F) and DVD LPCM (0xA0 to 0xA7; 16 and 24 bits, up to 8 channels, 48 and 96 kHz).
- **Video**: H.264 and HEVC Annex B streams, cut into access units by the standards' own rules and decoded on the
  graphics card. Pictures whose PES packet carries no PTS are placed by their picture order, and an HEVC keyframe
  without one after its leading pictures. **Seeking** has no index to use: it bisects the file on the time stamps
  and lands on the last keyframe at or before the target (the video's own keyframe test: an IDR picture, an HEVC
  IRAP picture). The duration is the program's last time stamp less its first, plus a picture.
- **Refused with a message**: MPEG-2 video and MPEG-4 Part 2 (their decoders come with milestone M12), MPEG audio
  layers I and II (MP2: reelport decodes layer III only), AAC in LATM (stream type 0x11: LATM is defined in
  ISO/IEC 14496-3, which reelport is not written from), LPCM in a transport stream (its header is not in
  H.222.0), 20-bit LPCM, and MPEG-1 system streams (H.222.0 names ISO/IEC 11172-1 but does not give its syntax).
  The rest of the file still plays when one stream is refused.
- **Damaged files**: junk before the first packet is skipped, a lost sync is found again, continuity counter gaps,
  packets flagged with a transport error, PES packets cut short and a file that ends inside a packet are counted,
  and `rp_media_json`'s `note` says what was found ("damage found: 38 continuity counter gaps (packets lost);
  damaged pictures and sound frames are skipped (the video to the next keyframe)"). A damaged picture is never
  handed to the decoder: the video waits for the next keyframe (and an HEVC CRA picture's RASL pictures are left
  out). A program stream's packet followed by junk is taken as cut into.
- **DVD LPCM** keeps 24 bits in units of four sample values (the high 16 bits of each, then the low 8). FFmpeg's
  24-bit packets do not hold whole units (2010 octets each for stereo, 1998 for 5.1); after a seek or a loss the
  unit boundary is found again from the samples (where the high words change least from one sample to the next),
  and with the packet starting on a sample that also settles which channel comes first. Until that is clear
  (silence) the samples are left out. FFmpeg's LPCM time stamps run off its samples (stereo 24 bits: a 336-sample
  step for packets of 335 samples), so LPCM plays its samples one after another and only a seek or a loss is
  placed by the time stamp, as FFmpeg does.
- 20000 damaged copies of 15 test files went through the reader, the video access units and the sound decoders:
  0 crashes, at most 6.9 MB held by any one (the cap is 256 MB a case).

### Checked against FFmpeg

On 55 files made with FFmpeg (TS, M2TS and VOB with H.264 and HEVC at 30 and 60 pictures a second and each
sound codec, two programs, time stamps that wrap, and damaged copies):

- Video: 12000 of 12000 access units of the 36 undamaged files are FFmpeg's, octet for octet after the same
  Annex B to length conversion, with the same sizes, keyframe flags and times (within 0.001 ms); 13360 of 13360
  pictures decoded from the start and from 3.4 and 6.6 s are bit-exact; 680 of 680 seeks land on FFmpeg's
  keyframe at or before the target; every duration is within one picture of ffprobe's.
- Sound: AAC, MP3, AC-3, E-AC-3 and DTS (27 streams): the elementary stream is FFmpeg's `-c copy` octet for
  octet and reelport's decoding of the file is identical to its decoding of that copy. DVD LPCM (6 streams, 16
  and 24 bits, stereo and 5.1): bit-exact, 9.6 million sample values. After 66 seeks into the sound (to 2.5
  and 6.1 s) the second decoded is the same as that stretch of a decode from the start: exact for LPCM, AAC,
  DTS and MP3, within 1e-5 for AC-3 and E-AC-3 (their dither). LPCM starts 16 to 484 samples before the
  target (FFmpeg's time stamps run ahead of its LPCM samples) and MP3 528 before (as it does in a plain .mp3).
- Damaged copies (18: cut short, packets removed, counters changed, transport errors, junk, octets taken out of a
  program stream): every one of the 2641 access units and 8569 sound frames played is the undamaged file's own
  (none of FFmpeg's damaged data reaches the decoder), the 3238 pictures decoded are bit-exact with FFmpeg's
  decoding of the undamaged file, every seek lands on a keyframe, and the note says what was found.
- FFmpeg gives a PES packet's PTS to the access unit whose start code it finishes even when that unit's first
  octet (its zero_byte) is in the packet before; H.222.0 counts an access unit from its first octet, so reelport
  gives it to the next unit, as the standard says (1 picture of 13360, which reelport shows on its own time).

## FLV

The FLV reader is written from the FLV specification 10.1 (Annex E, the FLV file format) and Enhanced RTMP v1
(its FourCC video tags). It reads:

- **The file**: the header (its DataOffset checked against where the first tag really is), the tags with their
  back-pointers, the 24-bit time with its extended octet, and the script data (AMF0: numbers, booleans, strings,
  objects, ECMA and strict arrays, dates, long strings, nested at most 32 deep). `onMetaData` gives the duration,
  the picture size and rate and the strings that become the media info's tags. Times are counted from the first
  sound or picture shown (see Times), so a live recording that starts at 2 minutes plays from 0.
- **Video**: H.264 (CodecID 7: the AVCDecoderConfigurationRecord, then NAL units with their composition time, so
  B-frames show in the right order), and by Enhanced RTMP FourCC HEVC (`hvc1`), AV1 (`av01`) and VP9 (`vp09`),
  all decoded on the graphics card. A colorInfo metadata tag is skipped.
- **Sound**: AAC (its AudioSpecificConfig, then raw frames) and MP3 (SoundFormat 2 and 14), decoded through
  Windows Media Foundation as in MP4, and linear PCM (SoundFormat 0 and 3, 8 and 16 bits, mono and stereo). A
  file with sound and no video plays as a sound file.
- **Seeking** lands on the last keyframe at or before the target. The `keyframes` object some writers put in
  `onMetaData` (its `times` and `filepositions`; not part of the specification) is used only when it holds up:
  arrays of the same length, times not going back, positions inside the file, and its first, middle and last
  entries pointing at keyframes of their times (FFmpeg points an HEVC or VP9 entry at the colorInfo tag just before
  the keyframe, which counts). Without one, or when it does not match, the file is bisected on the tag times and
  read on to the keyframe. The duration comes from the last tags' times (a cut or live file plays what is there).
- **F4V** files are MP4 files (`ftyp` brand `f4v `) and play through the MP4 reader.
- **Refused with a message**: Sorenson H.263, Screen Video and Screen Video 2, On2 VP6 and VP6 with alpha, an
  Enhanced RTMP FourCC reelport does not decode (`avc3` included), ADPCM, Nellymoser (8 and 16 kHz), G.711 A-law
  and mu-law, Speex, device-specific sound, SoundFormat 9 (reserved in 10.1; FourCC sound came after Enhanced
  RTMP v1), encrypted files (Annex F). When one track is refused the other still plays.
- **Damaged files**: a tag whose header does not hold up is skipped and the chain of tags found again (the next
  place where a tag header, its back-pointer and the tag after it agree); a wrong back-pointer is passed over when
  a valid tag follows; a wrong DataSize is put right from the next tag's back-pointer; a file that ends inside a
  tag plays up to it. A whole tag taken out leaves a valid file, so for H.264 the frame numbers are followed
  (7.4.3): a missing reference picture is found by the gap. After any of these the video waits for the next
  keyframe, and `rp_media_json`'s `note` says what was found ("2 wrong back-pointers (the tags kept), the file
  ends 590 octets into a tag (cut short)"). Every size read from the file is checked before anything is
  allocated by it (script data over 4 MB is left out, a resynchronisation looks at most 32 MB ahead).
- **Not done yet**: a sequence header that changes inside the file is counted, not applied (the first one stays);
  time stamps written without the extended octet that wrap at 2^24 ms (4.7 hours) are not followed across the
  wrap; Enhanced RTMP's later versions (FourCC sound, several tracks) are not read.

### Checked against FFmpeg

On 41 files made with FFmpeg (H.264 with and without B-frames at 24000/1001, 25, 30000/1001, 30 and 60 pictures a
second, HEVC, AV1 and VP9 by FourCC, AAC, MP3 and PCM sound, files with and without the keyframes index, a live
recording that starts at 123.456 s with no metadata and is cut short, sound-only files, 11 refused codecs, an F4V
and 12 damaged copies):

- Video: 4289 of 4289 frames of the 14 undamaged files are FFmpeg's, octet for octet, with the same sizes,
  keyframe flags and times (FFmpeg also hands out the part of the last frame of the cut file that is there,
  which reelport leaves out). In each file a packet left out and an octet changed are both caught. 5149 of 5149
  pictures decoded from the start and from 3.4 and 6.6 s are bit-exact; 277 of 277 seeks land on FFmpeg's
  keyframe at or before the target (the next keyframe, the control, is wrong in every file); every duration is
  within one picture of ffprobe's (33 ms for a sound-only file).
- Sound: 17 streams. The sound data is FFmpeg's `-c copy` octet for octet with the same times, and reelport's
  decoding of the FLV file is identical to its decoding of that copy. PCM (8 and 16 bits) is bit-exact; AAC
  136.1 dB SNR against FFmpeg's decoder (within 1.7e-7), MP3 81.6 dB (within 3.1e-5). FFmpeg's MP3 decoder leaves
  its 528-sample decoder delay in an FLV file (there is no LAME header to say otherwise); reelport takes it off
  as in every other container, so its MP3 sound starts 528 samples later and ends with FFmpeg's.
- Damaged copies (12: cut short, junk inserted, wrong back-pointers, wrong DataSizes, broken metadata, 30 whole
  tags taken out; each with and without the index): all 3078 pictures and 5305 sound frames played are the
  undamaged file's own, the 3078 pictures decoded are bit-exact with FFmpeg's decoding of the undamaged file,
  228 of 228 seeks land on a keyframe, and the note says what was found. Before the frame numbers were followed,
  86 of the 286 pictures played from the file with tags taken out differed (their reference pictures were gone);
  now the 8 gaps are found and those pictures are left out up to the next keyframe.
- The F4V file plays through the MP4 reader: 300 of 300 pictures bit-exact, its AAC decoded as MP4.
- The 11 refused files are refused with the codec's name.
- 20000 damaged copies of 12 test files went through the reader, the video frames and the sound decoders (`flv.exe
  fuzz`, batches of 500): 0 crashes, at most 2.8 MB held by any one case (the cap is 256 MB a case; the control, an
  allocation sized by the file, is caught), 12549 messages in 23 kinds. The tests run 6000 more through the codec
  bookkeeping.

### Playback and against VLC 3.0.24

- 14 test files and three one-minute 1080p30 clips played for 8 s, 3 times each: 51 of 51 runs dropped no
  picture (the control, decoding times shown as presentation times, drops 97 to 115). Start-up of other files is
  unchanged (host B, 20 turns each against the stage 10 DLL): first picture +0.4 and -0.3 ms, first sound -1.3 to
  +1.7 ms.
- Against VLC 3.0.24 (one-minute 1080p30 clips, host A, idle PC, medians of 3 runs, players taking turns):

| File | First picture | First sound | CPU (one core) | Private memory | Seek: first picture | Seek: exact second |
|---|---|---|---|---|---|---|
| H.264 + AAC | 338 ms (VLC 530) | 370 ms (566) | 1.9 % (5.1) | 57.1 MB (85.3) | 12.1 ms (96.6) | 128 ms (96.6) |
| H.264 + MP3, index | 335 ms (527) | 355 ms (617) | 1.9 % (4.8) | 53.4 MB (85.4) | 11.3 ms (98.4) | 118 ms (98.4) |
| HEVC + AAC | 336 ms (536) | 364 ms (575) | 1.8 % (5.0) | 39.4 MB (90.6) | 13.7 ms (93.4) | 111 ms (93.4) |

  reelport wins every line but the exact second. FFmpeg's FLV muxer moves the whole file 67 ms later (the
  B-frame delay: ffprobe gives the video a start of 0.067 s), so the picture with a second's time code is 67 ms
  past that second. reelport seeks by presentation time: the keyframe at or before the target is the one two
  seconds earlier, and it decodes on to the target (the time code then shows about 115 ms after the seek). VLC
  picks the keyframe by its tag time (decoding time) and shows the picture 67 ms past the target.

## Matroska and WebM

The Matroska reader is written from IETF RFC 9559. It reads the EBML header, the Segment with its SeekHead, Info
(timestamp scale, duration) and Tracks (every track's codec ID and private data, the video fields: size,
cropping, interlacing, colour; the audio fields: sampling rate, channels, bit depth; kept for the audio stages
to come), and the Clusters with SimpleBlocks and BlockGroups in all four lacing modes (none, Xiph, EBML, fixed
size), as playback reaches them: a long film is not indexed when it opens.

Seeking uses the file's Cues. A file without Cues (a live recording, say) is seeked by scanning the Clusters'
element headers from the nearest keyframe seen so far, which reads more of the file on a long jump forward.
Clusters of unknown size are read too. Refused with a message: element sizes beyond their parent or the file,
IDs longer than 4 octets or sizes longer than 8, unknown sizes outside the Segment and Clusters, more than 128
tracks, header elements over 64 MB, compressed or encrypted tracks (ContentEncoding) and interlaced video. 6000
damaged copies of the test files went through the readers and the HEVC bookkeeping in the tests: 0 panics,
0 hangs, 0 lost surfaces.

MP4 files now give their HEVC (`hvc1`, `hev1`), VP9 (`vp09`) and AV1 (`av01`) tracks as well.

Chapters, tags and track names: from Matroska, the default edition's Chapters (hidden and disabled chapters left
out), the segment's Tags, Info's Title and each track's Name and language (LanguageBCP47, or Language); from MP4,
the movie's duration, each track's `mdhd` language and `udta/name`, iTunes-style `ilst` tags, and chapters from a
`tref/chap` text track or else a Nero `chpl` box; from FLAC, Vorbis and Opus, their comments. A damaged Chapters or
Tags element is left out and the file still plays (4000 damaged copies aimed at these parts: 0 panics).
`rp_media_json` gives all of it, with every track's codec, format and whether it plays (and why not).

## HEVC on the graphics card

HEVC Main and Main 10 (4:2:0, 8 or 10 bits) are decoded through D3D11VA with the short slice format. reelport
reads the parameter sets (with scaling lists), the slice headers as far as the reference picture set, works out
picture order counts, the reference picture sets and their marking, and the output order (ITU-T H.265 clauses
8.3.1, 8.3.2 and C.5.2), and hands the accelerator its picture parameters. Leading pictures that cannot be
decoded after a seek to an open-GOP keyframe (RASL pictures) are skipped, as the standard says.

10-bit pictures are decoded into P010 surfaces and stay 10-bit up to the shader, which converts them to RGB in
floating point with the stream's matrix and range; the swap chain is 8 bits per channel (B8G8R8A8), so the
result is rounded to 8 bits there, without dithering. HDR output comes in a later stage.

Refused by name: 4:0:0, 4:2:2 and 4:4:4, other bit depths (the range extensions), a picture size that changes
inside the stream, and streams whose graphics card offers no HEVC decoding.

Decoded frames are bit-exact with FFmpeg's: 4800 of 4800 frames over 11 files (H.264 and HEVC, MP4 and
Matroska, 8 and 10 bits, a live recording without Cues; the first 300 frames and 50 frames at two or three
positions in the middle of a keyframe interval) on the RTX 4060, 720 of 720 HEVC frames on the Intel UHD 770
(6 files, 120 frames each), and the corpus's 4 reference frames. On WARP (a Direct3D device without video
decoding) HEVC stops with a message and H.264 falls back to the software decoder.

### Measured (M6: HEVC in Matroska against VLC 3.0.24)

VLC 3.0.24 and reelport (in the PyInstaller + PySide6 host) taking turns per file, read off the screen, the same
way as M2 below: first frame, median of 9 launches; seek, median of 8 seeks to far-apart seconds (the first
picture on screen, then the exact frame); CPU as % of one core by cycle counts and private memory over 55 s of
playback. RTX 4060, i5-12600K, Windows 11.

| file | player | first frame | seek: first picture | seek: exact frame | CPU | memory | dropped |
|---|---|---|---|---|---|---|---|
| HEVC 1080p30 | VLC 3.0.24 | 562 ms | 105 ms | 105 ms | 5.9 % | 89 MB | 0 of 1644 |
| | reelport | **332 ms** | **7.5 ms** | **10.6 ms** | **1.8 %** | **37 MB** | 0 of 1650 |
| HEVC 1080p60 | VLC 3.0.24 | 571 ms | 66 ms | 79 ms | 9.3 % | 94 MB | 0 of 3290 |
| | reelport | **339 ms** | **5.8 ms** | **10.4 ms** | **3.1 %** | **38 MB** | 0 of 3300 |
| HEVC 2160p60 | VLC 3.0.24 | 601 ms | 104 ms | 104 ms | 9.9 % | 226 MB | 0 of 3295 |
| | reelport | **342 ms** | **5.9 ms** | **9.8 ms** | **3.0 %** | **47 MB** | 0 of 3300 |

The 1080p60 and 2160p60 rows are from a second run of those files: in the first, the screen reads failed their
controls for both players (VLC's seeks read 2 to 7 s, and a reelport first frame read 163 ms, sooner than any
launch can draw). The time code on screen against `rp_position` (20 s, then a seek to 23 s) stayed within 17 to
34 ms in 5 of 8 runs; in the other 3 the screen read 0 s throughout (twice on 2160p60, once on 1080p60) while
playback went on. The cause is not found yet; 13 of 13 further loops of those screen reads were within 0.5 s.

## AV1 on the graphics card

AV1 Main profile (4:2:0, 8 or 10 bits) is decoded through D3D11VA. reelport reads the open bitstream units, the
sequence header (from the `av1C` record or Matroska's CodecPrivate, or in the stream), the uncompressed frame
headers with the state they depend on in the eight reference slots (order hints, frame sizes, loop filter
deltas, segmentation, global motion, film grain), the set frame refs process and the tile groups, written from
the AV1 specification; the graphics card does the rest. Each temporal unit shows one frame: a frame decoded
now, or one decoded earlier and shown again (`show_existing_frame`). Decoding can start at any key frame, so a
seek starts at the key frame at or before the target.

Superres (frames coded narrower and widened), loop restoration, CDEF, quantiser matrices, segmentation, delta
q and delta loop filter, several tiles in one or several tile groups, odd picture sizes and film grain decode.
Film grain is applied by the graphics card: on the RTX 4060 the frames with grain are identical to FFmpeg's;
the Intel UHD 770 adds grain of the same strength in its own pattern (up to 4 levels away from FFmpeg's, 0.48
on average over 120 frames, where FFmpeg's frames with and without grain are up to 2 apart, 0.28 on average), so
there the frames with grain are not identical.

Refused by name: profiles 1 and 2 (4:4:4 and 4:2:2), monochrome, spatial layers, a picture size or bit depth
that changes inside the stream, and graphics cards without AV1 decoding (WARP, older cards).

Decoded frames are bit-exact with FFmpeg's (libdav1d): 3400 of 3400 frames over 15 files on the RTX 4060 (the
corpus's three AV1 files, a 10-bit clip in MP4 and in Matroska, and ten clips made with libaom and SVT-AV1:
random access and low delay, superres, loop restoration, quantiser matrices with segmentation and delta q, 2x2
tiles, 642x362 in WebM, 10 bits at 642x362, a live recording without Cues, film grain), and 1140 of 1140 over the
14 files without film grain on the Intel UHD 770. Every file is compared twice in the middle of a keyframe
interval: with FFmpeg seeking, and with FFmpeg decoding from frame 0 and the frames picked by number.

The headers as reelport reads them agree with FFmpeg's reading of the same files (`tools/av1trace.py` against
FFmpeg's `trace_headers`): 0 differences in 660,977 syntax elements of 16,318 frame headers over 19 files. 20,000
damaged copies of the four AV1 test files, and of the frames inside them, went through the reader, the headers
and the reference bookkeeping in the tests: 0 panics, 0 lost surfaces.

Against VLC 3.0.24 (players taking turns, measured as for HEVC above), reelport shows the first picture after
333 to 337 ms (VLC 545 to 555), seeks in 10.8 to 11.5 ms (VLC 64 to 129), uses 1.5, 2.4 and 2.5 % of a core for
1080p30, 1080p60 and 2160p60 (VLC 4.2, 6.6 and 6.8) and drops no frames; private memory is 51 and 54 MB at 1080p
(VLC 59 and 62) but 105 MB at 2160p60 (VLC 97 to 98 in two of three later runs, 121 in the third). The cause:
the RTX 4060's driver adds about 50 MB to the player's own memory at the first AV1 inter frame (it stays at 72 MB
when no inter frame is sent; fewer surfaces or the other bitstream format change nothing), which HEVC and VP9 do
not have. The on-screen clock check passes on all three; on 1080p30 it first failed (a read 133 ms off) because
some of that file's encoded pictures show another time code (FFmpeg's own frames 64, 72 and 74 read 4 frames
early, 27 of the first 750 frames read another code): such reads are now set aside and counted, and 4 of 4
repeats pass (worst 69.6 to 80.0 ms, limit 86.7).

The RTX 4060's driver (32.0.16.1714) ends the process at the 25th AV1 frame when every frame asks for a status
report (`StatusReportFeedbackNumber`), and Direct3D 11 has no call to read those reports, so reelport asks for
none.

## VP9 on the graphics card

VP9 profile 0 (8 bits) and profile 2 at 10 bits, 4:2:0, are decoded through D3D11VA, in WebM, Matroska and MP4
(`vp09`). reelport splits superframes into their frames, reads each uncompressed header with the state it depends
on (the eight reference slots' sizes and formats, loop filter deltas and segmentation features carried from frame
to frame, whether the previous frame's motion vectors may be used), written from the VP9 bitstream specification,
and hands the accelerator the picture parameters of Microsoft's DXVA specification for VP8 and VP9 with the whole
frame; the graphics card reads the compressed header and the tiles. Hidden frames (alternate references in
superframes) are decoded and not shown, a frame shown again (`show_existing_frame`) is shown from its slot, and a
picture that gets smaller at a key frame is decoded into the same surfaces (as the DXVA document allows) and
drawn at its own size. Not tested on real streams, because the encoder here makes none: frames shown again,
intra-only frames and a size change between references (the accelerator scales the references; reelport passes
each reference's size).

Refused by name: profiles 1 and 3 (4:4:4, 4:2:2, 4:4:0), 12 bits, a bit depth that changes inside the stream, a
picture larger than the first one (or than the container's size), and graphics cards without VP9 decoding.
The RTX 4060 offers no VP9 decoding for very small pictures (96x56 here: no decoder configuration); the Intel
UHD 770 decodes them.

The headers as reelport reads them agree with FFmpeg's reading of the same files (`tools/vp9trace.py` against
FFmpeg's `trace_headers`): 0 differences in 9497 frames of 14 files (the corpus's three VP9 files and eleven clips
made with libvpx-vp9: hidden frames in superframes at 8 and 10 bits, odd sizes in Matroska and MP4, 4x2 tiles
with backward adaptation and segmentation, variance segmentation, error resilient frames, lossless, a live
recording, a size change at a key frame). 20,000 damaged copies of the four VP9 test files, and of the frames
inside them, went through the reader, the headers and the reference bookkeeping in the tests: 0 panics, 0 lost
surfaces.

Decoded frames are bit-exact with FFmpeg's (libvpx-vp9's decoder): 2865 of 2865 frames over 13 files on the RTX
4060 (the corpus's three VP9 files and ten of those clips; for 10 bits at an odd width against FFmpeg's planar
output, because its conversion to P010 leaves the last chroma column out), and 1155 of 1155 on the Intel UHD 770.
Every file is compared twice in the middle of a keyframe interval: with FFmpeg seeking, and with FFmpeg decoding
from frame 0 and the frames picked by number.

Against VLC 3.0.24 (players taking turns, measured as for HEVC above), reelport shows the first picture after
380 to 385 ms (VLC 599 to 620), seeks in 7.0 to 13.4 ms to the first picture and 10.8 to 16.0 ms to the exact
frame (VLC 100 to 319), uses 1.95, 3.39 and 3.64 % of a core for 1080p30, 1080p60 and 2160p60 (VLC 6.15, 9.52 and
10.4) and 39.3, 39.4 and 52.6 MB of private memory (VLC 59.5, 61.9 and 116.6), and drops no frames. The on-screen
clock check passed on all three (worst read 32.1, 20.2 and 18.7 ms off).

`reelport.dll` opens its own window, Direct3D 11 device, file and sound device on its own threads, so the
first picture is up while the program that called it (a PyInstaller + PySide6 app, say) is still starting.

## The software H.264 decoder

Decodes 8-bit 4:2:0 progressive (frame) pictures of the Baseline, Main and High profiles: CAVLC and CABAC, I, P and
B slices with every macroblock and sub-macroblock type, I_PCM, skip and direct prediction (spatial and temporal),
the 4x4 and 8x8 transforms with flat and custom scaling matrices, quarter-sample motion with several references,
bi-prediction, explicit and implicit weighted prediction, constrained intra prediction, several slices per
picture and the deblocking filter with all of its slice options. Vector code (SSE2, part of every 64-bit x86
processor; AVX2 for one filter when the processor has it) with scalar versions the tests compare it against.
Pictures are decoded on worker threads, each waiting for the pictures it predicts from.

It refuses, with a message that says why: interlaced video (field pictures and MBAFF), monochrome (4:0:0), 4:2:2
and 4:4:4, more than 8 bits, slice groups and arbitrary slice order (FMO/ASO), SP and SI slices, data partitioning,
lossless (transform bypass) macroblocks, and CABAC slices with `cabac_init_idc` 1 in streams that allow the 8x8
transform (one column of context start values is not confirmed yet; x264, the common encoder, always writes 0).
Damaged streams give an error or concealed pictures, never a crash.

### Checked against FFmpeg and the JVT conformance suite

Every comparison is byte for byte on every frame (maximum difference 0), with FFmpeg 9.0.1 as a black box.

| what | streams | identical | refused | differing |
|---|---|---|---|---|
| Corpus files (1080p30, 1080p60, 2160p60): first 10 s and 2 s at three mid-GOP positions, through `reelport.dll` | 3 (2400 frames) | 3 | 0 | 0 |
| Feature streams made with libx264 (`tools/matrix.py`): profiles, entropy coders, B-frame layouts, 1 to 16 references, weights, direct modes, slices, QPs, deblocking options, scaling matrices, constrained intra, fades, high motion | 67 | 64 | 3 | 0 |
| JVT conformance bitstreams (ITU-T H.264.1), against the reference decoder's frames (`tools/conformance.py`) | 206 | 100 | 106 | 0 |

The refused conformance streams: 73 interlaced, 21 in 4:2:2, 2 in 10 bits, 3 monochrome, 3 with slice groups, 2
with SP/SI slices and 2 with `cabac_init_idc` 1 and the 8x8 transform; the 3 refused libx264 streams are that last
case too. Controls: comparing against the next frame fails, a decode without the deblocking filter fails on
streams that use it (8 of 8 controls behave). Mutation loop: 6000 damaged copies of the test files through the
decoder, 0 panics, 0 hangs.

### Measured (Windows 11, i5-12600K, RTX 4060, FFmpeg 9.0.1, VLC 3.0.24)

Decoding only, frames per second, to memory (`h264soft bench` against `ffmpeg -hwaccel none -threads N -f null`),
the runs taking turns, medians of 5:

| file | reelport, 1 thread | 4 threads | 8 threads | FFmpeg, 1 thread | 4 threads | reelport / FFmpeg, 1 thread |
|---|---|---|---|---|---|---|
| H.264 1080p30 | 256 | 502 | 571 | 345 | 1040 | 0.74 |
| H.264 1080p60 | 299 | 677 | 889 | 403 | 1256 | 0.74 |
| H.264 2160p60 | 86 | 143 | 145 | 117 | 367 | 0.73 |

With the vector code off, one thread decodes 119, 133 and 35 frames per second (the vector code is worth 2.1 to
2.4 times).

Playing (30 s, players taking turns, CPU as % of one core by cycle counts, private memory, frames dropped of
frames shown). First frame: median of 5 launches.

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

So the software decoder shows its first picture three times sooner than VLC and uses a third of its memory, but it
needs slightly more processor time than VLC's software decoding (FFmpeg's decoder): 1 % more on 1080p30, 4 % more
on 1080p60 and 16 % more on 2160p60. By the project's rule (use our own software decoder for a codec only once
it is at least as fast as VLC's) it is **not yet the fallback of choice**; it is there for streams the graphics
card cannot decode. The CPU and memory figures for reelport do not include sound decoding (VLC decodes the AAC
track). Cold start was not measured.

## Measured (M2: the graphics card path against VLC's default)

VLC 3.0.24 and reelport (in the PyInstaller + PySide6 host) taking turns, read off the screen. First frame:
median of 9 launches. Seek: median of 8 seeks to far-apart seconds, first picture on screen (reelport shows the
keyframe at or before the target at once, then the exact frame). CPU: % of one core by cycle counts over 30 s of
playback. Memory: private bytes.

| file | player | first frame | seek | CPU | memory | dropped |
|---|---|---|---|---|---|---|
| H.264 1080p30 | VLC 3.0.24 | 625 ms | 91 ms | 5.0 % | 84 MB | 0 of 892 |
| | reelport | **363 ms** | **11 ms** | **2.0 %** | **50 MB** | 0 of 900 |
| H.264 1080p60 | VLC 3.0.24 | 620 ms | 70 ms | 8.0 % | 88 MB | 0 of 1800 |
| | reelport | **360 ms** | **11 ms** | **3.3 %** | **49 MB** | 0 of 1800 |
| H.264 2160p60 | VLC 3.0.24 | 650 ms | 87 ms | 8.3 % | 187 MB | 0 of 1799 |
| | reelport | **366 ms** | **11 ms** | **3.5 %** | **65 MB** | 0 of 1800 |

Seeks into the middle of a keyframe interval (the exact frame needs the pictures before it decoded) took
41 to 52 ms on screen for 1080p30 (VLC 104 to 193 ms) and 187 to 211 ms for 2160p60 (VLC 234 to 328 ms).
Decoded frames are bit-exact with FFmpeg's (450 frames on the RTX 4060, 120 on the Intel UHD 770). On the Intel
UHD 770: first frame 460 ms, 2.7 % of a core, 0 dropped on 1080p30.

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
player still shows it), and each frame shows the sound the device plays at the moment the frame reaches the
screen: the device's clock (`IAudioClock`) gives the position, and how long a frame takes from drawing to the
screen is learned from DXGI's frame statistics. It draws at most about 60 frames a second, on the screen's vertical
blank, and only while the file plays and the window is visible: paused, stopped or minimized, it waits without
drawing. The colours come from the host (`rp_visual_colours`: a light and a dark set, and whether to follow
Windows' app theme or use one). `rp_visual_stats` gives the band and channel levels as numbers, and
`rp_visual_snapshot` the last frame drawn.

### Checked

- **In time with the sound**: a click track (50 clicks spaced unevenly against the frames) played with the frame
  log on; each click's frame reached the screen within one frame of the click's time on the device's clock on all
  50 clicks, twice (median offset -1.0 and +0.5 ms, at most 8.8 and 11.4 ms; a frame was 17.6 ms, on a 170 Hz
  screen). Control: the same clicks 100 ms later, graded against the first times, fail 50 of 50 (median +97 ms).
- **The right bar**: a 1 kHz sine at -6 dBFS lights the 1 kHz band (-6.7 dB) with its neighbours 53.9 dB lower,
  and the bar drawn is 254 pixels against 24 and 17; a 100 Hz sine lights the 99 Hz band (-6.1 dB, neighbours
  5.6 dB lower: bands a sixth of an octave wide are closer together than the FFT's bins there). Control: the
  1 kHz sine graded on the 100 Hz bar fails (-138 dB, 2 pixels).
- **Its cost** (in Latheport, built, against VLC 3.0.24's `--audio-visual=visual --effect-list=spectrum` on a 60 s
  MP3 with no cover, taking turns, 3 runs of 30 s each, medians): drawing adds 2.5 % of one CPU core (VLC: 2.9 %),
  0.08 % of the 3D engine by Windows' GPU counters (VLC: 3.3 %) and 9.4 MB of private memory (VLC: 32.6 MB).
- **No work when it cannot be seen**: in the tests no frame is drawn while paused or while the window is hidden,
  and drawing starts again when it plays or shows.

## Frames for the host, the probe and timeline pictures

For a host that draws the picture itself (an editor's preview, say), a session opened with `RP_HOST_FRAMES` makes
no window. It decodes and keeps its sound clock as a window's session does, and each picture it would show is
scaled on the graphics card to fit a box the host sets (`rp_frames_size`: aspect kept, never above the video's own
size, turned as the file says) and handed over as BGRA with its time and a sequence number. Only the newest frame
is kept: a host slower than the video skips frames instead of falling behind (`rp_frames_counts` says how many
were replaced). The frame waits in graphics memory the processor can read (a ring of three) until the host takes it
with `rp_frame_take`, which copies it straight into the host's buffer: that copy is the only one on the processor.
`rp_frames_event` is an event set when a new frame waits, for a host's event loop (Qt's `QWinEventNotifier`, say).
Play, pause, the exact seek, steps both ways and the speed work as with a window, and `rp_pause_at(h, t)` pauses
on the first frame at or after `t` (a seek, a step, a stop or a pause clears it).

An exact seek shows the keyframe before its time at once and then decodes on to the frame itself. That keyframe
comes to the host marked `RP_FRAME_PREVIEW` in `rp_frame.flags` (Python: `FrameInfo.preview`): an editor can show
the picture without moving its playhead to the keyframe's time. A newer seek, fast seek or stop replaces one still
on its way: one queued behind it with only pauses between is left out, and one decoding on gives up (the keyframe
it showed stays up), so a slider dragged across a long run of frames between keyframes ends on the last place it
was let go without decoding every place on the way. Once `rp_seek` (or `rp_seek_fast`, `rp_stop`) returns, no
frame drawn for an earlier position is handed over: the one waiting is withdrawn (counted as replaced). A seek
followed by a snapshot, a step or a play is not replaced: those need its frame.

`rp_probe_json(path)` reads a file's facts (container, duration, tracks with their size, frame rate, rotation,
sound rate and channels, and for video `pix_fmt` and `color_space`) with no session and no graphics device.
`pix_fmt` and `color_space` name how the pictures are stored the way FFmpeg's ffprobe names them (`yuv420p`,
`yuvj420p`, `yuv422p10le`, `yuv444p`, `gray`, `gbrp`, `rgb24`, `argb`, `bgr24`, ...; `bt709`, `smpte170m`,
`bt470bg`, ..., or `unknown` when the file names no matrix), so a host can take reelport's word for them. They come
from the codec's own headers (the H.264 and HEVC parameter sets, the AV1 sequence header, the VP9 key frame header,
Theora's identification header, MPEG-4 Part 2's visual object header, a PNG picture's header, the depth of a
QuickTime RLE or uncompressed AVI picture) and the container's colour (MP4 `colr` and `vpcC`, Matroska `Colour`),
which wins when it names a matrix, as in ffprobe. For a codec whose headers reelport doesn't read (MJPEG, ProRes,
FFV1, HuffYUV, Ut Video) both are empty: ask another tool. Codecs reelport doesn't decode still show their stored
size (ProRes, PNG and QuickTime RLE in MOV said 0 x 0), Theora in Ogg shows its video track, and AAC above 48 kHz
its true rate; none of them is playable. `rp_strip(path, count, height)` makes a
timeline's pictures with no window: picture i is the frame nearest the middle of the i-th share of the length (a
video over 60 s: the keyframe nearest it), decoded and scaled on the graphics card, drawn up to 4 times as big each
way and averaged down so small pictures do not alias. Both fail with `RP_E_IO` and a reason ("reelport can't read
this file: ...") for what reelport can't read, so a host can fall back to another tool.

The first session of a process makes its graphics device, which takes about 200 ms here (most of it the driver's
first load); later sessions reuse it. `rp_warm(flags)` makes that device ahead of time, from a thread of the
host's own, and keeps it for the next session opened with those flags: a host that warms it as its window opens
has its first video's first frame in about 31 ms instead of 246 ms. A session opened while the warm-up runs waits
for it and takes its device, so it is never slower than without.

The rotation in a file is now read: the MP4 track header's matrix and Matroska's `ProjectionPoseRoll`, given as
FFmpeg reports it (counter-clockwise degrees: 0, 90, 180 or -90) in `rp_media_json`, `rp_tracks_json` and the probe.
Frames for the host and timeline pictures come turned; a window's picture is not turned yet.

### Checked

Against FFmpeg 9.0.1 (the programs, as a black box) on generated frame-numbered files (1280 x 720, 30 fps, a
number in black and white blocks on each frame; 30 s with a keyframe every 30 frames and 10 min with one every 60,
both with B-frames) and the 12 corpus videos (H.264, HEVC, AV1 and VP9 at 1080p30, 1080p60 and 2160p60):

- **The exact frame**: 30 of 30 seeks on the 30 s file and 12 of 12 on the 10 min file show the frame asked for;
  10 of 10 steps on and 10 of 10 back on each; `rp_pause_at` stops on frame 540 and on frame 3150 with no frame
  after. Control: each check run against the frame after fails.
- **Colours**: frames for the host against FFmpeg's frame at the same size, PSNR over B, G and R: 32.5 to 35.2 dB
  at the video's own size and 31.0 to 36.5 dB at 960 x 540, with FFmpeg told BT.709. These files name no colour
  matrix; reelport takes BT.709 from 1280 wide or 577 lines, FFmpeg takes BT.601 for any untagged file (24.1 to 25.2 dB
  against that). Controls: FFmpeg's frame 30 later gives 11.0 to 18.0 dB, red and blue swapped 3.8 to 4.9 dB.
  Against reelport's own decode converted on the processor (chroma interpolated the same way), a host frame is
  within 1 level (mean 0.019).
- **Timeline pictures**: 24 pictures 48 tall land within 0.008 s of their slots' middles on the 30 s file (FFmpeg
  as Latheport runs it: 0.025 s) and within 0.5 s on the 10 min file (keyframes; FFmpeg: 1.5 s); graded one slot
  later they fail. Against FFmpeg's area scaling: 31.8 to 32.4 dB (one bilinear tap per pixel gave 24.6 to 25.4 dB;
  the averaging costs 1.1 to 1.5 ms a strip, taking turns over 5 rounds).
- **Against Latheport's editor today** (puretech-player 0.1.3 with FFmpeg; the same Qt stage at 960 x 540, 13
  videos, 3 rounds taking turns, medians; Latheport's `benchmarks/scorecard/m10editor.py`):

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

  Every seek and step was exact on both, and no frame was late. The CPU number is the processor's; the graphics
  card's decoding is not in it. The first open makes the graphics device, which later opens reuse.
- **The probe** matches ffprobe on 20 files (duration within 0.05 s, track counts, size, frame rate, rotation, sound
  rate and channels); graded with the height 2 off, it fails.
- **The stored format** (Latheport's `benchmarks/scorecard/m10probe.py`, 54 generated files: H.264, HEVC, VP9, AV1
  at 8, 10 and 12 bits, 4:2:0, 4:2:2, 4:4:4, grey and RGB, full range, files whose container and codec name
  different matrices, MPEG-4 Part 2, Theora, ProRes, PNG, QuickTime RLE, FFV1, MJPEG and others in MP4, MOV, MKV,
  WebM, AVI, TS, FLV and Ogg): `pix_fmt` and `color_space` are ffprobe's on every file where they're given (46 of
  46), empty on the 6 whose codec headers reelport doesn't read, and never wrong; size, rotation, video track,
  sound rate and length (to 2 ms) agree on all 52 it reads (the build before: 6 sizes, a missing Theora track and a
  96 kHz rate wrong). Its own checks: each fixture against ffprobe's answer, with the container's "unspecified"
  and "reserved" values as controls (`cargo test`).

## Interface

A plain C interface, usable from C, Rust and Python's ctypes. [reelport/reelport.h](reelport/reelport.h) is the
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
- **The visualizer** (sound files): `rp_visual_attach`, `rp_visual_style`, `rp_visual_colours`,
  `rp_visual_stats`, `rp_visual_snapshot`, `rp_visual_log`.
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
- **Errors**: functions return `RP_OK` (0) or a negative `RP_E_` code, and `rp_last_error` gives the reason as
  text for the calling thread. A handle is a number from a registry, not a pointer: after `rp_close`, or for a
  value that was never a handle, every call returns `RP_E_HANDLE` and does nothing.

Every function may be called from any thread at any time. Calls that change playback queue the change and return
at once; the header lists the few calls that wait and for how long at most. The window has its own thread and
answers moves, resizes, Space (pause) and Esc (leave full screen; close, without `RP_HOST_INPUT`) whatever the
calling thread is doing. With
`REELPORT_TRACE` set to a file path, the start-up trace is also written there.

`rp_quickstart` takes the same `flags` as before: 0 for normal playback (the graphics card decodes; the software
decoder takes over by itself when it cannot); 2048 decodes with the software decoder, 1024 decodes and draws on
the Intel graphics adapter, 1 presents black frames (a control for measuring). `rp_open` and `rp_load` add
4096 (a hidden window), 8192 (start paused), 16384 (start muted), 32768 (accept handovers), 65536 (the host takes
the window's input) and 131072 (no window: frames for the host).
`rp_decode_frames` (a test aid) gives decoded frames as NV12, or P010 for 10-bit video (two little-endian bytes a
sample, the value in the top 10 bits).

### Python

[python/](python/) is the `reelport` package for Python 3.10 and later: a thin, typed ctypes wrapper. `Player`
wraps a session; events are read by a Python thread of the player's own that waits in `rp_next_event` (with the
GIL let go), so reelport never calls into Python and closing a player cannot deadlock on the GIL.
`Player.on_event(fn)` runs `fn` on that thread. Players still open when the interpreter exits are closed.

```python
import reelport

with reelport.Player("film.mkv") as p:
    p.speed = 1.5
    p.eq_preset("rock")
    p.wait_state(reelport.State.ENDED, timeout=600)
```

Frames for the host, the probe and timeline pictures:

```python
with reelport.Player("clip.mp4", host_frames=True, paused=True, frames_box=(960, 540)) as p:
    p.seek(12.5)
    p.pause_at(20.0)
    p.play()
    info, pixels = p.take_frame()        # the newest frame (FrameInfo: width, height, pts, seq, preview), or None
    buf = bytearray(info.width * info.height * 4)
    p.take_frame_into(buf)               # or straight into the host's own buffer (a QImage's bits, say)

facts = reelport.probe("clip.mp4")      # dict: container, duration, tracks (with "rotation", "pix_fmt", "color_space")
pictures = reelport.strip("clip.mp4", count=24, height=48)  # [Picture: width, height, pts, bgra]
threading.Thread(target=reelport.warm).start()  # the graphics device made ahead of the first player
```

The DLL is found through `REELPORT_DLL`, next to the package, or in the repository's `target\release`. For
development: `pip install -e python` and `pytest` in `python\` (the tests play the small files in
`reelport\fixtures`, muted and in hidden windows).

### Checked

- **Calls from many threads**: `storm.exe` (examples) has 8 threads make 3000 random calls each against 3
  sessions that are opened and closed under them, 5 rounds: no call stuck (a 20 s watchdog), no crash, every
  command accounted for (0 lost) and no object left alive (sessions, playbacks, threads and windows all 0).
  Its controls are caught: a build switch that splits the command queue's lock loses 1555 commands, and a
  session kept alive on purpose is reported as a leak in every round. With video files the process's private
  memory swings by up to 30 MB from round to round with no leak, so the last round is held to the highest round
  before it: within 12 MB (over 10 runs it came at most 7.0 MB over), and the handles within 64 of the first
  round. A 1 MB texture left behind by each session on purpose is caught (+191.9 MB, +1302 handles).
- **Many sessions one after another**: `sessions.exe` (examples) opens a 1080p30 H.264 file 100 times, hidden and
  muted, and fits a line to the private memory, handles and video memory over the last 50 opens. On the RTX 4060
  driver measured, each graphics device that made a video decoder left 1 mutant, 1 section and about 0.43 MB
  behind when it was freed, so 300 sessions grew by 201 handles and 4.9 MB per 100 opens (the previous build:
  202 handles and 9.3 MB). reelport now keeps up to 2 freed devices and hands them to the next session: over 300
  opens the handles stay at 429 to 437, private memory at 84 to 94 MB (-1.0 MB per 100) and video memory at 7.2
  MB. Marks, from that plateau: 40 MB, 25 handles and 2 MB of video memory per 100 opens. A normal run gives
  +3.7 MB and +10.9 handles; its controls are caught (a texture left per session: +93.2 MB; a device made and
  freed per session, the old way: +202.9 handles).
- **Damaged files with random calls**: `fuzz.exe` plays 600 damaged copies of 10 test files with 300 ms of random
  calls each, then closes them: no crash, no call stuck, nothing left alive, the slowest close 53 ms (250 played,
  350 ended in an error state). A panic put in on purpose ends the process with 0xc0000409 and a kept session
  is reported.
- **The Python package**: 38 tests on real playback, all passing (the 25 from before interface version 5 also
  all failing, as they must, against the DLL before them).
- **Start-up** is unchanged by the new interface: in host B, taking turns with the previous build 6 times each,
  the first frame of a 1080p30 H.264 file came at 231.8 ms (before 231.2), its sound at 272.2 ms (270.3), and a
  FLAC file's sound at 53.6 ms (54.7). It is unchanged by the vocoder and the device pool too (stage 8b against
  stage 8, the same way): first frame 221.7 ms (222.8), its sound 263.8 ms (264.1), FLAC 46.3 ms (49.1).

## Requirements

Windows 10 or 11 with Direct3D 11. 8-bit 4:2:0 H.264, 8- and 10-bit 4:2:0 HEVC, AV1 Main or VP9, frame pictures (no
interlaced video), in MP4 files that are not fragmented or in Matroska and WebM files; H.264 in AVI files
(classic and OpenDML); H.264 and HEVC in MPEG transport streams and program streams. For decoding on the
graphics card: H.264 and HEVC decoding through Direct3D 11 with the short slice format, AV1 profile 0 decoding,
VP9 profile 0 and 10-bit profile 2 decoding (NVIDIA and Intel tested). The software decoder needs a 64-bit x86 processor for its vector code (it has scalar
code for anything else). Without a sound device the clock falls back to the system timer. AAC, MP3 and ALAC need
Windows Media Foundation (part of Windows; the N editions need the Media Feature Pack); nothing else does.
The Python package needs Python 3.10 or later (64-bit) and nothing else.

## Build

Requires Rust (stable, MSVC). No other crates and no Windows SDK are needed.

```
cargo build --release
cargo test --release
```

`target\release` then holds `reelport.dll` and `reelport-host.exe` (`reelport-host.exe [--flags N] VIDEO`).
`spike\build.py` also builds the Python host with PyInstaller (`hostA.exe [--flags N] [--control PORT] VIDEO`;
`--control` takes line commands for measuring: `seek S`, `pause`, `play`, `position`, `stats`, `quit`).

`cargo build --release --examples` also builds `storm.exe` (`storm [--threads N] [--calls N] [--sessions N]
[--rounds N] [--seed X] [--fault split|leak|texture] FILE...`, exit 2 for a stuck call, 3 for lost commands, 4
for leaks), `sessions.exe` (`sessions [--opens N] [--every K] [--play S] [--fault texture|nopool] [--max-mb X]
[--max-handles H] [--max-gpu-mb G] FILE`, exit 4 when memory, handles or video memory grow past their marks),
`fuzz.exe` (`fuzz OUT_DIR CASES [--seed X] [--ms M] [--fault panic|leak] FILE...`) and `dsp.exe` (the sound
thread's decoder, mixer, resampler, stretcher, equalizer and limiter run offline on a file, for measuring speed
and the equalizer; its JSON gives `padded_frames`, the silence a sound device would get after the end, which
the file it writes leaves out). It builds `h264soft.exe`, the software decoder on the command line:
`h264soft decode|compare|bench INPUT [OUT.yuv|REF.yuv] [--frames N] [--threads N] [--scalar]`, where INPUT is an
MP4 file or a raw H.264 byte stream. `tools\matrix.py` makes the libx264 feature streams and compares every frame
with FFmpeg's (FFmpeg on PATH); `tools\conformance.py` runs the JVT conformance bitstreams when their zip files
are under `work\conformance\h264\`. `av1headers.exe INPUT [--frames N]` prints the AV1 frame headers of an MP4,
Matroska or WebM file as reelport reads them, one line each; `tools\av1trace.py FILE...` compares them with
FFmpeg's reading (`--shift 1` is the control that must fail). `vp9headers.exe INPUT [--frames N]` and
`tools\vp9trace.py FILE...` do the same for VP9's uncompressed headers. `sound.exe decode INPUT OUT` writes a sound
track as reelport decodes it (raw, interleaved), `sound.exe seeks INPUT S1 S2 ...` seeks one after another as a
player does and prints where each lands, and `tools\opus_compare.py [-s] REF.sw OUT.sw` is RFC 6716's
quality check for Opus decoders, written in Python (NumPy). `sound.exe opusbit INPUT.bit OUT --channels N
[--inv|--no-inv]` decodes an RFC 8251 test vector and checks its final range values, and
`tools\opus_vectors.py [VECTOR_DIR]` runs all 12 vectors with their controls (default directory
`work\specs\opus-testvectors\unpacked\opus_newvectors`, results in `work\opusvec\`). Opus's tables are generated
from RFC 6716 by `tools\opus_tables.py`. `SOUND_TRACK=N` picks the sound track `sound.exe` decodes by its number
(MP4 track ID, Matroska TrackNumber, AVI stream number, MPEG transport stream PID, program stream stream_id, times
256 plus the sub-stream number for private stream 1). `avi.exe probe|packets|seeks|fuzz FILE ...` shows how
an AVI file is read (its streams, index and note), its video packets in the player's order, where seeks land,
and runs the AVI fuzz (`fuzz FILE CASES [--seed X] [--cap-mb M] [--fault alloc]`, exit 4 when a case holds more
memory than the cap). `ts.exe probe|packets|frames|es|seeks|fuzz FILE ...` does the same for MPEG transport
and program streams (`frames` and `es` give a sound track's frames, or its elementary stream as FFmpeg's `-c copy`
writes it, LPCM as plain big-endian samples; `--track N` takes a number as `SOUND_TRACK` does, in decimal or
0x hex). `flv.exe probe|packets|frames|es|seeks|sseeks|fuzz FILE ...` does the same for FLV (`frames` and `es`
give the sound tags' data; `fuzz` also counts the messages met by kind). `dsp.exe --old-clock` and `--start-onset` are the stage 8b stretcher's clock accounting
and start, the controls of the sync and dropped-picture checks. See
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

## License

MIT, see [LICENSE](LICENSE).
