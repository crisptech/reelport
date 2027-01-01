/* reelport: plays sound and video, FFmpeg needed only for what it cannot read or decode itself. The C interface of reelport.dll (Windows, x64).
 *
 * Copyright (c) Crisp Tech. MIT licence.
 *
 * SESSIONS
 *   A session is a window (its own, or a child of a host window) and the playback of one file at a time.
 *   rp_open makes one (playing a file, or empty for rp_load); rp_load plays another file in the same window;
 *   rp_close ends it. A handle is a number from a registry, not a pointer: after rp_close (or for any value
 *   that was never a handle) every call returns RP_E_HANDLE and does nothing.
 *
 * THREADS
 *   Every function may be called from any thread, at any time, also while other threads call the same
 *   session. Calls that change playback (play, pause, seek, speed, ...) queue the change and return at once;
 *   the playback threads carry it out within a frame or so, in the order the calls returned. Getters read
 *   what the playback threads last published (rp_get_times is at most one frame or 100 ms old).
 *   No call waits on another session. Calls that wait, and for how long at most:
 *     rp_close       until the session's threads have ended (normally under 100 ms; a file being opened is
 *                    finished first);
 *     rp_load        until the old file's threads have ended (as rp_close);
 *     rp_window, rp_set_rect, rp_set_fullscreen, rp_set_overlay: up to 5 s for the window to be made;
 *     rp_snapshot    up to 5 s for the picture (RP_E_TIMEOUT);
 *     rp_visual_snapshot  up to 2 s for a frame; rp_visual_attach (another window: no wait; 0 or new
 *                    flags) until the old drawing thread has ended (one frame at most);
 *     rp_wait, rp_next_event: up to the time given;
 *     rp_set_callback: until a callback running on another thread returns;
 *     rp_handover    up to the time given per receiving session.
 *   The window has its own thread, which answers it (moves, resizes, paints, Space, Esc) whatever the host's
 *   threads are doing. A child window's parent must keep its own message loop running (Windows joins the
 *   input of the two threads). With RP_HOST_INPUT the window's other input goes to the host as INPUT events.
 *   A window of its own takes the program's first icon and a title bar in Windows' app theme (dark or light);
 *   a sound file's window is painted in that theme's grey (never black). In full screen the pointer hides
 *   after 3 s without moving over the window.
 *
 * EVENTS
 *   State changes, ticks (4 a second while playing), the end, errors, track changes, device changes and
 *   handovers. With no callback they wait in a queue (up to 1024; the oldest tick goes first when it is full)
 *   for rp_next_event. With a callback (rp_set_callback) they are delivered on the session's own event
 *   thread, one at a time, in order, never while reelport holds a lock: the callback may call any function,
 *   rp_close of its own session included (the event thread then ends once the callback returns). The event
 *   is valid only during the call. After rp_set_callback or rp_close returns (also when called from the
 *   callback), the old callback is not called again; it must stay valid until it has returned. A callback
 *   must not wait for a thread that is itself waiting in rp_set_callback or rp_close of the same session.
 *   Hosts with a garbage-collected or locked runtime (Python's GIL, say) are best served by rp_next_event
 *   on a thread of their own: reelport then never calls into the host.
 *
 * ERRORS
 *   Functions returning int32_t return RP_OK (0) or a negative RP_E_ code; rp_last_error gives the reason as
 *   text, per thread, for the last failed call on that thread. Functions returning size_t copy UTF-8 text
 *   (NUL-terminated, cut at a character boundary to fit `cap`) and return its full length in octets (0 on
 *   an error); call with buf NULL and cap 0 to learn the length.
 *
 * TIMES are seconds (double), counted from the file's start as ffprobe's start time gives it (the earliest
 *   sound or picture), whatever clock the file itself keeps: a file whose time stamps begin at 100 s starts
 *   at 0. Positions, lengths, seeks, frame times, chapters and the JSON all count this way.
 * STRINGS are UTF-16 (wchar_t) for paths and UTF-8 everywhere else.
 *
 * WEB ADDRESSES (interface version 9)
 *   Wherever a path is taken (rp_open, rp_load, rp_quickstart, rp_probe_json, rp_strip, rp_subs_track,
 *   rp_decode_frames, rp_handover) an http:// or https:// address may be given instead. It is read through WinHTTP,
 *   Windows' own HTTP client, with the system's proxy settings: the readers read it as they read a file, ahead
 *   of playback in a background thread into a bounded cache (20 MB), with range requests for seeks and for
 *   indexes at the end of a file, redirects followed (at most 10; a loop, or https to plain http, refused), and a
 *   dropped connection resumed with a range from where it stopped (3 tries, waiting 0.25, 0.5 and 1 s). A server
 *   that gives no length or takes no ranges plays from the start without seeking. TLS is Windows' (SChannel):
 *   a certificate Windows doesn't trust refuses the address (RP_E_CERTIFICATE) and nothing here overrides that.
 *   Requests carry the user agent (rp_set_user_agent; "reelport/<version>" by default) and no cookies, referrer
 *   or credentials. FFmpeg, for what reelport can't decode itself, is given the address as it is (it reads it
 *   itself, over HTTP or HTTPS only, the certificate checked). rp_open and rp_load check an address's form only
 *   (RP_E_ARG); whether it can be read comes as an ERROR event (RP_E_NETWORK, RP_E_NOT_FOUND, RP_E_CERTIFICATE).
 *   rp_open and rp_load read the first answer of an address before they return (to know a sound file from a
 *   video): call them from a thread of your own when a slow server must not hold up your interface.
 *
 * RADIO (interface version 10)
 *   An address whose answer has no length and takes no ranges is live: an internet radio station (MP3, AAC in
 *   ADTS, Ogg Vorbis, Opus or FLAC, chained Ogg too). Requests ask for ICY metadata ("Icy-MetaData: 1"); its blocks
 *   are taken out before any reader sees the octets, and each new title comes as RP_EVENT_METADATA when playback
 *   reaches it. A live stream has no duration and is not sought (rp_seek is not taken; rp_stop pauses); a dropped
 *   connection, or one that sends nothing for 3 s, is asked for again from "now" (6 tries, waiting up to 4 s). SHOUTcast's "ICY 200 OK" answer is read
 *   over a socket of reelport's own (http:// only). An address that is a playlist (PLS, ASX, XSPF, M3U: by its
 *   type, name or first octets) fails with RP_E_PLAYLIST; rp_read_list gives its entries.
 *
 * IPTV (interface version 10)
 *   rp_read_list reads IPTV lists (extended M3U: tvg-id, tvg-name, tvg-logo, tvg-chno, group-title, #EXTGRP) too;
 *   an address named .m3u8 that holds such a list fails to open with RP_E_PLAYLIST. A live MPEG-TS channel plays
 *   wherever an address is taken: over http(s) (an answer with no length whose octets are transport stream packets,
 *   or typed video/mp2t, or named .ts) and over UDP unicast, "udp://@127.0.0.1:PORT" (the named local address is
 *   listened on, nothing else). It is joined anywhere, mid-packet; nothing plays before the first keyframe; it has
 *   no length and is not sought. Refused by name: a stream with no packet sync ("not an MPEG transport stream"),
 *   multicast groups ("multicast addresses are not supported yet") and "udp://@:PORT" (every network interface).
 *
 * RTSP (interface version 11)
 *   An IP camera's live stream plays wherever an address is taken: "rtsp://[user:password@]host[:port]/path". One
 *   video track (H.264, HEVC) and one sound track (AAC as mpeg4-generic or MP4A-LATM, Opus, G.711 mu-law and A-law
 *   at 8 kHz) are played, live: no length, no seeking, speed 1. RTP comes over the RTSP connection (interleaved)
 *   first; over UDP only when the camera refuses that, on two sockets bound to the RTSP connection's own local
 *   address. The tracks are lined up by the camera's RTCP sender reports (else RTP-Info); losses are counted;
 *   keep-alives go at half the session's timeout; a camera that stops sending for 4 s, or whose connection drops,
 *   is reconnected 6 times over about 15 s (the statistics' "rtsp" says "reconnecting", then "playing" or "lost").
 *   Passwords: rp_set_credentials (or user:password@): Digest whenever offered, Basic only with the user's
 *   consent; kept in memory only, never in an error, a title or the statistics. A camera that asks for one and
 *   gets none, a wrong one, or Basic without consent fails with RP_E_AUTH, saying which. Refused by name: rtsps://
 *   (RP_E_UNSUPPORTED) and multicast RTSP.
 *
 * DISCS (interface version 12)
 *   A DVD or Blu-ray disc is opened as a tree of files (rp_disc_open): an image file (.iso), a folder laid out as a
 *   disc's files (VIDEO_TS or BDMV and what is beside it; no file system is read), or a drive or volume read as raw
 *   sectors (`\\.\X:`, `\\?\Volume{...}` with no trailing backslash) through Windows' own file calls, unbuffered.
 *   Every disc but a folder is read only through a block source: numbered sectors of 2,048 octets and how many
 *   there are. A host can supply its own (rp_disc_open_source, struct rp_block_source below); reelport asks it for
 *   sectors and nothing else. On the sectors reelport reads UDF (1.02 as DVDs record it, 2.50 and 2.60 as Blu-ray
 *   discs do, with the metadata partition and its mirror) or ISO 9660 with Joliet names; UDF when a disc has both.
 *   A read error names the sector; a short read is an error. A damaged disc gives an error or, for parts of it,
 *   notes in rp_disc_json ("notes"): a folder inside itself, a chain of descriptors that goes round, a file whose
 *   entry can't be read is left out and said, never followed for ever.
 *
 * DVD TITLES (interface version 13)
 *   A DVD's titles play wherever a path is taken (rp_open, rp_load, rp_probe_json, rp_strip, rp_decode_frames). A
 *   title is named by the disc's path (a folder holding VIDEO_TS, the VIDEO_TS folder, its VIDEO_TS.IFO, an image
 *   file, a drive or volume as rp_disc_open takes them), then "|title=" and the title's number: "D:\movie.iso|title=2"
 *   (`|` can't be in a Windows file name). rp_open and rp_load of the disc's path alone play the disc as a whole,
 *   its menus and all (see DVD MENUS below); elsewhere the disc's path alone takes the title the disc starts with when
 *   it starts with a title (its first-play commands jump to one), else title 1. rp_open and rp_load read the disc's information files before they return and fail at once for a title that isn't there
 *   (RP_E_NOT_FOUND) or a disc that is refused (RP_E_PROTECTED).
 *   The information files (VIDEO_TS.IFO, VTS_nn_0.IFO; their .BUP copies when they can't be read) give the titles,
 *   their chapters and program chains, and each title's cells: a title plays as its cells' sectors in order across
 *   the title set's VOB files, as one MPEG program stream, with no gap where cells or files meet. Its sound and
 *   subpicture tracks are named from the information file (language, format, channels: rp_tracks_json "language" and
 *   "name"), its picture shown at the disc's aspect (4:3 or 16:9), its chapters are the disc's (rp_chapter_count,
 *   rp_chapter_get; Chapter 1, 2, ... at their first pictures' times) and a seek starts from the title's time map.
 *   rp_stats has "disc": {"layout": "dvd", "title", "titles", "titleset", "chapter" (1-based, at the position),
 *   "chapters", "angles", "format" ("NTSC", "PAL"), "aspect" ("4:3", "16:9"), "letterboxed" (the picture has the
 *   bars in it), "pan_scan" and "letterbox" (whether the disc lets a 16:9 picture be shown either way on a 4:3
 *   screen), "source", "file_system", "label"}. A title of several angles plays its first angle.
 *   A disc whose sectors are marked scrambled is not played: opening any of its titles, listing them or probing one
 *   fails with RP_E_PROTECTED and rp_last_error gives the sentence "This disc is copy-protected, and Latheport
 *   doesn't play protected discs." and nothing else.
 *
 * DVD MENUS (interface version 14)
 *   rp_open or rp_load of a DVD's path with no "|title=" plays the disc as a player does: its first-play commands,
 *   then its menus and titles as the disc's commands say, each part in the same window. The navigation keeps the
 *   disc's 16 general and 24 system registers; runs the commands before and after each program chain, a cell's
 *   command at its end, and a button's when it is activated (links, jumps, calls to menus with a resume point,
 *   register sets, compares and arithmetic); holds a cell's or a program chain's still for its time, or until a key
 *   when it has none; and reads each NAV pack's buttons (rectangles, neighbours, colours for selected and activated,
 *   commands, buttons that act when selected, buttons selected or activated by the disc). The selected button is
 *   drawn over the menu's subpicture in its colours. A disc whose commands go round without showing a picture (10,000
 *   commands, or 256 program chains and links) stops with that error, as do commands that name what the disc doesn't
 *   have. The keys and the pointer: rp_dvd_key, rp_dvd_point, rp_dvd_menu (below; RP_E_UNSUPPORTED when the playback
 *   is not a disc played as a whole). A still menu is a picture that stays: rp_state says RP_STATE_PLAYING while the
 *   disc's navigation goes on, and RP_STATE_ENDED once it has stopped. rp_title plays a title from its start as the
 *   disc's commands would (menus come after it as they say). rp_stats' "disc" also has "nav": {"domain" ("first
 *   play", "vmgm menu", "title set menu", "title"), "titleset", "pgc", "cell", "title", "chapter", "audio" (the sound
 *   stream register), "subpicture", "button" (selected, 1-based; 0 with no buttons), "buttons", "activated",
 *   "still", "resume" (a place to go back to is kept), "stopped", "error" (null or why it stopped), "gprm" [16],
 *   "sprm" [24]}. The parental level is a register only: nothing is locked.
 *
 * BLU-RAY (interface version 15)
 *   A Blu-ray or AVCHD disc's playlists play wherever a path is taken (rp_open, rp_load, rp_probe_json, rp_strip,
 *   rp_decode_frames). A playlist is named by the disc's path (a folder holding BDMV, the BDMV folder, its
 *   index.bdmv, an image file, a drive or volume as rp_disc_open takes them), then "|playlist=" and its file's
 *   number: "D:\film.iso|playlist=3" plays BDMV/PLAYLIST/00003.mpls. The disc's path alone plays the playlist its
 *   first-play commands play (HDMV), else the main feature. AVCHD's short names (INDEX.BDM, MOVIEOBJ.BDM, *.MPL,
 *   *.CPI, *.MTS, under BDMV, PRIVATE/AVCHD/BDMV or AVCHD/BDMV) are read as the long ones. reelport reads index.bdmv
 *   (first play, top menu, titles: HDMV or BD-J), MovieObject.bdmv (the HDMV commands, run with 4,096 general and
 *   128 player registers; 10,000 commands without a playlist end in an error), the playlists (play items, sub-paths,
 *   marks, each item's stream table) and the clip information (stream types and languages, the entry-point map). A
 *   playlist plays as its items' runs of their clips in order, as one MPEG transport stream: where an item's clock
 *   doesn't run on from the last, the next item's time stamps are moved so it does, and the continuity counters are
 *   carried across, so nothing is lost or shown twice where clips meet. Chapters are the playlist's entry marks; a
 *   seek starts from the clips' entry-point maps. Sound and subtitle tracks are named from the stream table ("English
 *   (AC-3, stereo)"). BD-J titles never run; the title list (rp_disc_titles_json "list") stands in for their menus.
 *   rp_stats has "disc": {"layout": "bluray", "playlist", "playlists", "item", "items", "clip", "chapter",
 *   "chapters", "main", "navigation" ("hdmv", "bd-j"), "source", "file_system", "label"}. A disc with an AACS or
 *   BDSVM folder is not played: opening, listing or probing it fails with RP_E_PROTECTED and the sentence above.
 *
 * RECORDING (interface version 17)
 *   An open camera (and a microphone, or none) recorded into an .mp4 through Windows' Media Foundation sink writer:
 *   H.264 High on the graphics card's encoder when it has one (rp_record_stats "encoder" names it, "hardware" says
 *   which), Windows' software H.264 encoder otherwise or with RP_RECORD_SOFTWARE, and AAC (192 kb/s, the microphone's
 *   rate when it is 44.1 or 48 kHz, else 48 kHz; one or two channels). The picture's bit rate is 0.12 bits a pixel
 *   unless rp_record_options.video_bitrate sets it; a keyframe every second. The file is a fragmented MP4: a header,
 *   then a movie fragment about every 0.3 s, so if the app is killed or the power goes, the file plays up to its last
 *   whole fragment (reelport's own reader, rp_probe_json and the players, leave out a fragment the file's end cuts
 *   off); rp_record_stop finishes it (an index at the end for quick seeking). Frames and sound go on one time line by
 *   their rp_clock times, both from the moment recording starts, so they stay in step; sound that drifts more than
 *   20 ms from its own count is put back in step (silence in, or samples out; counted). A frame the encoder can't take
 *   in time is dropped and counted, never waited for: the camera's picture never stalls. A file already at the path
 *   is never written over (RP_E_UNSUPPORTED). The test pattern "reelport:pattern" (a camera inside reelport: numbered
 *   frames, rp_pattern_frame draws them, 1280x720 30 fps and 1920x1080 30 and 60 fps in NV12 and YUY2, frame n at n /
 *   fps seconds of rp_clock) and the test tone "reelport:tone" (a microphone inside reelport: 48 kHz stereo, 440 Hz at
 *   -20 dBFS, a 5 ms click at every whole second of rp_clock) open as a camera and a microphone do, for measuring a
 *   recording exactly: every frame there, none twice, and the click against the frame at the same second.
 */
