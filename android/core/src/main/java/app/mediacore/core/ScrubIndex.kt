package app.mediacore.core

/** Maps a scrub position to the same strip slot for preview, live fallback and release. */
internal class ScrubIndex(val stepMs: Long, private val count: Int, private val timesUs: LongArray?) {
    fun slot(ms: Long): Int? {
        if (ms < 0 || count == 0) return null
        val step = ms / stepMs
        val times = timesUs ?: return if (step < count) step.toInt() else null
        val target = step * stepMs * 1000
        val found = times.binarySearch(target)
        if (found >= 0) return found
        val after = -found - 1
        val nearest = when {
            after == 0 -> 0
            after == count -> count - 1
            target - times[after - 1] <= times[after] - target -> after - 1
            else -> after
        }
        // A checkpoint can end mid-film or have holes. Never extend the last
        // picture into another slot or snap a release across a missing section.
        return nearest.takeIf { kotlin.math.abs(times[it] - target) <= stepMs * 500 }
    }

    // Round up: a keyframe seek selects the picture at or before its target.
    fun landingMs(slot: Int): Long? = timesUs?.let { (it[slot] + 999) / 1000 }
}

/** Only reject near-black frames with no bright detail. Preserve dark scenes and titles. */
internal fun blankPreview(pixels: IntArray): Boolean =
    pixels.all { (it and 0x00f0f0f0) == 0 }
