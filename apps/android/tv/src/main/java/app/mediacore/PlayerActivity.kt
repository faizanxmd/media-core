package app.mediacore

import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.view.KeyEvent
import android.view.View
import android.view.animation.PathInterpolator
import android.widget.FrameLayout
import androidx.annotation.OptIn
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.gestures.LocalBringIntoViewSpec
import androidx.compose.runtime.CompositionLocalProvider
import androidx.lifecycle.Lifecycle
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import app.mediacore.common.Api
import app.mediacore.common.Item
import app.mediacore.common.Mode
import app.mediacore.common.Opening
import app.mediacore.common.WatchActivity
import org.json.JSONObject
import java.io.File
import kotlin.math.abs

/** Watching on the TV: everything by remote. What it shares with the phone is in [WatchActivity]; its look is in PlayerUi.kt. */
@OptIn(UnstableApi::class)
class PlayerActivity : WatchActivity<Sheet>("TV", BuildConfig.VERSION_NAME, controlsStayMs = 5000, skipWaitMs = 350), PlayerActions {
    override val st = PlayerState()
    private lateinit var waiting: Waiting
    private lateinit var remote: RemoteControls
    private lateinit var shade: View // over the film until its first frame, then fades away
    private lateinit var curtain: View // over everything: leaving fades the screen to black
    private var leaving = false
    private val ease = PathInterpolator(0.2f, 0f, 0f, 1f)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Px.init(this)
    }

    override fun buildScreen(root: FrameLayout) {
        waiting = Waiting(player, st)
        remote = RemoteControls(this, remoteButtons)
        player.uiTelemetryEnabled = true
        st.subSize = SubSizes.indexOf(settings.getString("subsize", null)).takeIf { it >= 0 } ?: 1
        applySubSize()

        fun black() = View(this).apply { setBackgroundColor(Color.BLACK) }
        shade = black()
        curtain = black().apply { alpha = 0f }
        root.addView(shade, FILL)
        root.addView(
            overlay {
                AppTheme {
                    @kotlin.OptIn(ExperimentalFoundationApi::class)
                    CompositionLocalProvider(LocalBringIntoViewSpec provides rememberMinimalSpec()) {
                        PlayerOverlay(st, this, onChrome = { lift ->
                            // moved as a whole: image subtitles (PGS) ignore padding
                            film.subtitleView?.let { it.fade(Move.Screen).translationY(-lift * it.height).start() }
                        })
                    }
                }
            },
            FILL,
        )
        root.addView(curtain, FILL)
        player.addListener(object : Player.Listener {
            override fun onRenderedFirstFrame() {
                if (shade.alpha > 0f) shade.fade(300).alpha(0f).start()
            }
        })
    }

    private fun View.fade(ms: Int) = animate().setDuration(if (Move.reduced) 100L else ms.toLong()).setInterpolator(ease)

    /** The app's own Source Sans for subtitles, at a sturdy 600, as a file: a variable font's weight needs one. */
    override fun subtitleFace(): Typeface = runCatching {
        val f = File(cacheDir, "subtitles-${BuildConfig.VERSION_CODE}.ttf")
        if (f.length() == 0L) resources.openRawResource(R.font.source_sans).use { i -> f.outputStream().use { i.copyTo(it) } }
        Typeface.Builder(f).setFontVariationSettings("'wght' 600").build()
    }.getOrNull() ?: super.subtitleFace()

    private val settings by lazy { getSharedPreferences("settings", MODE_PRIVATE) }

    /** Small, Medium or Large, kept for every title. */
    override fun subSize(size: Int) {
        st.subSize = size.coerceIn(0, SubSizes.lastIndex)
        settings.edit().putString("subsize", SubSizes[st.subSize]).apply()
        applySubSize()
    }

    private fun applySubSize() = subtitleSize(listOf(0.86f, 1.02f, 1.24f)[st.subSize])

    // ---------- keeping the screen current ----------

    override fun refresh() {
        super.refresh()
        val state = when {
            st.error != null -> PlaybackState.STATE_ERROR
            player.playbackState == Player.STATE_BUFFERING -> PlaybackState.STATE_BUFFERING
            player.playbackState == Player.STATE_ENDED -> PlaybackState.STATE_STOPPED
            player.playWhenReady -> PlaybackState.STATE_PLAYING
            else -> PlaybackState.STATE_PAUSED
        }
        remote.title(st.title, st.sub, st.dur)
        remote.now(state, position(), st.hasNext)
    }

    override fun busy() = super.busy() || waiting.busy(SystemClock.elapsedRealtime())
    override fun waiting(now: Long) = waiting.look(now, retrying)
    override fun loadingVisible(visible: Boolean, hasNote: Boolean) {
        if (watching) waiting.shown(visible, hasNote, SystemClock.elapsedRealtime())
    }

    override fun moving(to: Long, exact: Boolean) {
        super.moving(to, exact)
        waiting.moved(to, SystemClock.elapsedRealtime())
    }

    override fun titleChanged(j: JSONObject) {
        super.titleChanged(j)
        // an episode doesn't carry its show's title art: the page it was started from handed it over
        st.logo = Api.img(j.optJSONObject("meta")?.optString("logo"), "w500") ?: intent.getStringExtra("logo")
        waiting.reset()
        matchRefreshRate(j.optJSONObject("info")?.optDouble("fps", 0.0) ?: 0.0)
    }

    /** 24p films at 24 Hz: no judder. */
    private fun matchRefreshRate(fps: Double) {
        if (fps <= 0) return
        @Suppress("DEPRECATION")
        val display = (if (Build.VERSION.SDK_INT >= 30) display else windowManager.defaultDisplay) ?: return
        val cur = display.mode
        val modes = display.supportedModes.filter { it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight }
        // exact rate, then double (48/50/60 Hz), then near-exact (24 for 23.976)
        val pick = listOf(1 to 0.01, 2 to 0.02, 1 to 0.06, 2 to 0.12).firstNotNullOfOrNull { (mult, tol) ->
            modes.firstOrNull { abs(it.refreshRate - fps * mult) < tol }
        } ?: return
        if (pick.modeId != cur.modeId) window.attributes = window.attributes.also { it.preferredDisplayModeId = pick.modeId }
    }

    // ---------- the overlay's buttons ----------

    override fun resumed() {
        st.mode = Mode.Hidden // back to just the picture, at once
    }

    override fun closeSheet() {
        st.focusTo = st.lastKey
        super.closeSheet()
    }

    override fun startOver() {
        dropSkip()
        goTo(0)
        player.playWhenReady = true
        st.mode = Mode.Hidden
    }

    /** The controls hide the next-episode card (focus can't reach it there), so its countdown waits too. */
    override fun offerSeen() = super.offerSeen() && st.mode != Mode.Full

    override fun back() {
        when {
            st.error != null -> finish()
            st.sheet != null -> closeSheet()
            st.scrub != null && st.mode == Mode.Hidden -> { dropSkip(); finish() }
            st.mode == Mode.Full -> {
                val skipping = st.scrub != null
                landSkip()
                if (player.playWhenReady) st.mode = Mode.Hidden
                else if (!skipping) finish() // paused: leave
            }
            st.offer?.next == true -> dismissOffer()
            else -> finish()
        }
    }

    // ---------- the remote: a press of Left/Right skips, a hold looks for a place ----------

    /** The press that skipped last, while its key is still down: a hold grows out of it. */
    private class Tap(val key: Int, val downTime: Long) { var landed = false }
    private var tap: Tap? = null

    private var holdKey = 0
    private var holdDir = 0
    private var holdStart = 0L
    private var holdLast = 0L
    private var holding = false // the key is down right now; the place looked for stays when it comes up
    private var tapLanded = false // the press this hold grew out of had already moved the film

    override fun landSkip() {
        val to = st.scrub
        super.landSkip()
        if (to != null && abs(to - origin) > 1_500L) tap?.landed = true
    }

    override fun dropSkip() {
        super.dropSkip()
        tap = null
    }

    override fun dropMoves() {
        super.dropMoves()
        stopHold()
    }

    /**
     * The film holds still and the picture strip takes over. It stays after the key comes up, so you can go back
     * and forth: Left/Right step, a hold runs, OK lands and plays, Back cancels.
     */
    private fun startHold(event: KeyEvent) {
        val from = tap?.takeIf { it.key == event.keyCode && it.downTime == event.downTime }
        tapLanded = from?.landed == true
        tap = null
        beginScrub(sameMove = from != null)
        runHold(event.keyCode)
    }

    private fun runHold(key: Int) {
        holdKey = key
        holdDir = skipDir(key)
        holdStart = SystemClock.elapsedRealtime()
        holdLast = holdStart
        holding = true
        ui.removeCallbacks(holdTick)
        ui.post(holdTick)
    }

    private fun stopHold() {
        holding = false
        ui.removeCallbacks(holdTick)
    }

    /** Faster the longer it's held: 1, then 3, then 8 minutes of film per second. */
    private val holdTick: Runnable = object : Runnable {
        override fun run() {
            if (st.mode != Mode.Scrub || !holding) return
            val now = SystemClock.elapsedRealtime()
            val rate = when (now - holdStart) {
                in 0 until 1500 -> 60L
                in 1500 until 4000 -> 180L
                else -> 480L
            }
            scrubTo((st.scrub ?: 0L) + holdDir * rate * (now - holdLast))
            holdLast = now
            ui.postDelayed(this, 50)
        }
    }

    /** -1 or 1 for the keys that move through the film, else 0. */
    private fun skipDir(key: Int) = when (key) {
        KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_MEDIA_REWIND -> -1
        KeyEvent.KEYCODE_DPAD_RIGHT, KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> 1
        else -> 0
    }

    /** The strip is up: nothing but moving, landing and cancelling counts. */
    private fun scrubKeys(event: KeyEvent) {
        val down = event.action == KeyEvent.ACTION_DOWN
        val first = down && event.repeatCount == 0
        val dir = skipDir(event.keyCode)
        when {
            dir != 0 -> when {
                first -> scrubTo((st.scrub ?: origin) + dir * 10_000L)
                down -> if (!holding) runHold(event.keyCode)
                event.keyCode == holdKey -> stopHold()
            }
            event.keyCode == KeyEvent.KEYCODE_BACK -> if (!down) {
                stopHold()
                st.focusTo = null
                cancelScrub(moved = tapLanded)
            }
            event.keyCode in OK || event.keyCode in PLAY -> if (first) {
                stopHold()
                st.focusTo = null
                landScrub(Mode.Hidden, play = true)
            }
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (!watching) return super.dispatchKeyEvent(event)
        val key = event.keyCode
        // Volume goes straight to the system without waking our overlay, so holding it ramps smoothly.
        if (key == KeyEvent.KEYCODE_VOLUME_UP || key == KeyEvent.KEYCODE_VOLUME_DOWN || key == KeyEvent.KEYCODE_VOLUME_MUTE) {
            return super.dispatchKeyEvent(event)
        }
        if (st.mode == Mode.Scrub) { scrubKeys(event); return true }
        val down = event.action == KeyEvent.ACTION_DOWN
        val first = down && event.repeatCount == 0
        if (!down && tap?.key == key && tap?.downTime == event.downTime) tap = null
        if (mediaKey(event)) return true

        // with nothing on screen, on the bar, or from the remote's own keys
        val dpad = key == KeyEvent.KEYCODE_DPAD_LEFT || key == KeyEvent.KEYCODE_DPAD_RIGHT
        if (skipDir(key) != 0 && st.error == null && st.sheet == null && (st.mode != Mode.Full || st.barFocused || !dpad)) {
            if (st.dur <= 0) return true // nothing loaded yet to skip through
            if (first) {
                tap = Tap(key, event.downTime)
                addSkip(skipDir(key))
                st.taps++
                st.thumbs?.ensure() // ready in case the next press is a hold
            } else if (down) {
                startHold(event)
            }
            return true
        }
        if (st.error != null || st.sheet != null) return super.dispatchKeyEvent(event)
        if (st.mode == Mode.Full) {
            if (down) poke()
            if (first && key == KeyEvent.KEYCODE_MENU) { if (player.playWhenReady) st.mode = Mode.Hidden; return true }
            return super.dispatchKeyEvent(event)
        }
        // Just the picture: OK pauses (or takes the offer), Up, Down and Menu open the controls. The key coming up
        // must not reach the controls that just appeared.
        when (key) {
            in OK -> if (first) { if (st.scrub == null && st.offer != null) takeOffer() else togglePlay() }
            KeyEvent.KEYCODE_DPAD_UP, KeyEvent.KEYCODE_DPAD_DOWN -> if (first) {
                st.focusTo = if (key == KeyEvent.KEYCODE_DPAD_DOWN) "act/0" else null // Down: straight to Audio & Subtitles
                showFull()
            }
            KeyEvent.KEYCODE_MENU -> if (first) { st.focusTo = null; showFull() }
            else -> return super.dispatchKeyEvent(event)
        }
        return true
    }

    private val remoteButtons = object : MediaSession.Callback() {
        override fun onPlay() { if (watching && !player.playWhenReady) togglePlay() }
        override fun onPause() { if (watching && player.playWhenReady) togglePlay() }
        override fun onStop() { if (watching) finish() }
        override fun onSkipToNext() { if (watching) next() }
        override fun onFastForward() = skip(1)
        override fun onRewind() = skip(-1)
        override fun onSeekTo(pos: Long) {
            if (!watching || st.mode == Mode.Scrub) return
            dropSkip()
            goTo(inFilm(pos))
            refresh()
        }
        override fun onSkipToPrevious() {
            if (!watching) return
            if (player.currentPosition > 5_000L || !player.hasPreviousMediaItem()) return startOver()
            report()
            player.seekToPreviousMediaItem()
        }

        private fun skip(dir: Int) {
            if (!watching || st.dur <= 0 || st.mode == Mode.Scrub) return
            addSkip(dir)
            landSkip()
        }
    }

    // ---------- leaving ----------

    /** Leaving while on screen: fade to black first; the app underneath then fades up from black. */
    override fun finish() {
        val seen = ::curtain.isInitialized && lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)
        val fade = seen && !leaving
        leaving = true
        if (fade) curtain.fade(Move.Black).alpha(1f).withEndAction(::leave).start() else leave()
    }

    private fun leave() {
        super.finish()
        @Suppress("DEPRECATION") overridePendingTransition(0, 0)
    }

    override fun onStop() {
        super.onStop()
        // leaving (Home button, Back, screen off): save the spot and free the decoder
        report()
        rememberPlace()
        release()
        if (!isChangingConfigurations) finish()
    }

    override fun release() {
        if (watching) remote.release()
        super.release()
    }

    companion object {
        private val OK = setOf(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER)
        private val PLAY = setOf(KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_MEDIA_PLAY, KeyEvent.KEYCODE_HEADSETHOOK)

        suspend fun play(ctx: Context, queue: List<Item>, index: Int, fromStart: Boolean = false, logo: String? = null) {
            // Home restores the screen if this fails during its fade
            check(Opening.play(ctx, PlayerActivity::class.java, queue, index, fromStart) { putExtra("logo", logo) })
        }
    }
}