#ifndef REELPORT_H
#define REELPORT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define RP_API_VERSION 19

/* ---- codes ---- */
#define RP_OK              0
#define RP_E_HANDLE      (-1) /* not a live handle (closed, or never made) */
#define RP_E_ARG         (-2) /* an argument is out of range (a time that is not a time, a speed outside 0.25..4) */
#define RP_E_STATE       (-3) /* not possible now (nothing loaded; events go to a callback) */
#define RP_E_UNSUPPORTED (-4) /* not for this file or window (frame steps in a sound file, full screen of a child) */
#define RP_E_IO          (-5) /* the file can't be opened or read */
#define RP_E_TIMEOUT     (-6) /* nothing came in time */
#define RP_E_BUFFER      (-7) /* the buffer is too small (the size needed was written) */
#define RP_E_DEVICE      (-8) /* a sound or graphics device failed */
#define RP_E_CLOSED      (-9) /* the session is closing, or its window was closed */
#define RP_E_NOT_FOUND  (-10) /* no such track, chapter, sound output or handover receiver */
#define RP_E_NEEDS_FFMPEG (-11) /* (interface version 8) reelport can't read or decode this file itself and no FFmpeg
                                  is set (rp_set_ffmpeg): FFmpeg may play it */
#define RP_E_NETWORK    (-12) /* (interface version 9) a web address can't be reached or read: no network, the server
                                 refused or failed, a redirect loop, a connection lost for good (a 404 is
                                 RP_E_NOT_FOUND) */
#define RP_E_CERTIFICATE (-13) /* (interface version 9) an https address whose certificate Windows doesn't trust:
                                  refused, with no way around it */
#define RP_E_PLAYLIST   (-14) /* (interface version 10) the address is a playlist (PLS, ASX, XSPF, M3U), not a
                                 stream: read its entries with rp_read_list and play them */
#define RP_E_AUTH       (-15) /* (interface version 11) an RTSP camera asks for a user name and password: none was
                                 given, the one given was refused, or it takes only Basic and the user didn't agree;
                                 the error's text says which (see RTSP above) */
#define RP_E_PROTECTED  (-16) /* (interface version 13) a disc that is not played (see DVD TITLES above) */

