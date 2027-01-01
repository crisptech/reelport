# Formats: containers, sound and subtitles

Video decoders are in [video.md](video.md), web and network streams in [streams.md](streams.md), discs in [discs.md](discs.md). reelport reads each format with its own reader, written from the format's specification or public description.

## Sound files and decoders

reelport reads and decodes sound itself:

- **Files**: WAV (RIFF, RF64 and BW64; PCM of 8, 16, 24 and 32 bits, 32- and 64-bit floats, WAVE_FORMAT_EXTENSIBLE
  with its channel mask), [AIFF](https://mmsp.ece.mcgill.ca/Documents/AudioFormats/AIFF/Docs/AIFF-1.3.pdf)
  and uncompressed [AIFF-C](https://mmsp.ece.mcgill.ca/Documents/AudioFormats/AIFF/Docs/AIFF-C.9.26.91.pdf)
  (signed PCM of 1 to 32 bits, including little-endian `sowt`, and 32- and 64-bit big-endian floats),
  native FLAC (with or without an ID3 tag in front), Ogg (RFC 3533: pages checked by their
  CRC, packets across pages, damaged pages skipped, seeking by bisection on the granule position) with Vorbis, FLAC or
  Opus (RFC 7845: pre-skip, end trimming by the last granule position, output gain, seeking 80 ms early), MP3, MP2 and
  MP1, ADTS AAC, AC-3, E-AC-3 and DTS files, and the sound tracks of Matroska/WebM (FLAC, Vorbis, Opus, PCM, AAC, MP3,
  MP2, ALAC, AC-3, E-AC-3, DTS; CodecDelay, SeekPreRoll and DiscardPadding are honoured), MP4 or QuickTime (FLAC,
  Opus, AAC, MP3, MP2, ALAC, AC-3, E-AC-3, DTS; the edit list's start and end are honoured), AVI and MPEG transport
  and program streams.

  CAF files are refused by name.
- **Decoders**: PCM; FLAC from RFC 9639 (every subframe type, fixed orders 0 to 4, linear prediction of orders 1 to
  32, wasted bits, the three stereo decorrelations, 4 to 32 bits, 1 to 8 channels, CRC-8 and CRC-16 checked); Vorbis I
  from the Xiph.Org specification (floor 1, residues 0 to 2, coupling, inverse MDCT through a complex FFT); Opus from
  RFC 6716 with the decoder changes of RFC 8251: SILK (narrow, medium and wide band), CELT and hybrid frames, mono and
  stereo, every frame size from 2.5 to 60 ms, all four packet codes (up to 120 ms a packet), the mode transitions with
  their redundant frames, and up to 8 channels in channel mapping families 0 and 1 (Vorbis order, given out in WAVE
  order).

  Floor 0 Vorbis streams and Opus mapping families other than 0 and 1 (ambisonics, unnamed channels) are refused. MP3,
  MP2, MP1 and AAC (HE-AAC v1 and v2 included) are decoded by reelport's own decoders (see below). AC-3, E-AC-3 and
  the DTS core are decoded by reelport's own decoders, written from the ETSI standards (see below).

- **Lost Opus frames** are concealed: SILK frames as the RFC's reference decoder does, CELT frames by shaped noise
  (the simplest concealment the RFC allows), so a lost CELT frame sounds different for a few frames. In-band FEC data
  is read past, not used to rebuild a lost packet.

- **Opus in MP4** (`Opus` sample entry, `dOps` box) is read as the Opus in ISOBMFF encapsulation (version 0.6.8)
  says: a `dOps` box of a version other than 0 is refused without reading further, the edit list (not the
  PreSkip field, which is informative there) decides where the sound starts and ends, a track with no edit list
  ends where its last sample's duration says, and a seek starts as far back as the `roll` sample group asks
  (or 80 ms, whichever is earlier).
- **Playback**: the sound is mixed to the device's channels (centre and surrounds folded in at -3 dB, LFE
  dropped when the device has none) and resampled to the device's rate by a polyphase windowed-sinc filter
  (flat to 0.01 dB up to 20 kHz between 44.1 and 48 kHz, aliases below -90 dB), then written into the WASAPI
  stream that is the clock: pictures follow the sound device. The device's own format is used and never
  changed. A file with no sound reelport decodes plays against silence.
- **Sound files** (WAV, AIFF, AIFF-C, FLAC, Ogg, MP3, ADTS AAC, and Matroska, WebM or MP4 files with sound and no video, .m4a
  among them) play without a graphics device: the window opens and the sound starts about 30 to 40 ms after
  `rp_quickstart`.

### AAC, MP3 and MP2

reelport reads AAC, MP3 and MP2 itself (the containers, the frames, the tags, the encoder delay and padding,
seeking). It decodes MPEG audio itself too, on every system (`src/sound/mpadec`: layers I, II and III of MPEG-1, MPEG-2
and 2.5, joint stereo in all its forms), and AAC with HE-AAC v1 and v2 (`src/sound/aacdec`).

| Format | Containers | Read by reelport | Decoded by |
|---|---|---|---|
| AAC LC, 8 to 96 kHz, 1 to 8 channels (mono to 7.1) | MP4/M4A (`esds`), Matroska/WebM (`A_AAC`), ADTS (.aac) | AudioSpecificConfig, program config element, edit list, CodecDelay, ADTS headers (7 and 9 octets) | reelport |
| HE-AAC v1 and v2 (SBR, parametric stereo) | same | the configuration (explicit and backward-compatible signalling), or the frames themselves when nothing names it | reelport. Parametric stereo as the standard's baseline decoder plays it: 34 bands are brought to 20 and the phase data is left out |
| MP3 (MPEG-1, 2 and 2.5 layer III), CBR and VBR | .mp3, MP4 (`mp4a`, 0x6B and 0x69), Matroska (`A_MPEG/L3`) | frame sync (also after junk), ID3v2 and ID3v1 (and APE) tags, Xing/Info, LAME and VBRI headers, LAME encoder delay and padding, seeking | reelport |
| MP2 and MP1 (MPEG-1 and MPEG-2 layers II and I), 16 to 48 kHz, mono, stereo, joint stereo, dual channel | .mp2, .mp1, .mpa, MPEG program streams (.mpg, .vob) and transport streams (.ts), Matroska (`A_MPEG/L2`, `A_MPEG/L1`), AVI, MP4 (0x6B and 0x69) | frame sync, the layer's own bit rates and frame sizes, Matroska's CodecDelay, seeking | reelport (both channels of a dual-channel stream are played) |

- **Gapless**: the length played matches FFmpeg's on every test file. MP3 with a LAME tag starts 529 samples
  after the tag's encoder delay and ends at its padding, as FFmpeg does; MP3 without a tag is played whole.
  Where FFmpeg differs from what a file says (it misses the Info tag of an MP3 with junk before its first
  frame), the file's own fields decide.
- **Duration**: from the frame count of the Xing, Info or VBRI header, the MP4 or Matroska headers, or, for
  files that have none (every ADTS file, MP3 without such a header), from counting the frames at open (the
  first 8 MB, about 7 minutes of AAC at 160 kbit/s; a longer file is estimated from the average frame size
  there).
- **Refused with a message**: AAC object types other than LC (with or without SBR and PS), AAC with 960-sample frames,
  and free-format MP3, MP2 and MP1.
- **Media Foundation isn't needed** for any of these: they play on the N and KN editions of Windows and on Linux with
- **How the layouts were worked out**: the MPEG standards are paid and were not at hand, so the MP3, AAC and MP4
  layouts were inferred black-box from files FFmpeg writes and from FFmpeg's reading of them, and the MPEG audio
  tables by handing made-up frames to FFmpeg and to Windows' decoder. No decoder's or muxer's source was read.
- **Gaps**: the iTunes gapless tag (`iTunSMPB`) is not read (the edit list is); a jump of more than 64 MB in an MP3
  file without a frame index lands by the Xing table of contents, so it is close but not sample-exact; an ADTS file,
  or an MP3 without a Xing, Info or VBRI header, longer than 8 MB has an estimated duration.

### ALAC (Apple Lossless)

reelport reads and decodes ALAC itself (the magic cookie, the MP4, QuickTime and Matroska tracks, the edit list,
seeking and the packets). Its output is integer PCM and stays integer all the way to the mixer, so the samples are
the ones that were encoded. 

| Format | Containers |
|---|---|
| ALAC 16, 20, 24 and 32 bits (20 bits not tested, for want of an encoder), 1 to 8 channels, 8 to 384 kHz | MP4/M4A (`alac` sample entry and box), QuickTime .mov (the box inside `wave`), Matroska (`A_ALAC`) |

- **Packets Windows' decoder drops**: it gives nothing for some packets FFmpeg's encoder writes (full-scale runs
  that end in silence), because the two disagree on one rule of the entropy coder. reelport reads a packet by
  Apple's rule and, when it doesn't end where it should, by FFmpeg's. A packet that is really damaged is silence of
  its own length, so the ones after it keep their places, and it is counted (`sound.exe` `bad_frames`).
- **Channel order**: ALAC's own order (centre first) is put in WAVE order, with the matching channel mask.
- **Seeking** lands on the packet that holds the target (ALAC packets stand alone, so no pre-roll) and the samples
  from the target on are exact (575 of 575 seeks in the 111 files). In Matroska, whose block times are rounded to the millisecond, the packets are put
  back on their 4096-sample grid.
- **Refused with a message**: CAF files (Apple's Core Audio Format: "CAF (Core Audio Format) files are not
  supported", by name, as its specification is not at hand), a magic cookie that is short or has impossible
  fields (version, depth, channels, packet length, rate), and an `alac` box of a version other than 0.
- **Gaps**: a channel layout box (`chan`) other than ALAC's default layout for the channel count is not applied;
  CAF is refused.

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
- **Gaps**: DTS ADPCM and high-frequency VQ (refused, above); DTS termination frames with a partial subsubframe;
  DTS's embedded downmix coefficients are not used (the player's mixer folds DTS down); E-AC-3 substreams of
  other programmes are skipped; only DTS-HD's core plays (no XLL, XBR, X96 or LBR).

## Video containers

### AVI

The AVI reader is written from Microsoft's AVI RIFF File Reference (AVIMAINHEADER, AVISTREAMHEADER, AVIOLDINDEX,
AVISUPERINDEX, AVISTDINDEX, BITMAPINFOHEADER, WAVEFORMATEX and WAVEFORMATEXTENSIBLE, MPEGLAYER3WAVEFORMAT). It
reads classic AVI (one RIFF list, the `idx1` index, offsets from the `movi` list or from the file's start) and
OpenDML (the `AVIX` lists after the first, each stream's `indx` super index with its standard or field index
chunks, the `dmlh` frame count), so files over 1 GB and over 4 GB play and seek.

- **Video**: H.264 (`H264`, `X264`, `AVC1` and the other common codes), Annex B byte streams or length-prefixed,
  decoded on the graphics card. AVI keeps only decoding times, so the presentation times are worked out from each
  picture's order count from the last IDR picture (B-frames and packed streams play in the right order). The picture
  rate is the stream's time scale times the commonest step between chunks that hold a picture, so a file whose time
  scale is finer than its pictures plays at its picture rate.

  Pictures with B-frames show as late as the stream reorders (its SPS says how many pictures), where FFmpeg places
  them, and a stream's `dwStart` places its sound as well as its video. MPEG-4 Part 2 (DivX, Xvid and the like) is
  recognised and named; it plays through FFmpeg when its path is set. Other video codecs are named in the message.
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
  256 MB are refused).

### MPEG transport streams and program streams

The MPEG reader is written from ITU-T H.222.0 (08/2023). It reads:

- **Transport streams** (.ts, .mts, .m2ts): 188-octet packets and the 192-octet M2TS form (told apart by the spacing
  of the sync bytes; the 4 leading octets are skipped), the PAT and every PMT (sections checked by their CRC_32), PES
  packets put back together per PID, the PCR and the PTS and DTS with their 33-bit wrap (a file whose time stamps pass
  2^33, 26.5 hours, plays and seeks across it). The first program plays; the others are listed in the media info as
  tracks named "program N".

  Stream types: H.264 (0x1B), HEVC (0x24), AAC in ADTS (0x0F), MPEG audio (0x03, 0x04), and AC-3, E-AC-3 and DTS as
  broadcasters and FFmpeg mark them (0x81, 0x87, 0x82, or 0x06 with a registration or AC-3/E-AC-3 descriptor); the
  codec is checked against the data when the file opens.
- **Program streams** (.mpg, .mpeg, .vob): pack headers, the system header, the program stream map when there is
  one, PES packets by stream_id, and private stream 1 sub-streams by their number: AC-3 (0x80 to 0x87), DTS
  (0x88 to 0x8F) and DVD LPCM (0xA0 to 0xA7; 16 and 24 bits, up to 8 channels, 48 and 96 kHz).
- **Video**: H.264 and HEVC Annex B streams and MPEG-2 video, cut into access units by the standards' own rules
  (MPEG-2: at a sequence header, group of pictures header or picture after a picture's slices, the two fields of a
  frame kept together, each with the time stamp of the packet its picture starts in). Pictures whose PES packet
  carries no PTS are placed by their picture order, and an HEVC keyframe without one after its leading pictures.

  **Seeking** has no index to use: it bisects the file on the time stamps and lands on the last keyframe at or before
  the target (the video's own keyframe test: an IDR picture, an HEVC IRAP picture, an MPEG-2 I picture). The duration
  is the program's last time stamp less its first, plus a picture.
- **Sound**: MPEG audio of every layer (MP1, MP2, MP3; stream types 0x03 and 0x04, stream_id 0xC0 to 0xDF) is
  told apart by its frame headers (see "AAC, MP3 and MP2").
- **MPEG-1 system streams** (VCDs, old .mpg files) are read the same way, with their own pack and packet headers.
- **Refused with a message**: MPEG-4 Part 2 (FFmpeg plays it), AAC in LATM (stream type 0x11: LATM is defined in
  ISO/IEC 14496-3, which reelport is not written from) and 20-bit DVD LPCM.
  The rest of the file still plays when one stream is refused.
- **Damaged files**: junk before the first packet is skipped, a lost sync is found again, continuity counter gaps,
  packets flagged with a transport error, PES packets cut short and a file that ends inside a packet are counted,
  and `rp_media_json`'s `note` says what was found ("damage found: 38 continuity counter gaps (packets lost);
  damaged pictures and sound frames are skipped (the video to the next keyframe)"). A damaged picture is never
  handed to the decoder: the video waits for the next keyframe (and an HEVC CRA picture's RASL pictures are left
  out). A program stream's packet followed by junk is taken as cut into.
- **Blu-ray LPCM** (stream type 0x80 in a transport stream, as Blu-ray discs and tsMuxeR write it): each PES packet
  holds one frame, a 4-octet header (the payload's length, the channel assignment, 48, 96 or 192 kHz, 16, 20 or 24
  bits) then big-endian samples in groups of the coded channels. Mono to 7.1 in the 10 assignments Blu-ray defines; an
  odd channel count carries a silent padding channel, which is left out.

  The muxers write the channels front left, front right, centre, then the surrounds (left, the two back ones, right)
  and the low-frequency channel last; they come out in WAVE order (the channel masks of FFmpeg's mono, stereo, 3.0,
  3.0(back), 4.0, quad(side), 5.0(side), 5.1(side), 7.0 and 7.1). 20 bits are carried in 3 octets and the 4 bits below
  them left out. A frame whose header is damaged or reserved is skipped. Header fields from the patents US7746751B2
  and WO2015050001A1; the order within a group from the clips two muxers write (the patents name each assignment's
  channels, not their order).
- **DVD LPCM** keeps 24 bits in units of four sample values (the high 16 bits of each, then the low 8). FFmpeg's
  24-bit packets do not hold whole units (2010 octets each for stereo, 1998 for 5.1); after a seek or a loss the unit
  boundary is found again from the samples (where the high words change least from one sample to the next), and with
  the packet starting on a sample that also settles which channel comes first. Until that is clear (silence) the
  samples are left out.

  FFmpeg's LPCM time stamps run off its samples (stereo 24 bits: a 336-sample step for packets of 335 samples), so
  LPCM plays its samples one after another and only a seek or a loss is placed by the time stamp, as FFmpeg does.

### FLV

The FLV reader is written from the FLV specification 10.1 (Annex E, the FLV file format) and Enhanced RTMP v1
(its FourCC video tags). It reads:

- **The file**: the header (its DataOffset checked against where the first tag really is), the tags with their
  back-pointers, the 24-bit time with its extended octet, and the script data (AMF0: numbers, booleans, strings,
  objects, ECMA and strict arrays, dates, long strings, nested at most 32 deep). `onMetaData` gives the duration,
  the picture size and rate and the strings that become the media info's tags. Times are counted from the first
  sound or picture shown (see [Times](session-interface.md#times)), so a live recording that starts at 2 minutes plays from 0.
- **Video**: H.264 (CodecID 7: the AVCDecoderConfigurationRecord, then NAL units with their composition time, so
  B-frames show in the right order), and by Enhanced RTMP FourCC HEVC (`hvc1`), AV1 (`av01`) and VP9 (`vp09`),
  all decoded on the graphics card. A colorInfo metadata tag is skipped.
- **Sound**: AAC (its AudioSpecificConfig, then raw frames) and MP3 (SoundFormat 2 and 14), decoded
  as in MP4, and linear PCM (SoundFormat 0 and 3, 8 and 16 bits, mono and stereo). A
  file with sound and no video plays as a sound file.
- **Seeking** lands on the last keyframe at or before the target. The `keyframes` object some writers put in
  `onMetaData` (its `times` and `filepositions`; not part of the specification) is used only when it holds up: arrays
  of the same length, times not going back, positions inside the file, and its first, middle and last entries pointing
  at keyframes of their times (FFmpeg points an HEVC or VP9 entry at the colorInfo tag just before the keyframe, which
  counts). Without one, or when it does not match, the file is bisected on the tag times and read on to the keyframe.

  The duration comes from the last tags' times (a cut or live file plays what is there).
- **F4V** files are MP4 files (`ftyp` brand `f4v `) and play through the MP4 reader.
- **Refused with a message**: Sorenson H.263, Screen Video and Screen Video 2, On2 VP6 and VP6 with alpha, an
  Enhanced RTMP FourCC reelport does not decode (`avc3` included), ADPCM, Nellymoser (8 and 16 kHz), G.711 A-law
  and mu-law, Speex, device-specific sound, SoundFormat 9 (reserved in 10.1; FourCC sound came after Enhanced
  RTMP v1), encrypted files (Annex F). When one track is refused the other still plays.
- **Damaged files**: a tag whose header does not hold up is skipped and the chain of tags found again (the next place
  where a tag header, its back-pointer and the tag after it agree); a wrong back-pointer is passed over when a valid
  tag follows; a wrong DataSize is put right from the next tag's back-pointer; a file that ends inside a tag plays up
  to it. A whole tag taken out leaves a valid file, so for H.264 the frame numbers are followed (7.4.3): a missing
  reference picture is found by the gap.

  After any of these the video waits for the next keyframe, and `rp_media_json`'s `note` says what was found ("2 wrong
  back-pointers (the tags kept), the file ends 590 octets into a tag (cut short)"). Every size read from the file is
  checked before anything is allocated by it (script data over 4 MB is left out, a resynchronisation looks at most 32
  MB ahead).
- **Not done yet**: a sequence header that changes inside the file is counted, not applied (the first one stays);
  time stamps written without the extended octet that wrap at 2^24 ms (4.7 hours) are not followed across the
  wrap; Enhanced RTMP's later versions (FourCC sound, several tracks) are not read.

### Matroska and WebM

The Matroska reader is written from IETF RFC 9559. It reads the EBML header, the Segment with its SeekHead, Info
(timestamp scale, duration) and Tracks (every track's codec ID and private data, the video fields: size,
cropping, interlacing, colour; the audio fields: sampling rate, channels, bit depth), and the Clusters with SimpleBlocks and BlockGroups in all four lacing modes (none, Xiph, EBML, fixed
size), as playback reaches them: a long film is not indexed when it opens.

Seeking uses the file's Cues. A file without Cues (a live recording, say) is seeked by scanning the Clusters'
element headers from the nearest keyframe seen so far, which reads more of the file on a long jump forward.
Clusters of unknown size are read too. Refused with a message: element sizes beyond their parent or the file,
IDs longer than 4 octets or sizes longer than 8, unknown sizes outside the Segment and Clusters, more than 128
tracks, header elements over 64 MB, compressed or encrypted tracks (ContentEncoding) and interlaced video other
than MPEG-2 (which reelport deinterlaces itself).

MP4 files give their HEVC (`hvc1`, `hev1`), VP9 (`vp09`) and AV1 (`av01`) tracks as well.

Chapters, tags and track names: from Matroska, the default edition's Chapters (hidden and disabled chapters left
out), the segment's Tags, Info's Title and each track's Name and language (LanguageBCP47, or Language); from MP4,
the movie's duration, each track's `mdhd` language and `udta/name`, iTunes-style `ilst` tags, and chapters from a
`tref/chap` text track or else a Nero `chpl` box; from FLAC, Vorbis and Opus, their comments. A damaged Chapters or
Tags element is left out and the file still plays.
`rp_media_json` gives all of it, with every track's codec, format and whether it plays (and why not).

## Subtitle files

`subs::read` (C: `rp_subs_read`, Python: `reelport.read_subtitles`) reads text subtitle files into timed cues:
**SubRip (.srt), WebVTT (.vtt), ASS and SSA, SAMI (.smi), TTML and DFXP, YouTube's SBV, SubViewer 2, MicroDVD, MPL2
and LRC lyrics**. Each reader is written from the format's public description. The format is told from the text, not
the file name. Each cue has its start and end in milliseconds, its text without markup (lines joined by `\n`), the
text as written, and the placement written beside the times (WebVTT cue settings, SubRip's `X1:` box, TTML's region).

ASS and SSA keep the whole script for drawing: the info lines, typed styles (SSA's decimal colours and alignment
turned into ASS's) and each event's layer, style, name, margins and effect.
- **Text encodings:** a byte order mark (UTF-8, UTF-16 LE and BE), UTF-16 without one, UTF-8, then a legacy
  Windows code page: the one given, or a guess among 1250 to 1258, KOI8-R, 874, 932, 936, 949 and 950. The
  guess scores each page's reading: the letters its languages use count for it; symbols, mixed scripts inside
  a word, runs of accented letters and Thai marks out of order count against it. Icelandic text reads as Turkish (1254); give the page for it.
- **Damaged files** are read as far as they make sense: SubRip blocks without numbers or blank lines, lines
  ending in CR only or in CR CR LF, open MicroDVD and MPL2 ends (to the next cue), hours over 99. What is not
  subtitles is turned down with a reason, never a panic.
- **Frame-counted MicroDVD** takes the file's `{1}{1}fps` line, else the video's rate given by the host, else
  23.976 (`fps_assumed` says so); 23.976, 29.97 and 59.94 are read as n/1001.

### Subtitle tracks inside media files

The probe and the track list name every subtitle track (kind `subtitle`, with `language`, `default` and `forced`) by
the codec names ffprobe uses: `subrip`, `ass`, `webvtt`, `dvd_subtitle`, `hdmv_pgs_subtitle`, `dvb_subtitle` in
Matroska and WebM; `mov_text` (tx3g) in MP4 and QuickTime; `dvb_subtitle` (stream type 0x06 with a subtitling
descriptor, whose language is used) and `hdmv_pgs_subtitle` (0x90) in transport streams; `dvd_subtitle` (private
stream 1, sub-streams 0x20 to 0x3F) in program streams; `xsub` in AVI. The text tracks of Matroska, WebM, MP4 and
QuickTime files are playable, and so are the picture tracks of every container above: `rp_select_track` with
`RP_TRACK_SUBTITLE` shows one (see below).

`rp_subs_track` (Python: `reelport.read_subtitle_track`) reads the cues of a text track: SubRip, ASS and SSA (the
script from its CodecPrivate) and WebVTT in Matroska, and tx3g in MP4 and QuickTime.

### Shown while playing

`rp_subs_load` (Python: `Player.load_subtitles`) shows a subtitle file over the video, and `rp_select_track` with
`RP_TRACK_SUBTITLE` a track of the file itself (read on a thread of its own; 0 turns subtitles off). It works
the same in a window and in frames for the host. `rp_subs_delay` (Python: `Player.set_subtitle_delay`) shows subtitles a number of ms later or sooner, and `rp_subs_lift` (Python: `Player.set_subtitle_lift`) keeps them above the host's controls at the bottom of the window (moved up only as far as they need, without being drawn again).

- **ASS and SSA** are drawn as libass draws them: override tags, wrapping, collisions, karaoke, clips, drawings,
  animations, fades, moves and 3D turns.
- **Every other format** is drawn in reelport's own look: Segoe UI Semibold, white, with a soft dark halo and a
  faint shadow, no box, set well above the bottom. Sizes follow the picture's height.
- **Scripts that need shaping** (Hindi, Bengali, Tamil, Thai, Khmer, Burmese and others) go through typeport to the
  system's own engine: DirectWrite on Windows, HarfBuzz on Linux. Arabic letters are joined, and Arabic and Hebrew put
  in right-to-left order, by reelport (`src/subs/scripts.rs`). Text without spaces wraps between words where the system has ICU, as Windows does.
- **Picture subtitles** are shown as they were made: Blu-ray (PGS) in Matroska, M2TS and transport streams and as
  `.sup` files; DVD subpictures in Matroska (VobSub), VOB and other program streams and as VobSub `.idx` and
  `.sub` pairs (load either file); DVB in Matroska and transport streams; DivX XSUB in AVI. Pictures made for
  another frame size are scaled to the picture smoothly. A VobSub file's palette is used, else the usual DVD one.
- **Timing:** each subtitle is on the picture its time says (start <= t < end). Overlays are drawn ahead of the
  pictures by a thread of their own, at the size the picture is shown at, and laid over it by the graphics card.
  One overlay serves every picture until something changes. When a picture's overlay is not ready yet (after a
  seek), the picture waits for it rather than show without it.
