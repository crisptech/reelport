# Web and network streams

Wherever a path is taken, an address may be given: files over HTTP, HLS, DASH, radio, IPTV and RTSP cameras. Lists are read with `rp_read_list`.

## Web files

Wherever a path is taken (`rp_open`, `rp_load`, `rp_quickstart`, `rp_probe_json`, `rp_strip`, `rp_subs_track`,
`rp_decode_frames`, `rp_handover`; in Python `Player`, `probe`, `strip`...), an `http://` or `https://` address may
be given instead, and every reader (MP4, Matroska and WebM, MPEG-TS and program streams, FLV, AVI, the sound files,
the probe) reads it as it reads a file on disk.

- **Windows' own HTTP client.** Addresses are read through WinHTTP, declared by hand like the rest of reelport's
  Windows calls (no HTTP or TLS crate). Its proxy is the system's (the automatic proxy, else the one set with
  `netsh`); nothing here changes a proxy, firewall or certificate setting.
- **Certificates are Windows'.** TLS is SChannel's, under WinHTTP: a certificate Windows doesn't trust (self-signed,
  expired, for another name, revoked) refuses the address with `RP_E_CERTIFICATE` and a plain reason, and there is
  no switch to turn that off. A redirect from https to plain http is refused too.
- **One reading an address.** The probe, the video and the sound of one session (and a session opened on the same
  address within 5 s, like a player after a probe) share one fetch. A thread reads up to 12 MB ahead of each reader
  into a cache of at most 20 MB in 64 KB blocks, keeping what is just behind each reader and letting go of what is
  far from all of them first. A read a little ahead of the connection (up to 512 KB) reads on through it; anywhere
  else (a seek, an index at the end of an MP4) asks for a range from that block.
- **Opening reads little.** An address's probe is kept for 30 s, so opening it reads it once (the tracks, and
  whether it is sound only, ask for it). An MPEG transport or program stream is read at its first 8 MB and last
  4 MB (a file on disk up to 64 MB is read whole, to count its damage). An MP3 or ADTS sound track with no frame
  count isn't counted at open (its frames are spread over the whole of an AVI): its length is estimated from its
  frames' sizes, as for a long file.
- **Redirects** (301, 302, 303, 307, 308) are followed by hand, at most 10; a loop is refused at once
  (`RP_E_NETWORK`, "the address redirects in a loop").
- **A dropped connection** is resumed with a range from the octet where it stopped: 3 tries, waiting 0.25, 0.5 and
  1 s, the tries starting again once a resumed connection has brought a block. Then the session stops with
  `RP_E_NETWORK`.
- **No length or no ranges** (a chunked answer, a server that ignores ranges): the file plays from the start to the
  end, with no seek (a seek past what is cached says why); the stats say `"seekable": false`, and `"length": null`
  when there is none.
- **Timeouts:** 10 s each to find the server, connect and send, 15 s for each wait for an answer or data. Closing
  a session never waits on the network: its readers stop waiting at once.
- **What requests carry:** the user agent (`rp_set_user_agent`, Python `reelport.set_user_agent`; by default
  `reelport/<version>`) and a `Range` header. No cookies, referrer, credentials or anything else about the user;
  addresses with a user name or password are refused.
- **Errors**, as an ERROR event and from `rp_last_code` after a failed call (`rp_probe_json` gives 0):
  `RP_E_NOT_FOUND` for a 404 or 410 ("the server has no file at this address"), `RP_E_CERTIFICATE`, and
  `RP_E_NETWORK` for the rest (no network or an unknown name, a refused connection, a server error, a redirect
  loop, a connection lost for good). `rp_open` and `rp_load` check only an address's form (`RP_E_ARG`) and
  return: a slow server never holds up your window, and `rp_close` or the next `rp_load` doesn't wait for it either.
  Until it has answered, the session doesn't know a sound file from a video. `rp_media_json` waits for the answer:
  ask it from a thread of your own.
- **Stats:** `rp_stats` gives `"network": true` for an address, with `"bytes_read"` (body octets received),
  `"requests"`, `"reconnects"`, `"seekable"` and `"length"`; `"network": false` for a file.