/* ---- states (rp_state, STATE events) ---- */
#define RP_STATE_IDLE    0 /* nothing loaded */
#define RP_STATE_OPENING 1 /* until the first picture (a sound file: the first sound) is out */
#define RP_STATE_PLAYING 2
#define RP_STATE_PAUSED  3
#define RP_STATE_STOPPED 4 /* paused at the start by rp_stop, until a play or a seek */
#define RP_STATE_ENDED   5 /* played to the end; rp_play starts again from the start */
#define RP_STATE_ERROR   6 /* the file can't be played (an ERROR event says why) */
#define RP_STATE_CLOSED  7 /* the window was closed (by the user, or the parent went away) */

/* ---- events ---- */
#define RP_EVENT_STATE    1 /* code: the new state; a, b: position, duration */
#define RP_EVENT_TICK     2 /* a, b: position, duration (every 250 ms while playing) */
#define RP_EVENT_EOF      3 /* played to the end */
#define RP_EVENT_ERROR    4 /* code: an RP_E_ code; text: what failed (fatal only when a STATE ERROR follows) */
#define RP_EVENT_TRACKS   5 /* the track list or the tracks played changed (also once a file is up) */
#define RP_EVENT_HANDOVER 6 /* text: a path another process handed over (rp_handover); the host decides */
#define RP_EVENT_DEVICE   7 /* text: the sound output now played on ("" for the default) */
#define RP_EVENT_INPUT    8 /* code: an RP_INPUT_ kind (windows opened with RP_HOST_INPUT only) */
#define RP_EVENT_METADATA 9 /* (interface version 10) a radio station's title now playing: text: the title (UTF-8);
                               code: titles so far; a: the position */

/* ---- input (RP_EVENT_INPUT codes) ---- */
#define RP_INPUT_KEY          1 /* a: the virtual-key code; b: modifiers held (1 Shift, 2 Ctrl, 4 Alt). Not sent
                                   for Space (the window pauses by itself) or Esc in full screen (it leaves it);
                                   a held key repeats */
#define RP_INPUT_DOUBLE_CLICK 2 /* a, b: client coordinates (left button) */
#define RP_INPUT_MOUSE_MOVE   3 /* a, b: client coordinates; at most every 50 ms, only when the mouse moved */
#define RP_INPUT_WHEEL        4 /* a: notches (positive: away from the user); b: modifiers */
#define RP_INPUT_DROP         5 /* text: a file dropped on the window (one event per file, in order); from interface
                                    version 9 also a web address (a link dragged from a browser) */
#define RP_INPUT_FULLSCREEN   6 /* a: 1 full screen came on, 0 it went off (rp_set_fullscreen or Esc) */
#define RP_INPUT_MENU         7 /* a, b: screen coordinates for a context menu (-1, -1: from the keyboard) */

#define RP_EVENT_TEXT 4096
typedef struct rp_event {
    int32_t kind;
    int32_t code;
    double a;
    double b;
    char text[RP_EVENT_TEXT]; /* UTF-8, NUL-terminated */
} rp_event;

typedef void (*rp_event_cb)(void* ctx, const rp_event* ev);

/* ---- flags (rp_options.flags, rp_quickstart, rp_load) ---- */
#define RP_HIDDEN          4096u  /* the window is made but never shown (tests) */
#define RP_START_PAUSED    8192u  /* the first picture shown, paused */
#define RP_START_MUTED     16384u
#define RP_ACCEPT_HANDOVER 32768u /* take paths other processes hand over (rp_handover) */
#define RP_HOST_INPUT      65536u /* keys, double-clicks, mouse moves, the wheel, context menus and dropped files
                                     go to the host as INPUT events; Esc leaves full screen but never closes */
#define RP_HOST_FRAMES     131072u /* no window: the pictures go to the host as BGRA frames (rp_frame_take,
                                     interface version 5); rp_options.width and height are the box they fit */
#define RP_SOFTWARE        2048u  /* decode H.264, VP9, AV1, HEVC and MPEG-2 on the processor even when the graphics card could */
/* 1 to 1024: start-up experiments kept from the first milestones (see the README) */

typedef struct rp_options {
    uint32_t size;        /* sizeof(rp_options): later fields a host does not have get their defaults */
    uint32_t flags;
    intptr_t parent;      /* HWND to be a child of; 0: a window of its own */
    int32_t x, y;         /* the child's place in the parent's client area ... */
    int32_t width, height;/* ... (width or height 0: all of it) */
    double start;         /* seconds to start from */
    int64_t video_track;  /* track numbers from the track list; 0: the first the file has */
    int64_t sound_track;
    double volume;        /* 0 to 2, 1 the file's own level (outside that: 1) */
    double speed;         /* 0.25 to 4 (0: 1) */
} rp_options;

/* ---- sessions ---- */
int32_t rp_api_version(void);                                   /* RP_API_VERSION */
void*   rp_open(const wchar_t* path, const rp_options* opts);   /* path or opts may be NULL; NULL on failure */
void*   rp_quickstart(const wchar_t* path, const wchar_t* reserved, uint32_t flags); /* rp_open(path, {flags}) */
int32_t rp_load(void* h, const wchar_t* path, double start, uint32_t flags);  /* another file, same window */
int32_t rp_close(void* h);                                      /* the handle is dead afterwards */
int32_t rp_handover(const wchar_t* path, uint32_t timeout_ms);  /* RP_OK, or RP_E_NOT_FOUND: no receiver */

/* ---- playback ---- */
int32_t rp_play(void* h);
int32_t rp_pause(void* h);
int32_t rp_stop(void* h);                       /* paused at the start: RP_STATE_STOPPED */
int32_t rp_seek(void* h, double seconds);       /* the exact frame (the keyframe before it is shown first) */
int32_t rp_seek_fast(void* h, double seconds);  /* the keyframe at or before only (for dragging a slider) */
/* A seek, fast seek or stop replaces one still on its way: a seek queued behind a newer one with only pauses between
   is left out, and one decoding on to its frame gives up (the keyframe it showed stays up). */
int32_t rp_frame_step(void* h, int32_t n);      /* 1 on, -1 back, paused; RP_E_UNSUPPORTED for sound files */
int32_t rp_state(void* h);                      /* RP_STATE_..., or a negative code */
int32_t rp_get_times(void* h, double* position, double* duration);
double  rp_position(void* h);                   /* 0 for a dead handle */
size_t  rp_stats(void* h, char* buf, size_t cap);  /* JSON: frames shown, late, dropped, held, decoder, ...;
                                                      "width", "height": the picture as stored; "display_width",
                                                      "display_height" (interface version 8): the size it shows at;
                                                      "network" (interface version 9): true for a web address, then
                                                      "bytes_read" (body octets received), "requests",
                                                      "reconnects" (dropped connections resumed), "seekable"
                                                      (false: no length or no ranges) and "length" (null when
                                                      unknown); "hls" for an HLS playlist: "variant" (0-based),
                                                      "variant_label", "bandwidth_bps" (the estimate),
                                                      "segments", "switches", "stalls", "stall_s", "bytes",
                                                      "requests", "failures", "live", "window_start",
                                                      "window_end", "live_latency" (seconds behind the window's
                                                      end, live only) and "playlist_age"; "underruns",
                                                      "starved_seconds" (sound that ran dry, played as silence)
                                                      and "first_sound_ms" (interface version 10); "live" and,
                                                      for a radio station, "radio": "icy", "answer", "station",
                                                      "genre", "url", "description", "bitrate", "metaint",
                                                      "title", "title_url", "titles_seen", "title_at",
                                                      "history", "blocks", "empty_blocks", "bad_blocks",
                                                      "icy_error", "reconnects", "gap_last_ms", "gap_total_ms"
                                                      and "bytes" (rp_probe_json gives "live" and "radio" too);
                                                      "concealed" (interface version 11): pictures of a lossy live
                                                      stream (RTSP, live MPEG-TS) decoded with parts lost on the
                                                      way, what they lost filled from the nearest picture */
void    rp_mark(void* h, const char* name);     /* adds a moment to the trace */
size_t  rp_trace(void* h, char* buf, size_t cap);

/* ---- sound ---- */
int32_t rp_set_volume(void* h, double volume);  /* 0 to 2; above 1 a limiter keeps peaks under full scale */
int32_t rp_set_mute(void* h, int32_t mute);
int32_t rp_get_volume(void* h, double* volume, int32_t* mute);
int32_t rp_set_speed(void* h, double speed);    /* 0.25 to 4, pitch kept, steps of 0.05; no gap on a change */
int32_t rp_get_speed(void* h, double* speed);
/* the 10-band equalizer (VLC's band centres, rp_eq_bands): levels -20 to 20 dB; changes glide over 30 ms */
int32_t rp_eq_set(void* h, int32_t enabled, double preamp, const double* bands /* 10, or NULL: all 0 */);
int32_t rp_eq_get(void* h, int32_t* enabled, double* preamp, double* bands /* room for 10 */);
int32_t rp_eq_bands(double* freqs /* room for 10, or NULL */);  /* returns 10 */
int32_t rp_eq_preset_count(void);
int32_t rp_eq_preset(int32_t i, char* name, size_t cap, double* preamp, double* bands /* room for 10 */);
/* volume, mute, speed, equalizer and the sound output carry over to the files rp_load plays next */
size_t  rp_devices_json(char* buf, size_t cap); /* [{"id","name","default"}] of the active outputs */
int32_t rp_set_device(void* h, const char* id); /* an "id" from the list; NULL or "": the default output */
size_t  rp_device(void* h, char* buf, size_t cap); /* the output asked for ("" for the default) */

/* ---- tracks, chapters, media info ---- */
#define RP_TRACK_VIDEO 1
#define RP_TRACK_SOUND 2
#define RP_TRACK_SUBTITLE 3 /* kind "subtitle", with "forced"; text tracks of Matroska, WebM, MP4 and QuickTime
                               files are shown (picture ones are listed, not playable yet) */
