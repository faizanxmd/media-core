/*
 * Core Player on macOS: the C API the SwiftUI app (apps/mac) drives.
 *
 * A `CorePlayer` is made once per player window (`core_player_create`) with callbacks into the
 * app, then opens films (`core_player_open`, or `core_player_open_prepared` with a head start).
 * Pictures come out of VideoToolbox as CVPixelBuffers, handed to `on_frame` with the host time
 * (mach_absolute_time in nanoseconds) they should appear at: the app wraps each in a
 * CMSampleBuffer and enqueues it on an AVSampleBufferDisplayLayer whose timebase follows the
 * host clock. Sound plays through CoreAudio inside the library. Sound the Mac can't decode
 * (TrueHD, DTS-HD MA, AC-3, E-AC-3) is decoded by core-engine and sent as 16-bit PCM.
 *
 * Threads: every function may be called from any thread. Callbacks arrive on the player's own
 * threads; the app moves them where it needs them. A callback must not call
 * `core_player_destroy` (it waits for those threads). `context` must stay valid until
 * `core_player_destroy` returns; no callback runs after that.
 *
 * Strings in are UTF-8 and NUL-terminated, borrowed for the call only. Strings out that the
 * app owns (`core_player_stats`) are freed with `core_string_free`.
 */
#ifndef COREPLAYER_MACOS_H
#define COREPLAYER_MACOS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct CorePlayer CorePlayer;
typedef struct CoreHeadStart CoreHeadStart;

/* `on_event` kinds and their JSON payloads. */
enum {
    CORE_EVENT_OPENED = 1,      /* {duration, video, audio, text, tracks[], chapters[], keyframes} */
    CORE_EVENT_PHASE = 2,       /* {phase: "opening"|"buffering"|"ready"|"ended"|"failed"} */
    CORE_EVENT_VIDEO_SIZE = 3,  /* {width, height, aspect} */
    CORE_EVENT_FIRST_FRAME = 4, /* {} */
    CORE_EVENT_NETWORK = 6,     /* {trouble, film_late, saved_until_ms|null} */
    CORE_EVENT_ERROR = 7,       /* {kind, message} */
    CORE_EVENT_TRACKS = 8,      /* {audio, text}: a track choice took effect */
};

/* `CoreSnapshot.phase`. */
enum {
    CORE_PHASE_OPENING = 0,
    CORE_PHASE_BUFFERING = 1,
    CORE_PHASE_READY = 2,
    CORE_PHASE_ENDED = 3,
    CORE_PHASE_FAILED = 4,
};

/* A picture subtitle (Blu-ray PGS): `width` x `height` pixels as ARGB uint32s (native byte
 * order, not premultiplied, row by row). Its place on the frame is in the cue JSON. */
typedef struct CoreBitmap {
    const uint32_t *argb;
    uint32_t width;
    uint32_t height;
} CoreBitmap;

typedef struct CoreCallbacks {
    void *context;
    /* A player event (CORE_EVENT_*) as JSON. */
    void (*on_event)(void *context, int32_t kind, const char *json);
    /* The subtitles to show now, replacing the last ones: a JSON array of
     * {text, top} or {bitmap, x, y, w, h, cw, ch}, where `bitmap` indexes `bitmaps` and
     * cw x ch is the canvas the picture is placed on. Pointers are valid for the call only. */
    void (*on_cues)(void *context, const char *json, const CoreBitmap *bitmaps, size_t count);
    /* A decoded picture (a CVPixelBufferRef, borrowed: retain it to keep it) to show at host
     * time `display_at_ns`. `pts_us` is its time in the film. */
    void (*on_frame)(void *context, void *pixel_buffer, int64_t pts_us, int64_t display_at_ns);
    /* Pictures handed over and not yet shown are stale (a seek): drop them. */
    void (*on_video_flush)(void *context);
} CoreCallbacks;