- **FFmpeg**, for what reelport can't decode itself, is given the address as it is, limited to HTTP and HTTPS
  (`-protocol_whitelist http,https,tcp,tls`), with the same user agent and, for https, its certificate checked
  (`-tls_verify 1`; FFmpeg checks none by default). A network failure never falls back to FFmpeg.
- **Dropped links:** with `RP_HOST_INPUT`, a link dragged from a browser onto the window comes to the host as a DROP
  input event with the address as its text, as a file dropped from Explorer does.

## HLS

An HLS playlist (`.m3u8`) plays wherever an address or a path is taken: an `http://` or `https://` address whose
path ends in `.m3u8`, or a `.m3u8` file on disk that starts with `#EXTM3U` and holds HLS tags (a plain M3U8 list of
files is not one). Its segments are read through the same WinHTTP client as web files, and fed to reelport's own
MPEG-TS and MP4 readers as one time line.

- **What is read** (RFC 8216): master playlists (`EXT-X-STREAM-INF` with bandwidth, resolution, frame rate and
  codecs; `EXT-X-MEDIA` sound and subtitle renditions) and media playlists (`EXTINF`, `EXT-X-TARGETDURATION`,
  `EXT-X-MEDIA-SEQUENCE`, `EXT-X-DISCONTINUITY` and its sequence, `EXT-X-BYTERANGE`, `EXT-X-KEY`, `EXT-X-MAP`,
  `EXT-X-GAP`, `EXT-X-ENDLIST`, `EXT-X-PLAYLIST-TYPE`). Tags it doesn't know are passed over. Segments in MPEG-TS
  and in fragmented MP4 (CMAF: `moof`, `traf`, `tfdt`, `trun` with the `trex` defaults); H.264, HEVC and AV1 video
  on the graphics card, and AAC sound.
- **One time line.** The first segment's program start is 0; each discontinuity starts a run placed where the
  playlist puts its first segment, and the 90 kHz clock's wrap is folded. A seek finds the segment by the playlist,
  then the exact frame inside it, as in a file.
- **Variants.** The first variant listed with pictures plays first; after that each segment's download rate goes
  into two moving averages and the lower one counts, a drop at once and a rise slowly. The highest variant whose
  bandwidth is within 80 % of that is fetched next (never a sound-only one while pictures exist). A switch happens
  at a segment boundary: the next variant's decoder is made while the last one's pictures play out, and its first
  picture comes when it is due, with no gap and no picture twice. `video_track` (Python) or the video track asked
  for keeps one variant.
- **Read ahead.** One fetch thread per address (shared by the video, the sound and the probe, and kept 5 s for a
  player opening after a probe, 1 s for a live stream) reads up to 12 s ahead of each reader into a cache of at most 64 MB.
  Segments that have left a live playlist's window leave the cache too.
- **Live.** A playlist without `EXT-X-ENDLIST` starts 3 target durations before its end, and is loaded again
  every target duration (half of one when nothing new came). A seek stays in the window. A reader that had to wait
  for its next segment (a stall) and finds it more than 5 target durations behind the window's end goes on from the
  live start, so the stream doesn't drift further and further behind. A playlist that adds nothing for 45 s ends
  with "the connection was lost".
- **Sound and subtitles.** The sound renditions are sound tracks 101 on (the default one plays; sound muxed into the
  segments is track 1), the WebVTT renditions subtitle tracks 201 on, their cues placed by `X-TIMESTAMP-MAP`.