size_t  rp_media_json(void* h, char* buf, size_t cap);  /* container, duration, title, tags, chapters, tracks,
                                                             note (how the file was read: an AVI index rebuilt...) */
size_t  rp_tracks_json(void* h, char* buf, size_t cap); /* [{"kind","id","codec","language","name","default",
                                                            "playable","why","rate","channels","width","height",
                                                            "fps","rotation","display_width","display_height",
                                                            "sar","selected"}] (see DISPLAY SHAPE) */
int32_t rp_select_track(void* h, int32_t kind, int64_t id); /* sound: changes in place; video: restarts the
                                                               picture at the position; subtitle: read from the
                                                               file on a thread of its own, then shown (id 0: none;
                                                               an ERROR event if it can't be read); a TRACKS event
                                                               follows */
/* (interface version 7) shows the subtitle file at `path` over the video from now on, in place of any shown
   (NULL: none). ASS and SSA are drawn as written (libass's layout and look); the other text formats in reelport's
   own look (Segoe UI Semibold, white with a soft dark edge, sizes following the picture); a Blu-ray .sup and a
   VobSub .idx (or its .sub) as their pictures, scaled to the picture shown. The file is read before this
   returns (`code_page` as rp_subs_read's); a TRACKS event follows and rp_tracks_json marks no track selected. In a
   window and in frames for the host alike, each subtitle is on the picture its time says (start <= t < end), drawn
   at the size the picture is shown at by a thread of its own, ahead of the pictures. */
int32_t rp_subs_load(void* h, const wchar_t* path, uint32_t code_page);
/* (interface version 7) every subtitle `ms` later than its time (negative: sooner), for what is shown now and
   anything shown later in this playback; 0 puts them back. Each file opened starts at 0. */
int32_t rp_subs_delay(void* h, double ms);
/* (interface version 7) keeps subtitles above the bottom `px` pixels of the window while the host's controls cover
   them there (0: where they are); they move only as far as they need to, and a paused picture is drawn again. */
int32_t rp_subs_lift(void* h, uint32_t px);
int32_t rp_chapter_count(void* h);              /* Matroska chapters; MP4 chapter tracks (or Nero chpl); a DVD
                                                   title's */
int32_t rp_chapter_get(void* h, int32_t i, double* start, double* end, char* title, size_t cap);
/* (interface version 13) chapter calls for any file with chapters: go to chapter i (0-based), the exact frame of its
   start; the next one (RP_E_NOT_FOUND in the last); the previous one when within 1 s of this chapter's start, else
   this chapter's start. A call made before the position has caught up with the last one counts from its target. */
int32_t rp_chapter(void* h, int32_t i);
int32_t rp_chapter_next(void* h);
int32_t rp_chapter_prev(void* h);
/* (interface version 13) the DVD playing (see DVD TITLES): title n (1-based) from its start, in the same window
   (RP_E_UNSUPPORTED: not a disc's title; RP_E_NOT_FOUND: no such title); its titles as rp_disc_titles_json gives
   them, with "playing": the title playing. (interface version 15) A Blu-ray: title n of index.bdmv, the playlist its
   HDMV commands play (RP_E_UNSUPPORTED for a BD-J title), and rp_titles_json its playlists with "playing": the
   playlist playing */
int32_t rp_title(void* h, int32_t n);
size_t  rp_titles_json(void* h, char* buf, size_t cap);
/* (interface version 15) the Blu-ray playing (see BLU-RAY): playlist n (its file's number) from its start, in the
   same window (RP_E_UNSUPPORTED: not a Blu-ray; RP_E_NOT_FOUND: no such playlist) */
int32_t rp_playlist(void* h, int32_t n);
/* (interface version 14) a DVD played as a whole (see DVD MENUS): a remote's key: the arrows select the button they
   point to, activate runs the selected button's command (with no buttons, it goes on past a still), the menu keys go
   to the title menu or the root menu (from a title, keeping where it was), resume goes back there. Done before it
   returns (a new part of the disc is loaded in
   the same window). RP_E_NOT_FOUND: nothing for that key here (no buttons, no such menu, no place to go back to). */
#define RP_DVD_UP          1
#define RP_DVD_DOWN        2
#define RP_DVD_LEFT        3
#define RP_DVD_RIGHT       4
#define RP_DVD_ACTIVATE    5
#define RP_DVD_TITLE_MENU  6
#define RP_DVD_ROOT_MENU   7
#define RP_DVD_RESUME      8
int32_t rp_dvd_key(void* h, int32_t key);
/* the pointer at (x, y) in the picture's stored pixels (720 x 480 or 720 x 576): the button there is selected, and
   with `activate` not 0 activated; returns its number, 0 when no button is there, or an error code */
int32_t rp_dvd_point(void* h, int32_t x, int32_t y, int32_t activate);
/* goes to menu 2 (title), 3 (root), 4 (subpicture), 5 (audio), 6 (angle) or 7 (chapter); from a title it keeps where
   it was for resume. RP_E_NOT_FOUND: the disc has none. */
int32_t rp_dvd_menu(void* h, int32_t menu);

/* ---- pictures ---- */
/* The picture on screen as BGRA, 4 octets a pixel, rows top down, no padding. With buf NULL or too small:
   RP_E_BUFFER and the size in *width, *height (needs width * height * 4 octets). Video only. */
int32_t rp_snapshot(void* h, uint8_t* buf, size_t cap, uint32_t* width, uint32_t* height);

/* ---- DISPLAY SHAPE (interface version 8) ----
   A video whose stored pixels are not square (a DVD's 720 x 576 made to show 16:9, HDV's 1440 x 1080, a VCD) is shown
   at its display shape: in the window, full screen, frames for the host (a box of 0 x 0 gives the display size) and
   rp_strip's pictures. The shape of a pixel (the sample aspect ratio, "sar" as "width:height") is the container's when
   it says one (MP4 pasp, Matroska's DisplayWidth and DisplayHeight, a Matroska track with neither counting as square
   as RFC 9559 says), else the stream's (H.264 and HEVC aspect_ratio_idc, Extended_SAR included), else square; a track
   FFmpeg decodes shows at the shape FFmpeg gives it. "display_width" and "display_height" in the track list, the probe
   and rp_stats are the stored width scaled by that shape, the height kept; "width" and "height" stay the stored size.
   rp_snapshot keeps the stored pixels (the decoded picture as it is). */

/* ---- frames for the host (interface version 5) ----
   A session opened with RP_HOST_FRAMES makes no window. It decodes and keeps its sound clock as a window's session
   does (play, pause, seek, steps, speed, rp_pause_at), and each picture it would show is scaled on the graphics card
   to fit a box the host sets (its display shape kept, never above its display size, turned as the file says) and handed
   over: only the newest is kept, so a host slower than the video skips frames instead of falling behind. The
   picture stays in graphics memory the processor can read until the host copies it out with rp_frame_take: that
   copy is the only one on the processor. The window calls (rp_set_rect, full screen, overlay) give
   RP_E_UNSUPPORTED; rp_window gives 0. */
typedef struct rp_frame {
    uint32_t size;    /* sizeof(rp_frame), set by the host */
    uint32_t width;   /* BGRA, 4 octets a pixel, rows top down */
    uint32_t height;
    uint32_t stride;  /* octets from row to row in the host's buffer: width * 4 */
    double pts;       /* the frame's time in seconds */
    uint64_t seq;     /* 1, 2, 3, ... in the order the frames were drawn (it carries on over rp_load) */
    uint64_t skipped; /* frames replaced by a newer one before the host took them, so far */
    uint32_t flags;   /* RP_FRAME_PREVIEW */
    uint32_t reserved;
} rp_frame;
#define RP_FRAME_PREVIEW 1u /* a seek's keyframe, shown while the seek decodes on to its own frame (which follows,
                               unless a newer seek replaces it); an rp_frame without flags (size 40) is filled up to
                               skipped. Once rp_seek, rp_seek_fast or rp_stop returns, no frame drawn for an earlier
                               position is handed over (the one waiting is withdrawn, counted as skipped). */
/* 1: the newest frame not taken yet is copied into buf; 0: none new since the last take; RP_E_BUFFER: buf is NULL
   or smaller than width * height * 4 (info says the size; the frame stays waiting) */
int32_t  rp_frame_take(void* h, uint8_t* buf, size_t cap, rp_frame* info);
int32_t  rp_frames_size(void* h, uint32_t width, uint32_t height); /* the box (0: no limit); the frame on show is
                                                                      drawn again when its size changes */
intptr_t rp_frames_event(void* h);  /* an auto-reset event set when a new frame waits (Mac,
    Linux: a file descriptor readable while one waits, to watch only); valid until rp_close */
int32_t  rp_frames_counts(void* h, uint64_t* drawn, uint64_t* skipped);
/* while playing, pause on the first frame at or after `seconds` (negative: none); a seek, a step, a stop or a pause
   clears it, and so does reaching it. Video only (any session, with or without a window) */
int32_t  rp_pause_at(void* h, double seconds);

/* ---- files without a session (interface version 5) ---- */
typedef int32_t (*rp_frame_cb)(void* ctx, uint32_t index, double pts, const uint8_t* data, size_t len,
                               uint32_t w, uint32_t h); /* a picture (rp_strip: BGRA; rp_decode_frames: NV12 or P010);
                                                           return 0 to go on */
/* rp_media_json's object for a file, read without a session or a graphics device (tracks also give "rotation":
   counter-clockwise degrees, 0, 90, 180 or -90, as FFmpeg reports it); 0 when reelport can't read it
   (rp_last_error says why) */