typedef struct CoreOpenOptions {
    /* core://host:port/<id> (core-engine), or http(s):// to the file. */
    const char *url;
    /* The Authorization header's value ("Bearer mc_…"), or NULL. */
    const char *authorization;
    /* More request headers, "Name: value" each. */
    const char *const *headers;
    size_t header_count;
    /* Where to begin, in microseconds. */
    int64_t start_us;
    /* Languages in order of preference, comma-separated ("en,hi"); NULL or "" for the file's
     * default. */
    const char *audio_languages;
    const char *subtitle_languages;
    /* Subtitles turned on; neither on nor off (a first open): the file's default track shows. */
    bool subtitles_on;
    bool default_subtitles;
    /* Prefer SDH (hearing impaired) subtitles. */
    bool sdh;
    /* Subtitle files beside the film: "uri|mime|language|label|forced|sdh" each (forced and
     * sdh are 0 or 1). */
    const char *const *sidecars;
    size_t sidecar_count;
    /* The display's refresh rate in Hz (0: 60). */
    double refresh_hz;
    /* The most sound channels the output takes (0: ask the device). */
    uint32_t max_channels;
    /* The Mac's memory in bytes, to size buffers (0: the defaults). */
    uint64_t memory_bytes;
} CoreOpenOptions;

typedef struct CoreSnapshot {
    int32_t phase;
    bool playing;
    bool scrubbing;
    int64_t position_us;
    int64_t duration_us; /* -1 while unknown */
    int64_t buffered_us;
    uint64_t frames_shown;
    uint64_t frames_dropped;
} CoreSnapshot;

/* The library's version ("0.1.0"), static. */
const char *core_version(void);

/* A player with no film yet. NULL only if `callbacks` has no `on_event`. */
CorePlayer *core_player_create(CoreCallbacks callbacks);
/* Opens a film, closing the one before. False if the options are unusable. */
bool core_player_open(CorePlayer *player, const CoreOpenOptions *options);
/* Plays what `warm` made ready, taking it (it is freed even when this returns false). Pass the
 * same options the head start had. */
bool core_player_open_prepared(CorePlayer *player, CoreHeadStart *warm, const CoreOpenOptions *options);
/* Closes the film; the player can open another. */
void core_player_stop(CorePlayer *player);
/* Closes the film and frees the player. */
void core_player_destroy(CorePlayer *player);

void core_player_play(CorePlayer *player);
void core_player_pause(CorePlayer *player);
/* To `us`: the exact frame, or (`exact` false) the keyframe at or before it. */
void core_player_seek(CorePlayer *player, int64_t us, bool exact);
/* ±`delta_us` from where the film is, onto a nearby keyframe when there is one (a remote's
 * ±10 s). */
void core_player_skip(CorePlayer *player, int64_t delta_us);
/* While the timeline is dragged: shows the keyframe at or before `us`. End with
 * `core_player_commit_scrub`. */
void core_player_scrub_to(CorePlayer *player, int64_t us);
void core_player_commit_scrub(CorePlayer *player, int64_t us, bool exact);
void core_player_select_audio(CorePlayer *player, int32_t track_id);
/* -1 turns subtitles off. */
void core_player_select_subtitle(CorePlayer *player, int32_t track_id);
/* 0 to 1. */
void core_player_set_volume(CorePlayer *player, float volume);

/* Position, phase and counters; cheap. False with no film open. */
bool core_player_snapshot(const CorePlayer *player, CoreSnapshot *out);
/* The stats panel's numbers as JSON; free with `core_string_free`. NULL with no film open. */
char *core_player_stats(const CorePlayer *player);
/* This playback attempt's diagnostics as JSON; free with `core_string_free`. NULL with no
 * film open. `mark_closed`: the app is about to stop, so the report says how it ended. */
char *core_player_diagnostics(const CorePlayer *player, bool mark_closed);

/* Starts making a film ready to play (a title page is open): connects, opens it, picks tracks
 * and loads from `start_us`, with no picture or sound. Hand it to `core_player_open_prepared`
 * or let it go with `core_head_start_cancel`, exactly once. NULL if it couldn't start. */
CoreHeadStart *core_head_start_begin(const CoreOpenOptions *options);
void core_head_start_cancel(CoreHeadStart *warm);

void core_string_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* COREPLAYER_MACOS_H */
