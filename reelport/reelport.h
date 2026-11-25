/* reelport: plays sound and video without FFmpeg. The C interface of reelport.dll (Windows, x64).
 *
 * Copyright (c) Pure Tech. MIT licence.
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
 */
#ifndef REELPORT_H
#define REELPORT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define RP_API_VERSION 5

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

/* ---- input (RP_EVENT_INPUT codes) ---- */
#define RP_INPUT_KEY          1 /* a: the virtual-key code; b: modifiers held (1 Shift, 2 Ctrl, 4 Alt). Not sent
                                   for Space (the window pauses by itself) or Esc in full screen (it leaves it);
                                   a held key repeats */
#define RP_INPUT_DOUBLE_CLICK 2 /* a, b: client coordinates (left button) */
#define RP_INPUT_MOUSE_MOVE   3 /* a, b: client coordinates; at most every 50 ms, only when the mouse moved */
#define RP_INPUT_WHEEL        4 /* a: notches (positive: away from the user); b: modifiers */
#define RP_INPUT_DROP         5 /* text: a file dropped on the window (one event per file, in order) */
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
#define RP_SOFTWARE        2048u  /* decode H.264 on the processor even when the graphics card could */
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
size_t  rp_stats(void* h, char* buf, size_t cap);  /* JSON: frames shown, late, dropped, held, decoder, ... */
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
size_t  rp_media_json(void* h, char* buf, size_t cap);  /* container, duration, title, tags, chapters, tracks,
                                                             note (how the file was read: an AVI index rebuilt...) */
size_t  rp_tracks_json(void* h, char* buf, size_t cap); /* [{"kind","id","codec","language","name","default",
                                                            "playable","why","rate","channels","width","height",
                                                            "fps","rotation","selected"}] */
int32_t rp_select_track(void* h, int32_t kind, int64_t id); /* sound: changes in place; video: restarts the
                                                               picture at the position; a TRACKS event follows */
int32_t rp_chapter_count(void* h);              /* Matroska chapters; MP4 chapter tracks (or Nero chpl) */
int32_t rp_chapter_get(void* h, int32_t i, double* start, double* end, char* title, size_t cap);

/* ---- pictures ---- */
/* The picture on screen as BGRA, 4 octets a pixel, rows top down, no padding. With buf NULL or too small:
   RP_E_BUFFER and the size in *width, *height (needs width * height * 4 octets). Video only. */
int32_t rp_snapshot(void* h, uint8_t* buf, size_t cap, uint32_t* width, uint32_t* height);

/* ---- frames for the host (interface version 5) ----
   A session opened with RP_HOST_FRAMES makes no window. It decodes and keeps its sound clock as a window's session
   does (play, pause, seek, steps, speed, rp_pause_at), and each picture it would show is scaled on the graphics card
   to fit a box the host sets (aspect kept, never above the video's own size, turned as the file says) and handed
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
intptr_t rp_frames_event(void* h);  /* an auto-reset event set when a new frame waits; valid until rp_close */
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
   a negative code (RP_E_IO: reelport can't read or decode the file, rp_last_error says why) */
int32_t rp_strip(const wchar_t* path, uint32_t count, uint32_t height, uint32_t flags, rp_frame_cb cb, void* ctx);
/* makes the graphics device sessions opened with `flags` will use and keeps it for the next one, so the first
   session of a process does not wait for it (about 200 ms here); a session opened while it runs waits for it and
   takes it. Blocks while the device is made: call it from a thread of your own. 1: made, 0: one was kept already,
   RP_E_DEVICE: none can be made */
int32_t rp_warm(uint32_t flags);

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

/* ---- errors and test aids ---- */
size_t  rp_last_error(char* buf, size_t cap);   /* why this thread's last failed call failed */
int32_t rp_debug_live(int64_t* out /* 4: sessions, playbacks, threads, windows */);
int32_t rp_debug_commands(void* h, uint64_t* queued, uint64_t* taken, uint64_t* waiting);
uint64_t rp_debug_lost_commands(void);       /* commands lost over every playback closed so far */
int32_t rp_decode_frames(const wchar_t* video, double start, uint32_t count, uint32_t flags, rp_frame_cb cb,
                         void* ctx);           /* frames decoded with no window; -1 on failure */

#ifdef __cplusplus
}
#endif
#endif
