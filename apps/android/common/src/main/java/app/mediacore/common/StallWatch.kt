package app.mediacore.common

import android.os.SystemClock

/**
 * Notices playback getting stuck: buffering for 15 s at once, or three stalls of a second or more within two
 * minutes. Loading when a film starts or after a skip doesn't count, only running dry while playing.
 */
class StallWatch {
    private var settled = false // playing normally since the last start or skip
    private var since = 0L
    private val stalls = ArrayDeque<Long>()

    /** A new title or a skip: what loads next isn't a stall. */
    fun reset() {
        settled = false
        since = 0L
    }

    fun clear() {
        reset()
        stalls.clear()
    }

    fun state(buffering: Boolean, ready: Boolean, wantsToPlay: Boolean) {
        val now = SystemClock.elapsedRealtime()
        when {
            ready -> { settled = true; since = 0L }
            buffering && settled && wantsToPlay && since == 0L -> { since = now; stalls.addLast(now) }
            !buffering -> {
                if (since > 0 && now - since < 1000 && stalls.lastOrNull() == since) stalls.removeLast() // a blip, not a stall
                since = 0L
            }
        }
    }

    fun stuck(): Boolean {
        val now = SystemClock.elapsedRealtime()
        while (stalls.isNotEmpty() && now - stalls.first() > 120_000) stalls.removeFirst()
        return since > 0 && now - since >= 15_000 || stalls.size >= 3
    }
}