size_t  rp_probe_json(const wchar_t* path, char* buf, size_t cap);
/* `count` pictures spread along a video, `height` tall, for a timeline: picture i is the frame nearest the middle of
   the i-th share of the length (a video over 60 s: the keyframe nearest it), BGRA to `cb` (data is width * height * 4
   octets, rows top down) with its time; the graphics card decodes and scales (drawn up to 4 times as big each way and
   averaged down, so small pictures do not alias), no window. Returns the pictures made, or
   a negative code (RP_E_IO: reelport can't read or decode the file, rp_last_error says why; for a web address
   RP_E_NETWORK, RP_E_NOT_FOUND or RP_E_CERTIFICATE when it can't be read) */
int32_t rp_strip(const wchar_t* path, uint32_t count, uint32_t height, uint32_t flags, rp_frame_cb cb, void* ctx);
/* makes the graphics device sessions opened with `flags` will use and keeps it for the next one, so the first
   session of a process does not wait for it (about 200 ms here); a session opened while it runs waits for it and
   takes it. Blocks while the device is made: call it from a thread of your own. 1: made, 0: one was kept already,
   RP_E_DEVICE: none can be made */
int32_t rp_warm(uint32_t flags);

/* ---- FFmpeg, the fallback (interface version 8) ----
   When reelport can't read a file's container, or can't decode its video or sound track itself, and FFmpeg's path is
   set, FFmpeg decodes that track (a process of its own per track, no console window, ended with the session or the
   file) and writes it to reelport through a pipe: pictures as planar 4:2:0, 8-bit or 10-bit (10 bits and more;
   rp_decode_frames gives them as NV12 or P010), interlaced ones deinterlaced, alpha dropped; sound as 32-bit float. Times stay the file's own; a seek starts FFmpeg again and
   shows the frame at the time asked. Tracks, length and chapters come from reelport's own reading, else from ffprobe
   beside ffmpeg.exe. Files reelport plays itself never go through FFmpeg. With no path set such a file stops with
   RP_E_NEEDS_FFMPEG (rp_probe_json then gives 0, rp_last_error saying FFmpeg may play it). rp_media_json's and
   rp_probe_json's tracks give "ffmpeg": true for a track FFmpeg decodes. */
/* ffmpeg.exe's path for the fallback, for every session from now on (files opened after the call); NULL or "" for
   none. RP_E_NOT_FOUND: no file there (the path set before stays) */
int32_t rp_set_ffmpeg(const wchar_t* path);
size_t  rp_ffmpeg(char* buf, size_t cap);  /* the path set, UTF-8; 0 when none */

/* ---- web addresses (interface version 9; see WEB ADDRESSES above) ---- */
/* the user agent sent with every web request from now on: printable ASCII, 1 to 128 characters; NULL or "" for
   "reelport/<version>". RP_E_ARG for anything else */
int32_t rp_set_user_agent(const wchar_t* agent);

/* ---- RTSP cameras (interface version 11; see RTSP above) ----
   the user name and password this session's loads from now on ask an RTSP camera with (a load already playing
   keeps what it had); in memory only. `flags` 1: Basic (the password readable on the network) may be used when it
   is the only scheme the camera offers (the user agreed). `user` NULL or "" forgets them */
int32_t rp_set_credentials(void* h, const wchar_t* user, const wchar_t* password, uint32_t flags);

/* ---- playlists (interface version 10; see RADIO above) ----
   the entries of the playlist at `path` (a file or an address: PLS, ASX, XSPF, an M3U of addresses or an IPTV list),
   lists inside it read in their place (8 deep at most; one naming itself stops there), as UTF-8 JSON: {"kind",
   "title", "entries": [{"url", "title", "creator", "length"}], "skipped", "depth_limited"}. XML with a DOCTYPE is
   refused. An IPTV list's entries also have "tvg_id", "tvg_name", "logo", "chno" and "group" (group-title, else the
   #EXTGRP before it), each only when given; the list has "attributes" (its #EXTM3U line's, [[name, value], ...]),
   "options_ignored" (#EXTVLCOPT, #KODIPROP, #EXTHTTP lines) and "local_left_out" (a list from the web keeps network
   entries only: file, drive and share entries are left out), each only when there are any. Logos and guides are
   never fetched. At most 100,000 entries and 64 MiB. A udp:// entry is kept as it is. 0 when it can't be read or
   holds nothing reelport plays (rp_last_error says why); returns the full length, `buf` gets as much as fits (the
   JSON is kept 30 s for the same path, so asking again with a buffer that fits doesn't read the list again) */
size_t  rp_read_list(const wchar_t* path, char* buf, size_t cap);

/* ---- subtitle files (interface version 6) ----
   rp_subs_read reads a subtitle file's `len` bytes (SubRip, WebVTT, ASS, SSA, SAMI, TTML/DFXP, SBV, SubViewer 2,
   MicroDVD, MPL2, LRC) in any Unicode encoding or a Windows code page (`code_page`, 0 to guess it). `fps`: the
   video's frame rate for MicroDVD files that give none (0: 23.976 is assumed); `duration_ms`: where lyrics' last
   line ends (0: 5 s after it starts). Returns UTF-8 JSON in a buffer of *out_len octets that rp_subs_free gives
   back, or null when the bytes aren't subtitles reelport reads (rp_last_error says why):
   {"format": "Srt" | "WebVtt" | "Ass" | "Ssa" | "Sami" | "Ttml" | "Sbv" | "SubViewer" | "MicroDvd" | "Mpl2" | "Lrc",
    "code_page": 65001 (UTF-8), 1200/1201 (UTF-16 LE/BE) or the legacy page read, "fps": null or the rate used,
    "fps_assumed": true when that is the 23.976 default, "cues": [[start_ms, end_ms, text, raw, settings], ...]
    (text without markup, lines joined by \n; raw as written, null when it is the same as text; settings:
    WebVTT cue settings, SubRip's box, TTML's region), "script": null, or for ASS/SSA {"info": [[key, value]], "styles": [{name, font, size,
    primary, secondary, outline_colour, back (0xAABBGGRR), bold, italic, underline, strike, scale_x, scale_y,
    spacing, angle, border_style, outline, shadow, alignment (numpad 1-9), margin_l, margin_r, margin_v,
    encoding}], "events": [[layer, style, name, margin_l, margin_r, margin_v, effect], ...] (one per cue)}} */
uint8_t* rp_subs_read(const uint8_t* bytes, size_t len, uint32_t code_page, double fps, double duration_ms,
                      size_t* out_len);
/* the cues of text subtitle track `id` (its number in rp_probe_json's tracks) of a Matroska, WebM, MP4 or
   QuickTime file, as rp_subs_read's JSON (format Srt, Ass, Ssa, WebVtt or MovText); null when it can't be read */
uint8_t* rp_subs_track(const wchar_t* path, uint64_t id, size_t* out_len);
void     rp_subs_free(uint8_t* buf, size_t len);  /* a buffer from rp_subs_read or rp_subs_track */

/* ---- events ---- */
int32_t rp_set_callback(void* h, rp_event_cb cb, void* ctx);   /* NULL: back to the queue */
int32_t rp_next_event(void* h, rp_event* ev, uint32_t timeout_ms); /* RP_OK, RP_E_TIMEOUT, RP_E_STATE (a
                                                                      callback is set), RP_E_CLOSED */

/* ---- the window ---- */
intptr_t rp_window(void* h);                    /* the HWND (0 if there is none) */
int32_t rp_is_open(void* h);                    /* 1 until the window is closed */
int32_t rp_wait(void* h, uint32_t ms);          /* 1 once the window is closed (or a dead handle), 0 still open */
int32_t rp_set_rect(void* h, int32_t x, int32_t y, int32_t width, int32_t height); /* a child: in its parent's
                                                   client area; a window of its own: its outer rectangle */
int32_t rp_set_fullscreen(void* h, int32_t on); /* windows of their own (a child: RP_E_UNSUPPORTED); Esc leaves
                                                   (without RP_HOST_INPUT, Esc outside full screen closes) */
int32_t rp_fullscreen(void* h);                 /* 1 when full screen was asked for */
/* A window of reelport's kept over a rectangle of the video window (client coordinates; width or height 0
   hides it) for the host's controls: the host puts its own window into it (rp_overlay_window). It follows a
   window of its own as it moves; a host moving a child video window calls rp_set_overlay again. */
int32_t  rp_set_overlay(void* h, int32_t x, int32_t y, int32_t width, int32_t height);
intptr_t rp_overlay_window(void* h);            /* 0 until made (on the window thread, just after) */

/* ---- the visualizer (interface version 4) ----
   What a sound file shows with no picture: drawn on the graphics card by a thread of its own into a window the
   host gives (the host keeps and sizes it; reelport makes a swap chain on it and draws its whole client area: a
   rounded card on the background colour, the bars or meters inside), from the sound sent to the sound device
   (before the volume, so a muted or quiet file still shows), each frame drawn for the moment DXGI says it
   reaches the screen, by the device's position. Bars: a spectrum in 1/6-octave bands (1/3 in a narrow window)
   from 50 Hz to 16 kHz, centred on 1 kHz, -66 to -6 dB (0 dB: a full-scale sine). Levels: a meter per channel,
   -60 to 0 dBFS, the peak held 1.5 s. It draws only while a file plays and the window is visible (a style, colour
   or size change while paused is drawn once); paused, ended, hidden or minimised, it does no graphics work. */
#define RP_VISUAL_OFF    0
#define RP_VISUAL_BARS   1 /* the default */
#define RP_VISUAL_LEVELS 2
#define RP_THEME_SYSTEM  0 /* Windows' app theme, dark or light */
#define RP_THEME_LIGHT   1
#define RP_THEME_DARK    2
#define RP_VISUAL_LOG    1u /* rp_visual_attach: keep a log of the frames drawn (rp_visual_log), for measuring */
#define RP_VISUAL_HOST   2u /* rp_visual_attach with hwnd 0: no window (the only way off Windows). The host gives the size
                               (rp_visual_size), asks for the frames one after another with rp_visual_snapshot (at most
                               60 a second while playing) and shows them; they are drawn on the processor */
