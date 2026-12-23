package app.mediacore.phone

import app.mediacore.common.Lineup
import android.app.PictureInPictureParams
import android.content.Context
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.net.Uri
import android.os.Bundle
import android.util.Rational
import android.view.KeyEvent
import android.widget.FrameLayout
import androidx.annotation.OptIn
import androidx.lifecycle.Lifecycle
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.AspectRatioFrameLayout
import app.mediacore.common.Api
import app.mediacore.common.Mode
import app.mediacore.common.Offline
import app.mediacore.common.Opening
import app.mediacore.common.TrackOption
import app.mediacore.common.WatchActivity
import app.mediacore.common.objects
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
import kotlin.math.abs

/**
 * Watching on the phone: fingers, other copies of the film, the small floating window. What it shares with the TV
 * is in [WatchActivity]; its look is in PlayerUi.kt.
 */
@OptIn(UnstableApi::class)
class PlayerActivity : WatchActivity<Sheet>("phone", BuildConfig.VERSION_NAME, controlsStayMs = 3000, skipWaitMs = 300), PlayerActions {
    override val st = PlayerState().apply { mode = Mode.Full }

    override fun buildScreen(root: FrameLayout) {
        root.addView(
            overlay {
                AppTheme {
                    PlayerOverlay(st, this, onChrome = { up ->
                        film.subtitleView?.let { it.animate().translationY(if (up) -0.2f * it.height else 0f).setDuration(Motion.FadeInMs.toLong()).start() }
                    })
                }
            },
            FILL,
        )
        player.addListener(object : Player.Listener {
            override fun onVideoSizeChanged(videoSize: VideoSize) = showQuality()
            override fun onRenderedFirstFrame() = showQuality()
        })
    }

    private fun showQuality() {
        st.resolution = qualityClass(player.videoSize.width, player.videoSize.height)
    }

    override fun titleChanged(j: JSONObject) {
        super.titleChanged(j)
        if (pickedCopy?.optString("id") != currentId) pickedCopy = null
        st.resolution = null
        applyColorMode(j)
        loadCopies()
    }

    /**
     * HDR window mode only for an HDR title (HDR10, HLG, Dolby Vision) on a screen that shows HDR: there it gets the
     * panel's full HDR brightness instead of being squeezed into the SDR range. An SDR title keeps the ordinary mode,
     * which spares the panel's HDR brightness and battery.
     */
    private fun applyColorMode(j: JSONObject) {
        val hdr = j.optJSONObject("info")?.optString("hdr").orEmpty()
        val wanted = if (hdr.isNotEmpty() && !hdr.equals("SDR", ignoreCase = true) && resources.configuration.isScreenHdr) {
            ActivityInfo.COLOR_MODE_HDR
        } else {
            ActivityInfo.COLOR_MODE_DEFAULT
        }
        if (window.colorMode != wanted) window.colorMode = wanted
    }

    // ---------- fingers ----------

    /** A double tap to one side. */
    override fun skip(dir: Int) {
        if (st.dur > 0) addSkip(dir)
    }

    override fun scrubStart() {
        if (st.mode != Mode.Scrub) beginScrub()
    }

    override fun scrubMove(ms: Long) {
        if (st.mode == Mode.Scrub) scrubTo(ms)
    }

    override fun scrubEnd() {
        if (st.mode == Mode.Scrub) landScrub()
    }

    override fun scrubCancel() {
        if (st.mode == Mode.Scrub) cancelScrub()
    }

    override fun toggleZoom() {
        st.zoomed = !st.zoomed
        film.resizeMode = if (st.zoomed) AspectRatioFrameLayout.RESIZE_MODE_ZOOM else AspectRatioFrameLayout.RESIZE_MODE_FIT
        poke()
    }

    override fun tapped() {
        when {
            st.sheet != null -> closeSheet()
            st.mode == Mode.Full -> st.mode = Mode.Hidden
            else -> showFull()
        }
    }

    override fun back() {
        when {
            st.error != null -> finish()
            st.sheet != null -> closeSheet()
            st.offer?.next == true -> dismissOffer()
            else -> finish()
        }
    }

