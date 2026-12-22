package app.mediacore.player

import android.view.Surface

/**
 * The Rust player's entry points (player/android/src/jni_api.rs). A handle is a pointer to the
 * native player; every call after [close] is a bug.
 */
internal object NativePlayer {
    /** False when the Rust player's library won't load (a broken install, a missing ABI): opening then
     * fails with an error instead of crashing the app. */
    val loaded: Boolean = runCatching { System.loadLibrary("coreplayer") }.isSuccess

    /**
     * Opens [uri] and starts loading at [startUs]. [headers] are "Name: value" lines, [caps] the
     * device scan ([DeviceCaps.lines]), [prefs] "key=value" lines, [sidecars] subtitle files beside
     * the video as "uri|mime|language|label|forced|sdh" (flags 0 or 1). Returns 0 if it couldn't start.
     */
    external fun open(
        uri: String,
        headers: Array<String>,
        surface: Surface?,
        caps: Array<String>,
        bridge: Bridge,
        startUs: Long,
        prefs: Array<String>,
        sidecars: Array<String>,
    ): Long

    /**
     * Starts making [uri] ready to play from [startUs] before there is a screen: it connects, opens
     * the file, picks tracks by [prefs] and loads a second or two, without any decoder. The other
     * arguments are [open]'s. Returns a handle for exactly one [openPrepared] or
     * [headStartClose], or 0 if it couldn't start.
     */
    external fun headStart(
        uri: String,
        headers: Array<String>,
        caps: Array<String>,
        startUs: Long,
        prefs: Array<String>,
        sidecars: Array<String>,
    ): Long

    /** Lets a head start go: its connection and thread stop at once. */
    external fun headStartClose(h: Long)

    /**
     * Plays the session [headStart] made ready (consuming it, even when this returns 0): no
     * connect, open or seek, and what it loaded goes straight to the decoders. Same arguments as
     * [open]; a different start or prefs keep the session but seek it again.
     */
    external fun openPrepared(
        headStart: Long,
        surface: Surface?,
        caps: Array<String>,
        bridge: Bridge,
        startUs: Long,
        prefs: Array<String>,
        sidecars: Array<String>,
    ): Long

    external fun play(h: Long)
    external fun pause(h: Long)
    external fun seek(h: Long, us: Long, exact: Boolean)
    /** Skips [deltaUs] (±) from where the film is: onto a keyframe near the target when there is one, else exactly. */
    external fun skip(h: Long, deltaUs: Long)
    /** Shows the keyframe at or before [us] while the viewer drags; end the drag with [commitScrub]. */
    external fun scrub(h: Long, us: Long)
    /** Where a drag shown with thumbnails rests: the source may fetch ahead there; nothing moves. */
    external fun scrubHint(h: Long, us: Long)
    /** Ends a drag at [us]: playing (or paused) from there, with sound and subtitles in step. */
    external fun commitScrub(h: Long, us: Long, exact: Boolean)
    external fun selectAudio(h: Long, id: Int)
    /** -1 turns subtitles off. */
    external fun selectSubtitle(h: Long, id: Int)
    external fun setVolume(h: Long, v: Float)
    /** Updates live display vsync period (> 0) and Choreographer phase (> 0; < 0 clears). */
    external fun nativeSetVsync(handle: Long, periodNs: Long, phaseNs: Long)
    /** Fills [out] (7 longs): phase, playing, position µs, duration µs, buffered µs, shown, dropped. */
    external fun snapshot(h: Long, out: LongArray)
    /** The stats panel's numbers as JSON. */
    external fun stats(h: Long): String
    /** This attempt's diagnostics as JSON; [markClosed] just before [close], for the last report. */
    external fun diagnostics(h: Long, markClosed: Boolean): String
    /** Records an app UI diagnostic transition (`ui_spinner`, `ui_warning`, `ui_freeze`, `ui_telemetry`). */
    external fun uiEvent(h: Long, kind: String, detail: String)
    external fun close(h: Long)
}

/** Called by the Rust player's threads; implementations must hop to the main thread themselves. */
interface Bridge {
    /** Opens the audio output for this format; null if the device can't. */
    fun openAudio(encoding: Int, sampleRate: Int, channels: Int): AudioOut?
    /** 1 opened, 2 phase, 3 video size, 4 first frame, 6 network, 7 error, 8 tracks changed. */
    fun onEvent(kind: Int, json: String)
    /** Subtitles to show now; bitmap cues index into [bitmaps] (ARGB Color ints). */
    fun onCues(json: String, bitmaps: Array<IntArray>?)
}