typedef struct rp_visual_colours { /* 0xRRGGBB each */
    uint32_t background; /* around the card (the host's own background) */
    uint32_t surface;    /* the card */
    uint32_t border;
    uint32_t bar;        /* the bars, the meters' fill */
    uint32_t bar_low;    /* the bars' foot, the meters' track */
    uint32_t peak;       /* the peak marks */
    uint32_t hot;        /* a meter past -6 dBFS */
} rp_visual_colours;
int32_t rp_visual_attach(void* h, intptr_t hwnd, uint32_t flags); /* draw into hwnd (again: move there); 0: stop
                                                   and let the graphics device go. The window must outlive it */
int32_t rp_visual_size(void* h, uint32_t width, uint32_t height, float scale); /* with RP_VISUAL_HOST: the frames' size
                                                   in pixels, and the screen's scale (1 at 96 DPI) */
int32_t rp_visual_style(void* h, int32_t style);  /* RP_VISUAL_...; RP_E_STATE before rp_visual_attach */
int32_t rp_visual_colours(void* h, const rp_visual_colours* light, const rp_visual_colours* dark,
                          int32_t theme);         /* NULL: Latheport's own palette; theme: RP_THEME_... */
size_t  rp_visual_stats(void* h, char* buf, size_t cap); /* JSON: style, frames, redraws, drawing, size, rate,
                                                   channels, band centres and levels (dB), channel peaks (dBFS),
                                                   ahead_ms, adapter, error */
size_t  rp_visual_log(void* h, char* buf, size_t cap);   /* with RP_VISUAL_LOG: the frames drawn since the last call,
                                                   one JSON object a line (taken out of the log) */
int32_t rp_visual_snapshot(void* h, uint8_t* buf, size_t cap, uint32_t* width, uint32_t* height); /* the next
                                                   frame drawn (one is drawn for it), BGRA as rp_snapshot */

/* ---- discs (interface version 12; see DISCS above) ---- */
#define RP_SECTOR 2048          /* octets in a sector */
#define RP_DISC_ISO9660  1u     /* rp_disc_open flags: read the ISO 9660 side even when the disc has UDF */
#define RP_DISC_NO_JOLIET 2u    /* ISO 9660's primary names even when Joliet names are there */
#define RP_DISC_TEST_WRONG_EXTENT 0x80000000u /* test aid: the largest file's first extent read one sector off */
/* A block source the host supplies. reelport calls read from any thread, one call at a time, for at most 256
   sectors a call, and never for sectors at or past `sectors`; close once, when the disc is closed (also when
   rp_disc_open_source fails). */
typedef struct rp_block_source {
    uint32_t size;      /* sizeof(rp_block_source) */
    uint32_t reserved;
    void* ctx;          /* handed to the callbacks */
    uint64_t sectors;   /* how many sectors the medium has */
    /* fills count * 2048 octets of buf with the sectors from `sector` on; returns the sectors read (count when all
       were: anything less is a short read, an error), or a negative number on an error */
    int32_t (*read)(void* ctx, uint64_t sector, uint32_t count, uint8_t* buf);
    void (*close)(void* ctx);  /* may be NULL */
    const char* name;   /* UTF-8, said in errors (may be NULL); copied */
} rp_block_source;
/* opens a disc: an image file, a disc folder, or a drive or volume (see DISCS); NULL on failure (rp_last_error says
   why; rp_last_code RP_E_NOT_FOUND when nothing is there, else RP_E_IO) */
void*   rp_disc_open(const wchar_t* path, uint32_t flags);
/* opens a disc from a host's block source, which reelport owns from this call on (NULL on failure: RP_E_ARG for a
   source without a read callback, else RP_E_IO) */
void*   rp_disc_open_source(const rp_block_source* src, uint32_t flags);
int32_t rp_disc_close(void* d);
/* UTF-8 JSON: {"source": "image" | "folder" | "drive" | "host", "name", "sectors" (null for a folder),
   "file_system" ("UDF 2.50", "ISO 9660 (Joliet)", "ISO 9660", "folder", ...), "label", "layout" ("dvd": a
   VIDEO_TS/VIDEO_TS.IFO, "bluray": a BDMV/index.bdmv, else "other"), "notes": [what was damaged and left out],
   "files": [{"path", "size", "sector"}] (paths from the root with "/" between names; "sector": where the file
   starts on the disc, null when it has none), "folders": [paths]} */
size_t  rp_disc_json(void* d, char* buf, size_t cap);
/* up to `len` octets from `offset` of the file at `path` (UTF-8, "/" or "\" between names, any case) into buf;
   *got: the octets read (fewer than len only at the file's end). RP_E_NOT_FOUND: no such file; RP_E_UNSUPPORTED: a
   folder; RP_E_IO: a read failed (the text names the sector) */
int32_t rp_disc_read(void* d, const char* path, uint64_t offset, uint8_t* buf, size_t len, size_t* got);
/* `count` sectors from `sector` on, as the block source gives them (count * 2048 octets); RP_E_UNSUPPORTED for a
   folder */
int32_t rp_disc_sectors(void* d, uint64_t sector, uint32_t count, uint8_t* buf);
/* (interface version 13) a DVD's titles, UTF-8 JSON: {"layout": "dvd", "source", "name", "file_system", "label",
   "provider", "region_mask", "first_play_title" (null when the disc starts with no title), "default_title" (what the
   disc's path alone plays), "notes" (information files read from their .BUP copies, title sets that can't be read),
   "titles": [{"title", "titleset", "title_in_set", "length" (seconds, by the program chains' playback times),
   "chapters": [{"start", "length"}] (by the cells' playback times), "angles", "cells", "sectors", "video": {"format",
   "aspect", "width", "height", "mpeg2", "letterboxed", "pan_scan", "letterbox", "film"}, "audio": [{"stream",
   "format" ("AC-3", "LPCM", "MPEG-1 audio", "MPEG-2 audio", "DTS"), "language" (two letters, "" when the disc gives
   none), "channels", "rate", "bits" (LPCM), "extension", "stream_id" (the track id rp_tracks_json gives it), "name"}],
   "subpictures": [{"stream", "language", "extension", "stream_id", "name"}]}] (a title that can't be read: {"title",
   "error"})}. 0 with RP_E_UNSUPPORTED for a disc with no VIDEO_TS/VIDEO_TS.IFO, RP_E_PROTECTED for one that is not
   played, RP_E_IO when VIDEO_TS.IFO and its copy can't be read.
   (interface version 15) A Blu-ray's: {"layout": "bluray", "names" ("bdmv", "avchd"), "source", "file_system",
   "label", "navigation" ("hdmv", "bd-j": any title or the first play in BD-J), "menus" (a playlist carries
   interactive graphics), "first_play" (the playlist the disc's path plays), "main" (the main feature: the longest
   playlist not a copy of another), "titles": [{"number", "object" (HDMV object, or the BD-J object's name), "bdj",
   "interactive"}], "playlists": [{"number", "seconds", "chapters" [seconds], "items", "clips", "audio" and
   "subtitles" [{"pid", "codec", "language", "name"}], "menu", "folded" (null, "short": under 20 s, "same as N": the
   same clips and times as playlist N)}], "list" (the title list: playlists not folded, longest first, the main
   feature first), "notes"} */
size_t  rp_disc_titles_json(void* d, char* buf, size_t cap);

/* ---- cameras and microphones (interface version 16) ----
   Cameras and capture cards come through Media Foundation, microphones through WASAPI capture in shared mode, in the
   device's own format (never changed). A camera is shown through the same Direct3D 11 renderer as playback, each frame
   the moment it comes: in a window the host gives (drawn into whole; the host keeps its message loop running) or, for
   hwnd 0, in a window of its own (RP_HIDDEN: made but never shown). NV12 goes to the screen as it is, YUY2 is repacked
   to NV12 on the way, MJPEG and other formats are decoded by Windows' own decoder (a format's "path": "direct",
   "repacked", "decoded"). Frame and sound times are on the performance counter (rp_clock, the clock Python's
   time.perf_counter reads), so a host can put the two side by side. Windows' privacy settings are only read, never
   changed: when camera or microphone access is off for desktop apps, opening fails with RP_E_DENIED and a sentence
   that names the switch.
   Errors (rp_last_error has the sentence): RP_E_NOT_FOUND no such device; RP_E_BUSY another app holds it; RP_E_DENIED
   access refused (the privacy settings or another refusal); RP_E_UNSUPPORTED a format the device doesn't offer or
   refuses; RP_E_GONE the device was unplugged (or a virtual camera removed) while open; RP_E_DEVICE anything else.
   A camera that fails while open goes to RP_STATE_ERROR; rp_camera_stats' "error" and "code" say why. */
#define RP_E_BUSY   (-17) /* (interface version 16) the camera or microphone is in use by another app */
#define RP_E_DENIED (-18) /* (interface version 16) access refused: Windows' privacy settings, or another refusal */
#define RP_E_GONE   (-19) /* (interface version 16) the device was unplugged or switched off while open */
#define RP_MIC_LOOPBACK 1u /* rp_mic_open: what the default sound output plays instead of a microphone (a test aid) */

typedef struct rp_camera_options {
    uint32_t size;        /* sizeof(rp_camera_options) */
    uint32_t flags;       /* RP_HIDDEN */
    intptr_t hwnd;        /* the window to draw into; 0: a window of its own */
    uint32_t width, height; /* the format: 0 for any (the largest up to 1920x1080, then the fastest, then NV12, YUY2, */
    double fps;           /*   MJPEG); a format the camera doesn't offer is refused (RP_E_UNSUPPORTED), never a near one */
    char subtype[8];      /* "NV12", "YUY2", "MJPG", ... or "" for any */
} rp_camera_options;

double  rp_clock(void);                                   /* performance-counter seconds */
size_t  rp_cameras_json(char* buf, size_t cap);           /* [{"id","name"}]; "id" is the device's symbolic link */
size_t  rp_camera_formats_json(const char* id, char* buf, size_t cap); /* [{"index","width","height","fps","fps_num",
                                                             "fps_den","subtype","path"}] in the device's order */