    /** Headset buttons. */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (!watching) return super.dispatchKeyEvent(event)
        if (mediaKey(event)) return true
        val dir = when (event.keyCode) {
            KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> 1
            KeyEvent.KEYCODE_MEDIA_REWIND -> -1
            else -> return super.dispatchKeyEvent(event)
        }
        if (event.action == KeyEvent.ACTION_DOWN) skip(dir)
        return true
    }

    // ---------- other copies of the title ----------

    private var askingCopies: Job? = null
    private var pickedCopy: JSONObject? = null // the copy chosen by hand for the title on screen

    /** Asks which other copies of this title there are. No button until there is a choice. */
    private fun loadCopies() {
        val id = currentId
        askingCopies?.cancel()
        st.copies = emptyList()
        askingCopies = scope.launch {
            val answer = runCatching { Api.get("/api/v1/copies/${Uri.encode(id)}") }.getOrNull()
            if (id == currentId) st.copies = answer?.optJSONArray("copies").objects().map(::copyOption)
        }
    }

    private fun copyOption(j: JSONObject): TrackOption {
        val info = j.optJSONObject("info")
        val name = listOf(
            qualityClass(info?.optInt("w") ?: 0, info?.optInt("h") ?: 0) ?: info?.optString("res").orEmpty(),
            info?.optString("hdr").orEmpty(),
            j.optString("edition"),
        ).filter { it.isNotEmpty() }.joinToString(" · ").ifEmpty { "Copy" }
        val mbps = info?.optDouble("mbps", 0.0) ?: 0.0
        val size = j.optLong("size")
        val detail = listOfNotNull(
            if (mbps > 0) "%.0f Mb/s".format(mbps.coerceAtLeast(1.0)) else null,
            if (size > 0) "%.1f GB".format(size / 1e9) else null,
        ).joinToString(" · ")
        val playing = j.optBoolean("asked")
        return TrackOption(name, detail, playing) { if (!playing) scope.launch { switchCopy(j) } }
    }

    /** Carries on in another copy: from the same place when it is the same cut, else from where that cut was left. */
    private suspend fun switchCopy(j: JSONObject) {
        val id = j.optString("id")
        val local = if (id in localIds) withContext(Dispatchers.IO) { Offline.localVideo(id) } else null
        if (local == null) Api.learnPlayPort()
        if (!watching) return
        val i = player.currentMediaItemIndex
        val old = queue.getOrNull(i) ?: return
        report()
        val pos = if (sameCut(old, j)) position() else j.optJSONObject("watch")?.optLong("pos") ?: 0L
        val items = List(player.mediaItemCount) { if (it == i) Opening.itemFor(j, local) else player.getMediaItemAt(it) }
        queue[i] = j
        pickedCopy = j
        player.setMediaItems(items, i, pos)
        player.prepare()
    }

    private fun sameCut(a: JSONObject, b: JSONObject): Boolean {
        if (a.optString("edition_id") == b.optString("edition_id")) return true
        val lengths = listOf(a, b).map { it.optJSONObject("info")?.optDouble("dur", 0.0) ?: 0.0 }
        return lengths.all { it > 0 } && abs(lengths[0] - lengths[1]) < 3
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        pickedCopy?.let { outState.putString("copy", it.toString()) }
    }

    override fun restore(saved: Bundle, index: Int, items: MutableList<MediaItem>) {
        val copy = JSONObject(saved.getString("copy") ?: return)
        pickedCopy = copy
        queue[index] = copy
        items[index] = Opening.itemFor(copy, null)
    }

    // ---------- leaving the screen: the small window, or a pause ----------

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        if (!watching || !player.isPlaying || st.error != null) return
        runCatching { enterPictureInPictureMode(PictureInPictureParams.Builder().setAspectRatio(windowShape()).build()) }
    }

    /** The film's shape, within what Android takes for a floating window. */
    private fun windowShape(): Rational {
        val size = player.videoSize
        if (size.width <= 0 || size.height <= 0) return Rational(16, 9)
        val shape = size.width * size.pixelWidthHeightRatio / size.height
        return Rational((shape.coerceIn(0.43f, 2.35f) * 1000).toInt(), 1000)
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        st.inPip = isInPictureInPictureMode
        when {
            isInPictureInPictureMode -> {
                if (!watching) return
                scrubCancel()
                st.mode = Mode.Hidden
                st.sheet = null
                film.subtitleView?.animate()?.cancel()
                film.subtitleView?.translationY = 0f
            }
            lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED) -> hideSystemBars()
            else -> finish() // the window was closed
        }
    }

    override fun onStart() {
        super.onStart()
        if (watching) keepUp()
    }

    override fun onResume() {
        super.onResume()
        if (!st.inPip) hideSystemBars()
    }

    override fun onStop() {
        super.onStop()
        report()
        if (isFinishing) return release()
        if (!watching) return
        // sent away (or recreated) while looking for a place: it never landed, so the film goes back to where it was
        scrubCancel()
        if (!isChangingConfigurations) {
            player.pause()
            if (!st.inPip) showFull()
            rest()
        }
        rememberPlace()
    }

    companion object {
        suspend fun play(ctx: Context, lineup: Lineup, fromStart: Boolean = false) {
            Opening.play(ctx, PlayerActivity::class.java, lineup, fromStart)
        }
    }
}