- **AES-128** (`METHOD=AES-128`) segments are decrypted by Windows (BCrypt, AES in CBC with PKCS #7 padding),
  declared by hand like reelport's other Windows calls; the IV is the playlist's, or the segment's sequence number.
  A wrong key ends in an error and shows no picture. **SAMPLE-AES, SAMPLE-AES-CTR and DRM key formats** (FairPlay,
  Widevine, PlayReady) are refused by name, and so are I-frame-only playlists.
- **Never FFmpeg.** An HLS address is never handed to FFmpeg, and a stream reelport can't decode says why. H.264
  4:4:4 in a segment is one such case.
- **Stats:** `rp_stats` gives `"hls"`: `"variant"`, `"variant_label"` ("1280x720, 2.97 Mbit/s"), `"bandwidth_bps"`
  (the estimate), `"segments"`, `"switches"`, `"stalls"` and `"stall_s"`, `"bytes"`, `"requests"`, `"failures"`,
  `"live"`, `"window_start"`, `"window_end"`, `"live_latency"` (seconds behind the window's end) and
  `"playlist_age"`.

## DASH

A DASH manifest (`.mpd`) plays wherever an address or a path is taken: an `http://` or `https://` address whose path
ends in `.mpd`, or a `.mpd` file on disk whose start holds an `MPD` element. It is played by the same session as HLS
(one implementation for both: fetching, the cache, reading ahead, the bandwidth estimate, switching, live windows,
boundaries), its segments fed to reelport's own MP4, WebM and MPEG-TS readers as one time line, never to FFmpeg.

- **The manifest** (ISO/IEC 23009-1) is read by a small XML reader of reelport's own: elements, attributes and text,
  the five predefined entities and numeric references only, no DTD (a `DOCTYPE` is refused), at most 32 levels deep,
  a million elements, 64 attributes on one element and 1 MiB in one value. Durations and times are ISO 8601.
  `BaseURL` is applied at every level (MPD, Period, AdaptationSet, Representation).
- **Addressing:** `SegmentTemplate` by `$Number$` (with a duration) or by `$Time$` or `$Number$` with a
  `SegmentTimeline` (`t`, `d`, `r`, `r="-1"` to the Period's end), with `$RepresentationID$`, `$Bandwidth$` and
  `%0Nd` widths; `SegmentList` (files or byte ranges); `SegmentBase` (one file a representation: its `sidx` read by
  `indexRange`, then each segment by its byte range); attributes inherited from Period to AdaptationSet to
  Representation, the innermost winning; `presentationTimeOffset` taken off.
- **Periods** are boundaries, as HLS discontinuities are: each starts a run placed at its start, stepped across and
  played across alike, and sought into with a decoder of its own (a Period of another picture size plays on). A representation is followed into the next Period by its id, else its place.
- **Representations** of the video AdaptationSet are the variants: the first listed plays first, then the measured
  bandwidth picks (as HLS). Sound AdaptationSets are sound tracks 101 on (`Role` main plays; AAC and Opus), text ones
  (WebVTT or TTML files) subtitle tracks 201 on, their cues placed from their Period's start.
- **Live** (`type="dynamic"`): the clock is the server's, from the MPD's `UTCTiming` (http-iso, http-xsdate,
  http-head or direct), else the `Date` header the MPD came with. Segments are taken as out once that clock passes
  their end and gone after `timeShiftBufferDepth`; playback starts 3 segments from the newest (or at
  `suggestedPresentationDelay`), the MPD is read again every `minimumUpdatePeriod` (at least 0.5 s), a reader that
  stalled and fell behind goes on from the live start, and a seek stays in the window.
- **Refused by name:** `ContentProtection` of any scheme (Common Encryption, Widevine, PlayReady, FairPlay,
  ClearKey: "the stream is protected by Widevine and PlayReady (DRM)"); a remote Period or set (XLink; but
  `resolve-to-zero`, which means none); `$SubNumber$`; a `sidx` of `sidx`es. Left out: text in MP4 segments,
  trick-mode and unknown `EssentialProperty` sets, events, low-latency chunks. When only some representations are
  protected, the clear ones play.
- **Stats:** `rp_stats` gives `"dash"` with the fields of `"hls"` (the variant is the representation) and `"clock"`,
  where a live stream's time came from.

## Radio

An internet radio station's address plays as live sound wherever an address is taken (`rp_open`, `rp_load`,
`rp_probe_json`): an answer with no length and no byte ranges is live, and its ICY headers (`icy-name`, `icy-genre`,
`icy-br`, `icy-metaint`) name the station. It is read by the same WinHTTP client as web files, its sound fed to
reelport's own readers as it comes, never to FFmpeg.

- **Sound:** MPEG audio (MP3) and AAC in ADTS, read frame by frame (each frame confirmed by the next one's header,
  so a stream joined mid-frame or with junk in it finds its first frame); Ogg Vorbis, Opus and FLAC, chained Ogg
  included: each new link (a new song, often) starts its own decoder with its own headers (a link of another rate
  or channel count stops the stream with an error that says so). Sound-only HLS plays too, its segments MPEG-TS,
  fMP4 or packed ADTS with ID3 timestamps (`com.apple.streaming.transportStreamTimestamp`).
- **Titles:** `Icy-MetaData: 1` is asked for; the metadata blocks (every `icy-metaint` octets) are taken out of the
  octets before any reader sees them, wherever a read splits them. `StreamTitle` is read as UTF-8, else Latin-1, with
  quotes and semicolons inside a title kept. A title is held until playback reaches its place in the stream, then
  comes as `RP_EVENT_METADATA` (9): `text` the title, `code` how many titles so far. A chained Ogg's titles come from
  each link's comments (`ARTIST - TITLE`).

  Two blocks in a row that aren't metadata (a server whose `icy-metaint` is wrong) and the station is asked for again
  without titles, by name in the stats; an interval past 512 KiB is not asked for at all.
- **SHOUTcast's `ICY 200 OK`**, which WinHTTP refuses, is asked for again over a socket of reelport's own (Winsock,
  `http://` only; `https://` stays with WinHTTP).
- **Live:** no length and no seeking (a seek is not taken; stop pauses). Up to 3 MiB is read ahead into a 4 MiB
  cache; a dropped connection, or one that sends nothing for 3 s, is asked for again from "now" (up to 6 tries,
  waiting up to 4 s between them; a station that takes connections but sends nothing is asked for 30 s), the gap
  measured. When the sound runs dry, silence is played and counted as underruns, until 0.5 s of the stream (or 16
  frames) is in hand again; that doubles, up to 2 s, when it runs dry again within 10 s.
- **Lists:** `rp_read_list(path, buf, cap)` (Python: `reelport.read_list`) reads the lists stations hand out
  (PLS, ASX, XSPF, M3U) and IPTV lists: see [IPTV lists](#iptv-lists). An address that is a list, opened as
  a stream, fails with `RP_E_PLAYLIST` (-14), so the host can read it as a list.
- **Stats:** `rp_stats` and `rp_probe_json` give `"live"` and `"radio"`: `"icy"`, `"answer"` (HTTP or ICY), the
  station's `"station"`, `"genre"`, `"url"`, `"description"`, `"bitrate"`, `"metaint"`, the `"title"` heard,
  `"titles_seen"`, `"history"` (time, title, the octet of its block, the octet where it was heard), `"blocks"`,
  `"bad_blocks"`, `"icy_error"`, `"reconnects"`, `"gap_last_ms"` and `"gap_total_ms"`; `rp_stats` also gives
  `"underruns"`, `"starved_seconds"` and `"first_sound_ms"`. Interface version 10.

## IPTV lists

`rp_read_list(path, buf, cap)` (Python: `reelport.read_list`) reads a list of addresses from a file or an address
to JSON: PLS, ASX (XML in any case, `[Reference]` and bare lines too), XSPF, and M3U, including the IPTV lists
providers hand out (extended M3U, "m3u_plus"). A list is told by its name (whatever type the server gives it), its
content type (`audio/x-mpegurl`, `application/vnd.apple.mpegurl` and the other list types), or its first octets when
the type is text, XML, `application/octet-stream` or none. Text is UTF-8 (a BOM taken off), UTF-16 with its BOM, else
Latin-1; lines end in LF, CRLF or a lone CR; a gzip answer is unpacked (WinHTTP's own decompression).

- **Entries:** the address, the title, the creator and the length. An M3U title is what follows the first comma
  outside a quoted value, so `tvg-name="A, B"` stays whole; values are in double or single quotes or bare, and a
  quote opens a value only right after its `=` (an apostrophe in a title is a letter); a quote that never closes runs
  to the end of the line.
- **IPTV data:** each entry's `tvg_id`, `tvg_name`, `logo` (`tvg-logo`), `chno` (`tvg-chno`) and `group`
  (`group-title`, else the `#EXTGRP:` before it, which holds for the entries after it), each in the JSON only when
  given; the `#EXTM3U` line's attributes (`x-tvg-url`, `url-tvg`, `tvg-shift`, ...) as the list's `attributes`.
- **Nothing is fetched that wasn't asked to play:** logos and guides are kept as text, never requested. Player
  option lines (`#EXTVLCOPT`, `#KODIPROP`, `#EXTHTTP`: user agents, referrers, proxies, DRM keys) are ignored and
  counted (`options_ignored`); catch-up and time-shift attributes are ignored.
- **Web lists keep network entries only:** a list read from the web keeps its http, https and udp entries; file,
  drive and share entries (`file:`, `C:\...`, `\\server\share`) are left out and counted (`local_left_out`), since
  opening a share would have Windows connect to that host with the user's sign-in. A list on disk keeps them
  (`file://server/share/...` read as `\\server\share\...`).
- **Limits:** 100,000 entries (twice the 50,000 channels of the largest provider lists) and 64 MiB; lists inside
  lists are read in their place, 8 deep at most (a list that names itself stops there, by name). XML goes through
  reelport's own XML reader: a `DOCTYPE` is refused, so no entities and no bombs. An `#EXT-X-` tag before the first
  entry makes an M3U an HLS playlist (one stream); one further down an IPTV list is a comment there.
- **Opened as a stream,** a list address fails with `RP_E_PLAYLIST` (-14), an IPTV list named `.m3u8` too (said
  again for 10 s without asking the server: the probe, the video and the sound each open the address). The JSON
  that didn't fit the host's buffer is kept 30 s, so asking again with a bigger buffer doesn't read the list again.

### Live MPEG-TS channels

The classic IPTV channel is an endless MPEG transport stream: over http(s) (an answer with no length and no ranges
whose first octets are transport stream packets, or typed `video/mp2t`, or named `.ts`), or over UDP unicast,
`udp://@127.0.0.1:1234` (the named local address is listened on, with a 4 MiB receive buffer, nothing else).

- **Joined anywhere:** the packet sync is found mid-packet (188, 192 or 204 octets a packet, five syncs in a row),
  octets before it skipped and counted; nothing plays before the first keyframe (an IDR picture for H.264, an IRAP
  picture for HEVC, an I picture for MPEG-2; any sound frame for a stream with no video).
- **Played as a live playlist:** the stream is cut into short segments (about 0.2 s, the first 0.1 s; cut at a
  picture's PES start, the program's PAT and PMT first, a sound PES packet kept whole in the segment being made when
  it ends, so that no segment waits for its sound) and played through the HLS reader as a live stream: no length, no
  seeking (`rp_seek` is not taken). A segment that starts between keyframes goes on from the one before it.

  A time stamp that jumps (back, or ahead by more than 3 s) or a lost sync starts a new run (a discontinuity) from the
  next keyframe. While it plays, what the readers have passed is kept for 5 s and back to the keyframe before that;
  while it is paused, the last 60 s (48 MiB at most), so that it goes on from where it stopped.
- **Lost packets:** an H.264 or HEVC picture that lost transport stream packets (a continuity counter gap, a
  transport error, a PES packet cut short) is handed on with the NAL units the loss fell in taken out, and shown with
  what they held filled from the nearest picture, as for RTSP cameras below, instead of the video waiting for the
  next keyframe. A file on disk still skips a damaged picture to the next keyframe, and so does live MPEG-2 video.
- **Let go when left:** a live channel's connection closes 1 s after its last playback (a provider may allow one
  connection at a time, so the channel switched away from lets go before the next one is asked for), and is never
  gone on with later: a channel come back to is asked for anew, from the live point. Radio and live HLS and DASH
  are let go after 1 s too (5 s for files).
- **Refused by name:** a stream with no packet sync in its first 1 MiB, or in all that came in its first 20 s ("not an MPEG transport stream"),
  multicast groups ("multicast addresses are not supported yet": joining one means listening on a network
  interface, which can't be tested here without a firewall prompt), and `udp://@:PORT` (every network interface).
- **Stats:** `rp_stats`'s `"hls"` part names the protocol `"MPEG-TS"` and gives `"ts_skipped"`, `"ts_resyncs"`,
  `"ts_runs"` and `"ts_bytes"`; `rp_probe_json` gives `"live": true` and the container "MPEG-TS (live)".

Interface version 10.

## RTSP cameras

An `rtsp://` address (an IP camera, or any RTSP server) plays live wherever an address is taken (`rp_open`,
`rp_load`, `rp_probe_json`; Python `Player`, `probe`). reelport is its own RTSP client (RFC 2326): OPTIONS,
DESCRIBE (the SDP), SETUP for one video and one sound track, PLAY, keep-alives (GET_PARAMETER when the camera has
it, else OPTIONS, at half the session's timeout), RTCP receiver reports, and TEARDOWN when playback closes. Redirects
are followed (10 at most, a loop stops by name).

- **Codecs:** H.264 (single NAL units, STAP-A, FU-A) and HEVC (single units, aggregation and fragmentation units)
  pictures, parameter sets from the SDP or in the stream; AAC (mpeg4-generic, several frames to a packet or one
  frame over several, and MP4A-LATM), Opus and G.711 (mu-law and A-law) sound. A camera may send either alone.
  Anything else is refused by its name.
- **Transport:** RTP over the RTSP connection first (interleaved TCP): nothing is listened on, so no firewall asks,
  and it goes through NAT. UDP only when the camera refuses that (461, or an answer with no channels): its two
  sockets are bound to the local address of the RTSP connection's own socket, never to every interface. Multicast
  RTSP and `rtsps://` are refused by name.
- **Packets:** a jitter buffer puts RTP packets back in order and counts what was lost, came late or came twice.
  Sequence numbers and time stamps that wrap change nothing.
- **Lost packets:** a picture that lost a packet is shown, as VLC shows it, not held back until the next keyframe.
  What it lost is filled from the nearest picture: the slices that came are decoded and the macroblocks of the lost
  ones are copied from that picture (on the graphics card a copy of that area, after the decode for H.264 and before
  it for HEVC; reelport's own H.264 decoder likewise).

  A picture lost whole is stood in for by the one before it (reelport's own decoder refers to that picture; on the
  graphics card the picture after the gap starts as a copy of it). Pictures that never used the lost one decode
  exactly as before. The pictures after it carry the damage, smeared, until the next keyframe. Counted in
  `"damaged_pictures"` and in `rp_stats`'s `"concealed"`. A join still starts at its first keyframe: only damage after
  playing has started is filled.

  On an NVIDIA card an HEVC picture with any slice segment lost is decoded as the picture before it (one picture held,
  then playing goes on).
- **Lip sync:** the tracks are lined up by the RTCP sender reports (the first units wait up to 0.5 s for every
  track's first report), else by `RTP-Info`, else by arrival.
- **Low latency:** the RTP units are written as an MPEG transport stream that is cut into 0.2 s segments (the first
  0.1 s) and played as a live channel is. The first picture is shown as soon as it is decoded and stands until 0.5 s
  from its keyframe has come, so a segment made a little late is never due the moment it is made: 0 pictures late or
  dropped, also by a camera opened after another in the same process (the graphics device already started).
- **Passwords:** Digest (MD5 or SHA-256 from Windows' BCrypt) whenever the camera offers it. Basic, which sends the
  password readable on the network, only when it is the only scheme offered and the host says the user agreed
  (`rp_set_credentials` flag 1). Credentials come from `rp_set_credentials(player, user, password, flags)` (Python
  `Player(url, credentials=(user, password))` or `set_credentials`) before `rp_load`, or from `user:password@` in the
  address; they are kept for that playback only and overwritten when it ends.

  They are sent only to the host of the address opened: a camera that redirects to another host gets none of them
  there, and the error names where it moved, so it can be opened (and signed in to) by itself. No error text, title,
  statistic or trace holds them. A camera that asks for a password, refuses the one given, or takes only Basic without
  consent fails with `RP_E_AUTH` (-15, Python `Code.AUTH`) and one sentence saying which.
- **Reconnecting:** a camera that closes the connection, or sends nothing for 4 s, is asked again: 6 tries over
  about 15 s, each answer waited for up to 3 s. What was received before the loss plays out first; the new run starts
  at its first keyframe. Its pictures come behind the player's clock (which went on through the gap), so they are
  held 0.4 s and the clock goes back to the first of them.
- **Live only:** no length (a camera's `a=range` is not one), no seeking, speed 1x.
- **Stats:** `rp_stats`'s `"hls"` part names the protocol `"RTSP"` and has an `"rtsp"` part: `"transport"`,
  `"state"`, `"video"`, `"sound"`, `"auth"` (the scheme used, never the password), `"lip_sync"`, `"reconnects"`,
  `"packets"`, `"lost"`, `"late"`, `"repeated"`, `"damaged_pictures"`, `"keepalives"`, `"reports_sent"`,
  `"reports_received"`, `"sound_offset_ms"` and `"last_error"`.