void*   rp_camera_open(const char* id, const rp_camera_options* opts); /* returns once the camera took the format
                                                             (NULL on failure); the first frame follows */
int32_t rp_camera_close(void* c);                         /* stops it and closes its own window */
int32_t rp_camera_state(void* c);                         /* RP_STATE_OPENING until the first frame is shown, PLAYING,
                                                             ERROR (failed while open), CLOSED (its window closed) */
size_t  rp_camera_stats(void* c, char* buf, size_t cap);  /* {"width","height","fps","subtype","path","output" ("NV12"
                                                             or "YUY2": what the reader hands over),"frames","shown",
                                                             "gaps" (a frame's time more than 1.5 periods after the
                                                             last),"type_changes","first_frame_ms","first_shown_ms"
                                                             (from rp_camera_open),"last_time","last_arrived",
                                                             "last_shown" (rp_clock seconds),"hwnd","error","code"} */
size_t  rp_camera_log(void* c, char* buf, size_t cap);    /* the frames since the last call: [[time, arrived, shown]]
                                                             (the frame's own time, when reelport got it, when it was
                                                             presented; 0: not shown); the last 4,096 are kept */
int32_t rp_camera_snapshot(void* c, uint8_t* buf, size_t cap, uint32_t* width, uint32_t* height); /* the next frame,
                                                             BGRA at its stored size (up to 5 s: RP_E_TIMEOUT) */
int32_t rp_camera_frame(void* c, uint32_t max_width, uint32_t max_height, uint8_t* buf, size_t cap, uint32_t* width,
                        uint32_t* height);                /* the next frame made smaller to fit, for a host that shows
                                                             the camera itself (no window): a call made before the
                                                             next frame comes gets that one. RP_E_BUFFER: the size it needs is written */
size_t  rp_mics_json(char* buf, size_t cap);              /* [{"id","name","default"}] */
void*   rp_mic_open(const char* id, uint32_t flags);      /* NULL or "": the default microphone; NULL on failure */
int32_t rp_mic_close(void* m);
int32_t rp_mic_level(void* m, double* peak, double* rms);  /* over the last 50 ms, 0 to 1; the error code once it
                                                             failed (RP_E_GONE: unplugged) */
size_t  rp_mic_read(void* m, float* buf, size_t frames, double* first_time); /* frames not yet read (interleaved
                                                             floats), the rp_clock time of the first; the last 10 s are
                                                             kept */
size_t  rp_mic_stats(void* m, char* buf, size_t cap);     /* {"rate","channels","bits","float","loopback","frames",
                                                             "queued","glitches","overrun","first_time","last_time",
                                                             "error","code"} */
int32_t rp_debug_capture(int64_t* out /* 4: cameras, camera threads, microphones, microphone threads open now */);

/* ---- recording (interface version 17; see RECORDING above) ---- */
#define RP_RECORD_SOFTWARE 1u /* Windows' software H.264 encoder even when the graphics card has one */

typedef struct rp_record_options {
    uint32_t size;          /* sizeof(rp_record_options) */
    uint32_t flags;         /* RP_RECORD_SOFTWARE */
    uint32_t video_bitrate; /* bits a second; 0: 0.12 bits a pixel (1280x720 30 fps 3.3 Mb/s, 1920x1080 60 fps 14.9) */
    uint32_t reserved;
} rp_record_options;

void*   rp_record_start(void* camera, void* mic, const wchar_t* path, const rp_record_options* opts); /* mic NULL: no
                                                             sound; path: an .mp4 that isn't there yet (its folder
                                                             must be); returns once the encoders are set up (NULL on
                                                             failure: rp_last_error says why) */
size_t  rp_record_stats(void* r, char* buf, size_t cap);  /* {"path","width","height","fps","sound","encoder",
                                                             "hardware","fragmented","frames","dropped","audio_frames",
                                                             "silence_added","audio_trimmed" (seconds),"seconds" (the
                                                             newest frame's time in the file),"bytes","finished","error",
                                                             "code"} */
size_t  rp_record_stop(void* r, char* buf, size_t cap);   /* stops, finishes the file (returns once it is written) and
                                                             gives the numbers at the end as rp_record_stats does; the
                                                             handle is dead afterwards */
int32_t rp_camera_snapshot_png(void* c, const wchar_t* path); /* the camera's next frame as PNG (24-bit, its own size);
                                                             a file already there is refused */
int32_t rp_debug_recordings(void);                        /* recordings writing now */
int32_t rp_pattern_frame(uint32_t w, uint32_t h, uint32_t n, uint32_t us, uint8_t* buf, size_t cap); /* test aid: the
                                                             test pattern's frame n (sent at us microseconds, low 32
                                                             bits) as NV12, w x h x 3 / 2 octets */

/* ---- whole-file sound, for editors (interface version 18) ---- */
void*   rp_sound_open(const wchar_t* path, int64_t track); /* a file's sound (track: an id from rp_tracks_json, or
                                                             negative for the first sound track) to be read from start
                                                             to end; NULL on failure (rp_last_error) */
size_t  rp_sound_info(void* s, char* buf, size_t cap);    /* {"rate","channels","mask","bits","float","duration",
                                                             "codec","container"} */
int64_t rp_sound_read(void* s, float* buf, size_t frames); /* up to `frames` frames, 32-bit floats, channels
                                                             interleaved, at the track's own rate: frame n is always the
                                                             track's frame n (samples before the start dropped, gaps
                                                             filled with silence); 0 at the end, negative on failure */
int32_t rp_sound_seek(void* s, uint64_t frame);           /* the next rp_sound_read starts exactly at `frame` */
int32_t rp_sound_close(void* s);
/* sound pushed as it goes (an editor's playback of its edit), played on the default output: resampled and mixed
   to the device's own format, timed by the device's clock */
void*   rp_feed_open(uint32_t rate, uint32_t channels);   /* NULL when there is no sound output (rp_last_error) */
size_t  rp_feed_info(void* f, char* buf, size_t cap);     /* {"rate","channels","device_rate","device_channels",
                                                             "device_bits","device_float","buffer","latency","queue"} */
int64_t rp_feed_push(void* f, const float* data, uint64_t frames); /* interleaved floats at the feed's rate and
                                                             channels; takes what fits in a quarter-second queue and
                                                             returns how many frames: push the rest a little later */
int64_t rp_feed_queued(void* f);                          /* frames pushed but not yet handed to the device */
int32_t rp_feed_play(void* f, double seconds);            /* empties the queue; what is pushed next plays as starting
                                                             at `seconds` */
int32_t rp_feed_stop(void* f, double seconds);            /* empties the queue and stops, paused at `seconds` */
int32_t rp_feed_pause(void* f, int32_t pause);            /* pauses (1) or goes on (0), keeping the queue */
double  rp_feed_now(void* f);                             /* the time, in rp_feed_play's seconds, of the sound the
                                                             speakers play now (NaN for a bad handle) */
int32_t rp_feed_close(void* f);

/* ---- An editor's effects (interface version 18): run in place over interleaved doubles. No handles: the caller keeps
 * each effect's memory (`state`, zeros to start, `state_len` numbers) between calls, so blocks of any length give the
 * samples one long call would. Samples must be finite. 1 to 64 channels. Any thread; one call at a time per state.
 *
 * Biquads in series: coef holds b0, b1, b2, a1, a2 (a0 = 1) for each of 1 to 64 bands; state_len 2 x channels x bands. */
int32_t rp_rack_biquads(double* x, uint64_t frames, uint32_t channels, const double* coef, uint32_t bands,
                        double* state, size_t state_len);
/* A compressor. set: threshold (dB), 1 / ratio, knee (dB), attack and release factors (exp(-1 / (seconds x rate))),
 * make-up (dB), link (0 each channel alone to 1 all together), detector (0 decoupled, 1 branching); state_len
 * 2 x channels. */
int32_t rp_rack_compress(double* x, uint64_t frames, uint32_t channels, const double* set, double* state,
                         size_t state_len);
/* A limiter: no sample passes `ceiling` (dB); the sound comes out `lookahead` frames late. release as above;
 * state_len 1 + lookahead x (2 + channels). */
int32_t rp_rack_limit(double* x, uint64_t frames, uint32_t channels, double ceiling, double release,
                      uint32_t lookahead, double* state, size_t state_len);
/* A noise gate, in place. set (7 numbers): open and close levels (linear amplitude, the follower's), hold (frames), the
 * follower's decay and the gain's attack and release factors (exp(-1 / (seconds x rate)), 0 for at once), closed gain
 * (linear). state_len 4: follower, open (0 or 1), frames below the close level, gain; the first three 0 and the gain
 * the closed gain to start. mask: NULL, or `frames` bytes that get 1 for each frame the gate is open. */
int32_t rp_rack_gate(double* x, uint64_t frames, uint32_t channels, const double* set, double* state,
                     size_t state_len, uint8_t* mask);

/* ---- FLAC frames for the sound editor's export (interface version 18) ---------------------------------------------
 * Codes `frames` x `channels` interleaved samples (`bits` 4 to 24, each one in range; 1 to 8 channels; `rate` 1 to
 * 655350) as whole FLAC frames of `block` samples (1 to 65535; the last frame shorter when the samples end inside
 * one), numbered from `first_frame` (below 2^31), at `level` 0 (fixed predictors only) to 8 (slowest, smallest). Each
 * frame holds, per channel, the cheapest of a constant, verbatim samples, a fixed predictor or an LPC predictor with
 * wasted bits taken off, Rice coded; stereo is left/right, left/side, side/right or mid/side, whichever is smallest.
 * The frames go one after another into `out` (`out_cap` bytes) and each one's size into `sizes` (one uint32 for each
 * frame, `sizes_cap` of them). `stats` (9 numbers, set, not added to) get how many frames used each stereo mode (left/
 * right, left/side, side/right, mid/side, independent channels) and then how many subframes were of each kind
 * (constant, verbatim, fixed, LPC). Returns the bytes written, or a negative error code: RP_E_ARG for a bad number,
 * a missing or misaligned array or a sample out of range, RP_E_BUFFER when `out` or `sizes` is too small. The metadata
 * blocks, the joining of runs and the MD5 are the caller's. Any thread; the same bytes as latheport's numpy coder. */
