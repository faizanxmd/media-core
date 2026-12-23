package app.mediacore.player

import android.content.Context
import android.os.SystemClock
import java.util.concurrent.Executors

/**
 * Instant start: one playback session made ready before Play is pressed (a title page is open).
 * The Rust player connects, opens the film, picks its tracks and loads from the start point on a thread
 * of its own, with no screen and no decoder. [CorePlayer] then takes it over when it opens the same
 * address, so the picture comes up without a round trip to the server.
 *
 * Only one is kept: warming another title (or the same one from another point) lets the previous go.
 */
object HeadStart {
    private class Warm(val uri: String, val startMs: Long) {
        /** All guarded by [lock]. */
        var handle = 0L
        var started = false
        var dead = false
    }

    private val lock = Object()
    private var current: Warm? = null
    // Starting and closing head starts waits on nothing but the Rust player: one thread does both, in order.
    private val worker = Executors.newSingleThreadExecutor { r -> Thread(r, "core-head-start") }

    /**
     * Makes [uri] ready to play from [startMs]. [headers] gives the request headers (the device key);
     * it runs off the main thread. [prefs] and [sidecars] are as [CorePlayer] would pass them
     * ([CorePlayer.prefLines], [CorePlayer.sidecarLines]).
     */
    fun warm(
        context: Context,
        uri: String,
        startMs: Long,
        headers: () -> List<String>,
        prefs: Array<String>,
        sidecars: Array<String>,
    ) {
        if (!NativePlayer.loaded) return
        val w = Warm(uri, startMs.coerceAtLeast(0))
        synchronized(lock) {
            current?.let { if (it.uri == w.uri && it.startMs == w.startMs && !it.dead) return }
            current?.let(::drop)
            current = w
        }
        val app = context.applicationContext
        worker.execute {
            val hdr = runCatching(headers).getOrDefault(emptyList()).toTypedArray()
            val caps = DeviceCaps.lines(app)
            synchronized(lock) {
                if (!w.dead) w.handle = NativePlayer.headStart(uri, hdr, caps, w.startMs * 1000, prefs, sidecars)
                w.started = true
                lock.notifyAll()
            }
        }
    }

    /** Lets the head start go: all of them, or only the one for [uri]. Played ones are already gone. */
    fun cancel(uri: String? = null) {
        synchronized(lock) {
            val w = current ?: return
            if (uri != null && w.uri != uri) return
            drop(w)
            current = null
        }
    }

    /**
     * The head start for [uri], handed over to the caller (who must pass it to [NativePlayer.openPrepared]
     * or [NativePlayer.headStartClose]); 0 if there's none. One still being set up is waited for up to
     * [waitMs]. Not on the main thread.
     */
    internal fun take(uri: String, waitMs: Long = 1500): Long = synchronized(lock) {
        val w = current?.takeIf { it.uri == uri && !it.dead } ?: return 0L
        val end = SystemClock.elapsedRealtime() + waitMs
        while (!w.started) {
            val left = end - SystemClock.elapsedRealtime()
            if (left <= 0) break
            lock.wait(left)
        }
        current = null
        w.dead = true // a start still to come sees this and doesn't happen
        w.handle.also { w.handle = 0L }
    }

    /** Under [lock]. */
    private fun drop(w: Warm) {
        w.dead = true
        val h = w.handle
        w.handle = 0L
        if (h != 0L) worker.execute { NativePlayer.headStartClose(h) }
    }
}
