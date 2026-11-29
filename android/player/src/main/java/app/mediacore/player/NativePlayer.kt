package app.mediacore.player

import android.view.Surface

/**
 * The Rust engine's entry points (player/android/src/jni_api.rs). A handle is a pointer to the
 * native player; every call after [close] is a bug.
 */
internal object NativePlayer {
    /** False when the engine's library won't load (a broken install, a missing ABI): the app
     * then falls back to ExoPlayer instead of crashing. */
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

    external fun play(h: Long)
    external fun pause(h: Long)
    external fun seek(h: Long, us: Long, exact: Boolean)
    external fun selectAudio(h: Long, id: Int)
    /** -1 turns subtitles off. */
    external fun selectSubtitle(h: Long, id: Int)
    external fun setVolume(h: Long, v: Float)
    /** Fills [out] (7 longs): phase, playing, position µs, duration µs, buffered µs, shown, dropped. */
    external fun snapshot(h: Long, out: LongArray)
    /** The stats panel's numbers as JSON. */
    external fun stats(h: Long): String
    external fun close(h: Long)
}

/** Called by the engine's threads; implementations must hop to the main thread themselves. */
interface Bridge {
    /** Opens the audio output for this format; null if the device can't. */
    fun openAudio(encoding: Int, sampleRate: Int, channels: Int): AudioOut?
    /** 1 opened, 2 phase, 3 video size, 4 first frame, 6 network, 7 error, 8 tracks changed. */
    fun onEvent(kind: Int, json: String)
    /** Subtitles to show now; bitmap cues index into [bitmaps] (ARGB Color ints). */
    fun onCues(json: String, bitmaps: Array<IntArray>?)
}
