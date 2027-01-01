# Video decoding

What plays where, and what each decoder covers. Numbers are in [measured.md](measured.md), how each was checked in [how-it-is-tested.md](how-it-is-tested.md).

## Who decodes what

| codec | graphics card (D3D11VA) | reelport's own processor decoder |
|---|---|---|
| H.264 | yes | used where the card can't decode |
| HEVC (Main, Main 10) | yes | used where the card can't and no FFmpeg path is set |
| AV1 (Main, 8 and 10 bits) | yes | used where the card can't and no FFmpeg path is set; always for monochrome without FFmpeg |
| VP9 (profiles 0 and 2) | yes | used where the card can't and no FFmpeg path is set |
| MPEG-2 (4:2:0) | yes | MPEG-1, 4:2:2 and cards without MPEG-2 decoding |
| VP8 | no | the default |
| Motion JPEG | no | the default |
| ProRes | no | the default |

On Linux everything is decoded on the processor. MPEG-4 Part 2, WMV, DV, DNxHR and the like need [FFmpeg](#ffmpeg-for-the-rest). Flag 2048 asks for software decoding.

## On the graphics card

Decoded pictures stay on the card from the decoder to the screen. Pictures are shown on the vertical blank against the sound device's clock. Interlaced MPEG-2 is deinterlaced on the card by the Direct3D 11 video processor into one picture a field (50 a second for a PAL DVD); progressive MPEG-2 is never deinterlaced.

### HEVC on the graphics card

HEVC Main and Main 10 (4:2:0, 8 or 10 bits) are decoded through D3D11VA with the short slice format. reelport
reads the parameter sets (with scaling lists), the slice headers as far as the reference picture set, works out
picture order counts, the reference picture sets and their marking, and the output order (ITU-T H.265 clauses
8.3.1, 8.3.2 and C.5.2), and hands the accelerator its picture parameters. Leading pictures that cannot be
decoded after a seek to an open-GOP keyframe (RASL pictures) are skipped, as the standard says.

10-bit pictures are decoded into P010 surfaces and stay 10-bit up to the shader, which converts them to RGB in
floating point with the stream's matrix and range; the swap chain is 8 bits per channel (B8G8R8A8), so the
result is rounded to 8 bits there, without dithering. There is no HDR output yet.

Refused by name: 4:0:0, 4:2:2 and 4:4:4, other bit depths (the range extensions), a picture size that changes
inside the stream, and streams whose graphics card offers no HEVC decoding. What the card refuses goes to
reelport's own HEVC decoder or FFmpeg ([the software HEVC decoder](#the-software-hevc-decoder)).

### AV1 on the graphics card

AV1 Main profile (4:2:0, 8 or 10 bits) is decoded through D3D11VA. reelport reads the open bitstream units, the
sequence header (from the `av1C` record or Matroska's CodecPrivate, or in the stream), the uncompressed frame headers
with the state they depend on in the eight reference slots (order hints, frame sizes, loop filter deltas,
segmentation, global motion, film grain), the set frame refs process and the tile groups, written from the AV1
specification; the graphics card does the rest. Each temporal unit shows one frame: a frame decoded now, or one
decoded earlier and shown again (`show_existing_frame`).

Decoding can start at any key frame, so a seek starts at the key frame at or before the target.

Superres (frames coded narrower and widened), loop restoration, CDEF, quantiser matrices, segmentation, delta
q and delta loop filter, several tiles in one or several tile groups, odd picture sizes and film grain decode.
Film grain is applied by the graphics card; on an Intel UHD 770 its pattern differs from FFmpeg's.

Refused by name: profiles 1 and 2 (4:4:4 and 4:2:2), spatial layers and a picture size or bit depth that changes
inside the stream. Monochrome AV1 and graphics cards without AV1 decoding (WARP, older cards) hand the file on
([the software AV1 decoder](#the-software-av1-decoder) says where).

### VP9 on the graphics card

VP9 profile 0 (8 bits) and profile 2 at 10 bits, 4:2:0, are decoded through D3D11VA, in WebM, Matroska and MP4
(`vp09`). reelport splits superframes into their frames, reads each uncompressed header with the state it depends on
(the eight reference slots' sizes and formats, loop filter deltas and segmentation features carried from frame to
frame, whether the previous frame's motion vectors may be used), written from the VP9 bitstream specification, and
hands the accelerator the picture parameters of Microsoft's DXVA specification for VP8 and VP9 with the whole frame;
the graphics card reads the compressed header and the tiles.

Hidden frames (alternate references in superframes) are decoded and not shown, a frame shown again
(`show_existing_frame`) is shown from its slot, and a picture that gets smaller at a key frame is decoded into the
same surfaces (as the DXVA document allows) and drawn at its own size. Not tested on real streams: frames shown again,
intra-only frames and a size change between references (the accelerator scales the references; reelport passes each
reference's size).

Refused by name: profiles 1 and 3 (4:4:4, 4:2:2, 4:4:0), 12 bits, a bit depth that changes inside the stream, and
a picture larger than the first one (or than the container's size). A graphics card without VP9 decoding hands the
file on ([the software VP9 decoder](#the-software-vp9-decoder) says where).
The RTX 4060 offers no VP9 decoding for very small pictures (96x56 here: no decoder configuration); the Intel
UHD 770 decodes them.

## On the processor

### The software H.264 decoder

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
Damaged streams give an error or concealed pictures, never a crash. Monochrome, 4:2:2, 4:4:4 and more than 8 bits
are refused when the file is opened, so FFmpeg plays them when its path is set (the probe says the last three aren't
playable).

### The software VP8 decoder

Decodes VP8 (WebM and Matroska; RFC 6386, written from its prose and the reference decoder printed in it): key and
inter frames, 1 to 8 token partitions, segmentation with its map kept from frame to frame, the normal and the simple
loop filter with their reference and mode deltas, the golden and altref frames with their sign bias and hidden frames,
probability updates and the probabilities kept for one frame, the bilinear and full-sample variants (profiles 1 to 3)
and any picture size. The scale fields of a key frame are read and left to the display, as FFmpeg does.

Pictures are planar 4:2:0, copied to the renderer's texture as FFmpeg's are; alpha (a second stream in WebM) is
dropped. Vector code (SSE2, SSSE3 for motion compensation, AVX2 for the loop filter when the processor has it) with
scalar versions the tests compare it against. Frames are decoded on 4 worker threads while the player is behind (a
seek on its way to its frame, or fewer than 2 pictures waiting to be shown), each waiting only for the rows of its
references its motion vectors reach; while it keeps up, one at a time on the player's own thread.

Damaged streams give an error, never a crash.

### The software VP9 decoder

Decodes VP9 (WebM, Matroska, MP4; written from the VP9 Bitstream and Decoding Process Specification v0.6): profiles 0
and 2 (8 and 10 bits, 4:2:0), superframes, key, inter and intra-only frames, frames shown again, tile columns and
rows, every partition, intra and inter mode, motion vector prediction with the previous frame's vectors, compound
prediction, the four interpolation filters and scaled references, the DCT, ADST and WHT transforms from 4x4 to 32x32,
segmentation, the loop filter with its deltas, and the backward adaptation of the probabilities. Profiles 1 and 3 and
12 bits go to FFmpeg.

Pictures are planar 4:2:0 (P010 for 10 bits), copied to the renderer's texture as FFmpeg's are; alpha (a second stream
in WebM) is dropped, as for VP8. Vector code (SSE2 and AVX2 when the processor has it) for the inter filters,
transforms and loop filter, with scalar versions the tests compare it against.

The tile columns of a frame are decoded on up to 4 threads (at most the processor's) while the player is behind (a
seek on its way to its frame, or fewer than 2 pictures waiting to be shown), and on the player's own thread while it
keeps up. A picture larger than 8192 x 4352 is refused before anything is allocated for it, and damaged streams give
an error, never a crash.

Who decodes VP9: the graphics card; where it can't, FFmpeg when its path is set; else reelport's decoder, so a VP9 file plays on any graphics card with or without FFmpeg. Flag 2048 takes reelport's decoder straight away.

### The software AV1 decoder

Decodes AV1 (WebM, Matroska, MP4; written from the AV1 Bitstream & Decoding Process Specification with its errata):
the Main profile at 8 and 10 bits, 4:2:0 and monochrome (shown grey), every frame type, frames shown again, tiles,
64x64 and 128x128 superblocks, every partition, every intra mode (directional with the edge filter and upsampling,
smooth, Paeth, chroma from luma, palette, intra block copy, filter intra), inter prediction (single and compound:
average, distance, wedge and difference weighted; inter-intra; overlapped blocks; local warp and global motion; the
eight-tap and dual filters; scaled references), motion vector prediction with the projected motion field, the
transforms from 4x4 to 64x64, quantizer matrices, segmentation, delta q and delta loop filter, the loop filter, CDEF,
loop restoration (Wiener and self-guided), superres and film grain (added to the picture shown, as FFmpeg's decoders
add it; the reference frames keep the frame without it).

The High and Professional profiles (4:4:4, 4:2:2, 12 bits) and large scale tiles go to FFmpeg. Pictures are planar
4:2:0 (P010 for 10 bits), copied to the renderer's texture as FFmpeg's are. Vector code (SSE2 and AVX2 when the
processor has it) for the inter filters, transforms and CDEF, with the specification's forms the tests compare it
against. The decoder works on a thread of its own, up to 3 temporal units ahead, so a frame that takes longer than its
time to decode doesn't hold up the pictures already waiting to be shown.

Tiles, the loop filter, CDEF and loop restoration (in rows) and film grain (in stripes) run on up to 4 threads (at
most the processor's) while the player is behind (a seek on its way to its frame, or fewer than 3 pictures waiting to
be shown), and on one thread while it keeps up; on the way to a seek's frame, frames nothing refers to are not decoded
and no grain is added. A picture larger than 8192 x 4352 is refused before anything is allocated for it, and damaged
streams give an error, never a crash.

Who decodes AV1: the graphics card (not monochrome: the cards' decoders take 4:2:0 only); where it can't, FFmpeg when its path is set; else reelport's decoder, so an AV1 file plays on any graphics card. Flag 2048 takes reelport's decoder straight away.

### The software HEVC decoder

Decodes HEVC (H.265; MP4, Matroska and raw Annex B; written from Rec.

ITU-T H.265 (01/2026)): the Main, Main 10 and Main Still Picture profiles, 4:2:0 and monochrome (shown grey) at 8 to
10 bits, I, P and B slices, every coding, prediction and transform unit size (asymmetric partitions included), every
intra mode, merge and AMVP motion vector prediction with temporal candidates, the 8-tap and 4-tap interpolation
filters, default and explicit weighted prediction, reference picture lists with modification, long-term references,
scaling lists, transform skip, sign hiding, lossless coding units, PCM, constrained intra prediction, several slices
and dependent slice segments, wavefronts and tiles, deblocking and SAO, and the decoded picture buffer's output order
(RASL pictures after a starting CRA are skipped, as the standard says).

Refused by name, for FFmpeg to play: 4:2:2 and 4:4:4, more than 10 bits, the range extension and screen content tools,
more than one layer, separate colour planes and field pictures. Pictures are planar 4:2:0 (P010 for 10 bits), copied
to the renderer's texture as FFmpeg's are. Vector code (SSE2, and AVX2 when the processor has it) for the
interpolation filters, weighted prediction, SAO's edge offsets and the inverse transforms, with plain forms the tests
compare it against. The decoder works on a thread of its own, up to 3 samples ahead.

The rows of a wavefront picture and the tiles of a tiled one are decoded on up to 4 threads (at most the processor's),
with deblocking and SAO in bands of rows, while the player is behind (a seek on its way to its frame, or fewer than 3
pictures waiting to be shown), and on one thread while it keeps up. A picture larger than 8192 x 4352 is refused
before anything is allocated for it, and damaged streams give an error or a picture patched from its reference, never
a crash.

Who decodes HEVC: the graphics card; where it can't (a card without an HEVC decoder, or a stream it refuses), FFmpeg when its path is set; else reelport's decoder. Flag 2048 takes reelport's decoder straight away.

### MPEG-2 on the processor

`src/soft/mpeg2`, written from ITU-T H.262 (ISO/IEC 13818-2), and from its Annex D for what differs in MPEG-1: frame and
field pictures, frame, field, 16x8 and dual prime predictions, concealment vectors, both coefficient tables and scans,
4:2:0 and 4:2:2, MPEG-1 but for its D pictures. A picture's rows are shared out to as many as 4 threads while the player
is behind (MPEG-1's slices may span rows, so it stays on one). Lost or damaged parts are taken from the picture before.

Interlaced frames are shown a field at a time. A line between a field's own is taken from the fields before and after as
far as nothing moves there, and from the lines above and below, along the edge they show, as far as something does.

### Motion JPEG

`src/soft/mjpeg.rs`, written from ITU-T T.81 (JPEG) and T.871 (JFIF): 8-bit baseline and extended pictures in grey,
4:2:0, 4:2:2, 4:4:4, 4:4:0 and 4:1:1, with restart intervals, and with the standard's own tables where a film leaves
them out, as AVI allows. Progressive, lossless, arithmetic-coded, 12-bit and RGB pictures are refused (FFmpeg takes
them). A chunk of two pictures is an interlaced frame, a JPEG a field: it goes through the MPEG-2 decoder's
deinterlacer and is shown a picture a field, in the order stored.

Which field has the upper lines is told from the pictures (`src/soft/topfield.rs`): in parts that stand still, a line
of the second field is more like the first field's next line or more like its last one. Nine frames from three places
in the film are asked at opening. The film's AVI1 marker decides when nothing stands still, and for films read from
the web: programs disagree about what the marker means, and the wrong field makes every edge jagged. No film from a
real capture card has been tried yet.

Every picture is a keyframe, so a seek decodes one picture. Levels are full, or 16 to 235 where the pictures say so in
a comment (`CS=ITU601`, as FFmpeg writes it). Colours are averaged to 4:2:0, or for 4:2:2 kept line by line until the graphics card's format halves them. A JPEG track beside
another video track (a poster, chapter pictures) is not taken for the film.

### ProRes

`src/soft/prores.rs`, written from SMPTE RDD 36:2022, Apple's public description of the bitstream: 422 Proxy, LT, 422
and HQ (4:2:2 in 10 bits), 4444 and 4444 XQ (4:4:4 in 12), any slice size, custom matrices, in QuickTime and MP4
(`apco`, `apcs`, `apcn`, `apch`, `ap4h`, `ap4x`) and Matroska (`V_PRORES`). The transform is in single precision, the
same with and without AVX2 to the last bit. Progressive pictures are shown in 10 bits with the colours halved to
4:2:0. Interlaced ones go through the MPEG-2 decoder's deinterlacer, a picture a field, in 8 bits with the two bits
less spread over neighbouring pixels.

The alpha channel of 4444 is passed over. The matrix and the light curve (PQ, HLG) are the container's, or else the
frame header's.

Every picture is a keyframe, so a seek decodes one picture. Rows of macroblocks go to up to four threads after a jump, and
while playing to as many as keep up with half the time to spare: one for 1080p, three or four for 4K HQ.

## FFmpeg for the rest

`rp_set_ffmpeg(path)` (Python: `reelport.set_ffmpeg(path)`) gives reelport the path of `ffmpeg.exe`, for every
session from then on. A file whose container reelport can't read, or whose video or sound track it can't decode
(no reader, no decoder of its own, or a graphics card without one), then plays through FFmpeg:

- FFmpeg decodes only that track, in a process of its own (a video track and a sound track each have one), started
  with no console and no window and put in a job object: it ends with the file, the session, or the host process.
  Pictures come through a pipe that holds a whole picture (1 to 16 MB) as YUV4MPEG: planar 4:2:0, 8-bit, or 10-bit for
  deeper video (FFmpeg turns other layouts, 4:2:2 and 4:4:4 among them, into that), handed over from FFmpeg's decoder
  with no encoder copying them.

  FFmpeg's `showinfo` filter writes each picture's time and colour to its error output before the picture goes out.
  reelport interleaves the chroma on the way into its NV12 or P010 texture and shows the pictures on the sound's
  clock. Sound comes as 32-bit float in Matroska (1 MB pipe), read with reelport's own Matroska reader, front to back.
- Interlaced video (as ffprobe's field order says) is deinterlaced with bwdif, a picture a frame; progressive
  video is never filtered; alpha is dropped. FFmpeg gets as many threads as the file's size, rate and
  codec call for (1 for most 1080p files, 3 for 2160p30 DNxHR, at most 8), since each thread holds
  pictures of its own.
- Times are the file's own (FFmpeg keeps them, `-copyts`), counted from the file's start as everywhere in
  reelport. A seek starts FFmpeg again a little before the time (0.1 s, at least 2.5 frames) and passes over the
  pictures before it, so the deinterlacer sees the frames before as when playing from the start, and the first
  picture shown is the frame at the time asked. Where FFmpeg's own seek lands after the time (MPEG program and
  transport streams, by up to 0.3 s), it is started 1, 3 and 10 s earlier, then from the start, and the start
  that worked is kept for the next seeks.
- Track lists, lengths and chapters come from reelport's own reading of the file, else from ffprobe beside
  ffmpeg.exe. Tracks FFmpeg decodes say `"ffmpeg": true` in the JSON (Python: `Track.ffmpeg`), and `rp_stats`
  names FFmpeg's decoder.
- Files reelport plays itself never go through FFmpeg, whether its path is set or not.

With no path set, such a file stops with `RP_E_NEEDS_FFMPEG` (-11), its text saying FFmpeg may play it; a host
can offer to install FFmpeg and open the file again. `rp_probe_json` still reads what reelport can and says the
same in the track's `why`.

## Display shape

Some video is stored with pixels that aren't square and is meant to be shown wider or narrower than its stored size:
a PAL DVD is stored 720 x 576 and shows 16:9 (1024 x 576), an NTSC DVD 720 x 480 (853 x 480), HDV 1440 x 1080
(1920 x 1080), a VCD 352 x 240 (417 x 240), and many Xvid and DivX files a few pixels off square. reelport shows
every video at its display shape: in the window, in full screen, in frames for the host and in timeline pictures.

The shape of one stored pixel (the sample aspect ratio) comes from:

- **MP4 and QuickTime**: the sample entry's `pasp` box.
- **Matroska and WebM**: `DisplayWidth` and `DisplayHeight` (any `DisplayUnit`), applied after `PixelCrop`; a track
  with neither has square pixels, as RFC 9559 says.
- **H.264 and HEVC streams**: the VUI's `aspect_ratio_idc` (the 16 sizes of Table E-1, and `Extended_SAR`), used when
  the container says nothing: MPEG transport and program streams, AVI, FLV.
- **FFmpeg's pictures** (what reelport doesn't decode itself): the shape FFmpeg gives them, which its Matroska output
  carries.

When the container and the stream disagree, the container wins: FFmpeg (ffprobe and its decoded frames) and VLC
3.0.24 both show such files that way, and the container is what a user changes to fix a file's shape (FFmpeg's
`-aspect` with stream copy, mkvmerge's display size). AV1 and VP9 `render_size` is not used (no encoder here can
write one to check against; FFmpeg's muxers put the shape in the container, which is read).

`display_width` and `display_height` in `rp_tracks_json`, `rp_media_json`, `rp_probe_json` and `rp_stats` (Python:
`Track.display_width`, `Track.display_height`) are the stored width scaled by the pixels' shape, the height kept, as
FFmpeg gives a display size; `sar` is the shape as `"width:height"`. `width` and `height` stay the stored size, and
`rp_snapshot` gives the decoded picture's own pixels. Frames for the host with no box come at the display size.