int64_t rp_flac_frames(const int32_t* samples, uint64_t frames, uint32_t channels, uint32_t bits, uint32_t rate,
                       uint64_t first_frame, uint32_t block, uint32_t level, uint8_t* out, size_t out_cap,
                       uint32_t* sizes, size_t sizes_cap, uint64_t* stats, size_t stats_cap);

/* ---- The video editor's picture (interface version 18) ---------------------------------------------------------------
 * A stage is a picture of width x height pixels (1 to 16384 a side) in 16-bit floats on the graphics card, colours
 * multiplied by their alpha. Layers are drawn on it, the first at the bottom: videos (decoded on the same device, so no
 * picture leaves the card), stills and plain colours, each with its own place (a matrix, so any move, turn, scale or
 * perspective), crop, opacity, blend mode, colour table, mask and colour key. Clips, stills and tables have numbers above
 * 0, one count for all of them. Any thread; calls on one stage wait for each other. Functions returning a number give a
 * negative error code on failure (rp_last_error). */
typedef struct {
    uint32_t what;           /* a clip's or a still's number; 0: the plain colour below; 0xFFFFFFFF: the stage's own
                                picture (when drawing into a still) */
    uint32_t blend;          /* 0 normal, 1 dissolve, 2 darken, 3 multiply, 4 color burn, 5 linear burn, 6 darker color, 7 lighten,
                                8 screen, 9 color dodge, 10 linear dodge, 11 lighter color, 12 overlay, 13 soft light, 14 hard
                                light, 15 vivid light, 16 linear light, 17 pin light, 18 hard mix, 19 difference, 20 exclusion,
                                21 subtract, 22 divide, 23 hue, 24 saturation, 25 color, 26 luminosity */
    double   time;           /* the time in the clip, in seconds: the last picture starting at or before it is drawn */
    float    place[9];       /* from the stage's pixels (x, y, 1) to the picture's 0 to 1, by rows (the third divides) */
    float    mask_place[9];  /* the same for the mask */
    float    crop[4];        /* the part shown, 0 to 1: left, top, right, bottom */
    float    colour[4];      /* red, green, blue, alpha; not multiplied */
    float    opacity;        /* 0 to 1 */
    float    soft;           /* how far the edges are softened, in the stage's pixels */
    float    key[4];         /* taken out (a green screen): Cb, Cr, nearer than this is clear, farther stays; key[3] 0: nothing */
    float    spill;          /* how much of the key's light is taken off what stays, 0 to 1 */
    uint32_t table;          /* a colour table's number, or 0 */
    uint32_t mask;           /* a still whose alpha says where the layer shows, or 0 */
    uint32_t mask_turned;    /* 1: where it doesn't */
    uint32_t second;         /* a still of the same size as `what` (a still too), which changes into it: */
    uint32_t change_kind;    /* 0 not at all, 1 dissolve, 2 wipe, 3 push, 4 slide, 5 through black, 6 through white, 7 circle,
                                8 clock, 9 doors */
    float    change[3];      /* how far (0 to 1), softness of the edge (0 to 1), angle in radians */
    float    clean;          /* noise taken out: its spread (the standard deviation of a colour from 0 to 1), 0: none */
    float    key_light;      /* the brightness (Y, 0 to 1) of the colour taken out: what is half clear loses the colour's share too;
                                0: only the alpha changes */
} rp_layer;

/* flags: RP_STAGE_HDR, the stage holds an HDR picture: rp_stage_read's floats are HLG's numbers (ITU-R BT.2100) in BT.2020's
 * colours, ordinary videos, stills and colours have their white at 203 cd/m2, and tables and keys work on what an ordinary
 * screen shows. In a window and as 8 bits it is shown as on an ordinary screen. */
#define RP_STAGE_HDR 4096u
void*   rp_stage_open(uint32_t width, uint32_t height, uint32_t flags);   /* NULL on failure (rp_last_error) */
int32_t rp_stage_close(void* h);
int32_t rp_stage_size(void* h, uint32_t width, uint32_t height);
int64_t rp_stage_clip(void* h, const uint16_t* path);   /* opens a video; one number shows one time in a picture */
/* 10 numbers: width, height, degrees it is turned for showing (counter-clockwise), a pixel's width by its height, seconds,
 * seconds a frame (0: not known), 1 when the graphics card decodes it, times it started again at a keyframe, the time of the
 * picture drawn last (-1: none yet), pictures decoded */
int32_t rp_stage_clip_info(void* h, uint32_t clip, double* out);
/* n 0: a new one, else in place of that one. format 0: 8-bit BGRA, 1: four floats, red first; multiplied by the alpha */
int64_t rp_stage_still(void* h, uint32_t n, uint32_t width, uint32_t height, uint32_t format, const void* pixels, size_t pitch);
/* a still that can be drawn into, empty at first (n as above) */
int64_t rp_stage_canvas(void* h, uint32_t n, uint32_t width, uint32_t height);
/* side^3 entries of four floats (red, green, blue, unused), red changing fastest; side 2 to 129 */
int64_t rp_stage_table(void* h, uint32_t n, uint32_t side, const float* data);
int32_t rp_stage_drop(void* h, uint32_t n);
/* Gets a clip that isn't on show nearer to its picture at `time`, decoding at most `most` pictures: 1 when it is there, 0 when
 * there is more to do. Drawing it at that time then takes no longer than any other picture. */
int32_t rp_stage_cue(void* h, uint32_t clip, double time, uint32_t most);
/* into 0: the stage; else a still made by rp_stage_canvas. back NULL: over what is there already */
int32_t rp_stage_draw(void* h, uint32_t into, const rp_layer* layers, uint32_t count, const float* back);
/* format 0: 8-bit BGRA (dithered), 1: four 16-bit floats, red first, 2: NV12 as encoders take it (BT.709, narrow range,
 * dithered, colours in line with the left pixel), 3: P010 (the same in ten bits; BT.2020's colours from an HDR stage). Rows
 * without gaps. 2 and 3 need an even width and height, and an HDR stage has no 2. */
int32_t rp_stage_read(void* h, uint32_t format, void* buf, size_t cap);
int32_t rp_stage_attach(void* h, intptr_t hwnd);        /* 0: in no window */
int32_t rp_stage_show(void* h, uint32_t width, uint32_t height, const float* back, uint32_t wait);

/* ---- Time stretch for the sound editor (interface version 18): the engine that plays at 0.25x to 4x, run over a
 * whole piece. A handle holds one stream of `channels` (1 to 8) interleaved floats at `rate` (8000 to 384000) Hz,
 * stretched to `speed` (0.25 to 4; any value in the range, 1 gives the input back bit for bit). The output starts
 * with the input's first frame (no latency, nothing in front) and n input frames come out as round(n / speed)
 * frames, within one frame (measured: never more than half a frame off, 0 to 1 000 000 frames). It does not depend on
 * how the input is cut into pushes or the output into pulls. Samples must be finite. Any thread; calls on one handle
 * wait for each other. A pull makes only the output it is asked for, so input pushed and not yet used stays inside:
 * push a whole piece or what rp_stretch_wanted says. A panic can't cross the interface (a release build aborts on
 * one, as the whole library does; the arguments are checked first). */
void*   rp_stretch_new(uint32_t rate, uint32_t channels, double speed);   /* NULL on failure (rp_last_error) */
/* (interface version 19) The same calls with a slower and better stretcher, for an editor: it looks ahead, takes held
 * notes and hits apart and lays each hit down once at its place. voice 0: music and everything else, 1: one voice
 * (speech, a solo), kept by its own period. Up to eight threads work on a pull. */
void*   rp_stretch_new_fine(uint32_t rate, uint32_t channels, double speed, int32_t voice);
int32_t rp_stretch_push(void* h, const float* samples, uint64_t frames);  /* RP_E_STATE after rp_stretch_finish */
int32_t rp_stretch_finish(void* h);                                       /* no more input */
int64_t rp_stretch_wanted(void* h);   /* input frames the next output still needs (0: ready, or finished) */
/* Writes up to `cap_frames` frames to `out` and returns how many (0 is not an error), or a negative error code.
 * `status` is set on success: 0 needs more input (push, or finish), 1 more output is ready (`out` was full), 2
 * finished and everything pulled. */
int64_t rp_stretch_pull(void* h, float* out, uint64_t cap_frames, int32_t* status);
int32_t rp_stretch_close(void* h);

/* ---- errors and test aids ---- */
size_t  rp_last_error(char* buf, size_t cap);   /* why this thread's last failed call failed */
int32_t rp_last_code(void);   /* (interface version 9) that failure's code (a size_t function's too: rp_probe_json
                                 gives 0 and this says RP_E_NOT_FOUND, RP_E_NETWORK, RP_E_CERTIFICATE for a web
                                 address, RP_E_NEEDS_FFMPEG for a file FFmpeg may play, else RP_E_IO); RP_OK when
                                 none */
int32_t rp_debug_live(int64_t* out /* 4: sessions, playbacks, threads, windows */);
int32_t rp_debug_commands(void* h, uint64_t* queued, uint64_t* taken, uint64_t* waiting);
uint64_t rp_debug_lost_commands(void);       /* commands lost over every playback closed so far */
int32_t rp_debug_discs(void);                /* (interface version 12) discs open now */
int32_t rp_decode_frames(const wchar_t* video, double start, uint32_t count, uint32_t flags, rp_frame_cb cb,
                         void* ctx);           /* frames decoded with no window; -1 on failure */

#ifdef __cplusplus
}
#endif
#endif
