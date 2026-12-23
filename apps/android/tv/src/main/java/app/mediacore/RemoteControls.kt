package app.mediacore

import android.content.Context
import android.media.MediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.os.SystemClock
import kotlin.math.abs

/** Tells the TV what plays, so Google Assistant, HDMI-CEC and phone remotes can show and control it. */
class RemoteControls(ctx: Context, buttons: MediaSession.Callback) {
    private val session = MediaSession(ctx, "MediaCore").apply {
        setCallback(buttons)
        isActive = true
    }

    private class Said(val state: Int, val pos: Long, val speed: Float, val hasNext: Boolean, val at: Long)
    private var said: Said? = null
    private var title = Triple("", "", 0L)

    fun title(name: String, sub: String, durMs: Long) {
        val now = Triple(name, sub, durMs)
        if (now == title) return
        title = now
        val b = MediaMetadata.Builder().putString(MediaMetadata.METADATA_KEY_TITLE, name)
        if (sub.isNotEmpty()) b.putString(MediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE, sub)
        if (durMs > 0) b.putLong(MediaMetadata.METADATA_KEY_DURATION, durMs)
        session.setMetadata(b.build())
    }

    /** The TV counts on from the last word by itself, so this says something only when that would be wrong. */
    fun now(state: Int, posMs: Long, hasNext: Boolean) {
        val at = SystemClock.elapsedRealtime()
        val speed = if (state == PlaybackState.STATE_PLAYING) 1f else 0f
        said?.let {
            val expected = it.pos + ((at - it.at) * it.speed).toLong()
            if (it.state == state && it.hasNext == hasNext && abs(posMs - expected) <= 2_500L) return
        }
        said = Said(state, posMs, speed, hasNext, at)
        val next = if (hasNext) PlaybackState.ACTION_SKIP_TO_NEXT else 0L
        session.setPlaybackState(
            PlaybackState.Builder().setActions(ACTIONS or next).setState(state, posMs.coerceAtLeast(0L), speed, at).build(),
        )
    }

    fun release() {
        session.isActive = false
        session.release()
    }

    private companion object {
        const val ACTIONS = PlaybackState.ACTION_PLAY or PlaybackState.ACTION_PAUSE or PlaybackState.ACTION_PLAY_PAUSE or
            PlaybackState.ACTION_SEEK_TO or PlaybackState.ACTION_FAST_FORWARD or PlaybackState.ACTION_REWIND or
            PlaybackState.ACTION_SKIP_TO_PREVIOUS or PlaybackState.ACTION_STOP
    }
}
