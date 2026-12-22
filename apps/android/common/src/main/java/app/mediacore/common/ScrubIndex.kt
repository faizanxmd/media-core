package app.mediacore.common

/** Maps a scrub position to the same strip slot for preview, live fallback and release. */
internal class ScrubIndex(
    val stepMs: Long,
    val count: Int,
    private val timesUs: LongArray?,
    /** False while the server is still making pictures: a few across the whole film come first. */
    private val whole: Boolean = true,
) {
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

    /** Pictures all around here, enough to scrub by. */
    fun covers(ms: Long): Boolean =
        slot(ms) != null && (whole || ((ms < stepMs || slot(ms - stepMs) != null) && slot(ms + stepMs) != null))

    /** The picture nearest to a moment, when it is no more than [NEAR_MS] away. */
    fun near(ms: Long): Int? {
        val times = timesUs ?: return slot(ms)
        if (count == 0) return null
        val found = times.binarySearch(ms * 1000)
        val after = if (found >= 0) found else -found - 1
        val nearest = listOf(after - 1, after).filter { it in 0 until count }
            .minByOrNull { kotlin.math.abs(times[it] - ms * 1000) } ?: return null
        return nearest.takeIf { kotlin.math.abs(times[it] - ms * 1000) <= NEAR_MS * 1000 }
    }

    /** What a picture is known by, whatever comes to stand around it later. */
    fun key(slot: Int): Long = timesUs?.get(slot) ?: (slot * stepMs * 1000)

    // Round up: a keyframe seek selects the picture at or before its target.
    fun landingMs(slot: Int): Long? = timesUs?.let { (it[slot] + 999) / 1000 }
}

private const val NEAR_MS = 61_000L

/** Only reject near-black frames with no bright detail. Preserve dark scenes and titles. */
internal fun blankPreview(pixels: IntArray): Boolean =
    pixels.all { (it and 0x00f0f0f0) == 0 }
