package app.mediacore

import android.content.Context
import android.content.Intent
import android.media.AudioManager
import android.media.MediaMetadata as PlatformMediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.graphics.Color
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.KeyEvent
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.annotation.OptIn
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.gestures.LocalBringIntoViewSpec
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.CaptionStyleCompat
import androidx.media3.ui.PlayerView
import androidx.media3.ui.SubtitleView
import app.mediacore.player.CorePlayer
import app.mediacore.player.CorePrewarm
import app.mediacore.common.Api
import app.mediacore.common.PlaybackReports
import app.mediacore.common.Viewer
import app.mediacore.common.Item
import app.mediacore.common.Offline
import app.mediacore.common.ThumbStore
import app.mediacore.common.mins
import app.mediacore.common.objects
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import app.mediacore.common.MissingDownload
import app.mediacore.common.PlaybackQueue
import androidx.lifecycle.withStarted
import kotlinx.coroutines.launch
import org.json.JSONObject
import java.util.Locale
import kotlin.math.abs

/**
 * Direct play only, with Core Player (our own engine, player/): the original file comes from the
 * server as packets over core:// (or as bytes over HTTP from a server without core-engine) and is
 * decoded on the device. The server never transcodes. If Core Player can't play a file, the error
 * says so: there is no other player behind it.
 * The controls are our own Compose overlay (PlayerUi.kt) on a bare PlayerView.
 */
@OptIn(UnstableApi::class)
class PlayerActivity : ComponentActivity(), PlayerActions {
    private lateinit var player: CorePlayer
    private lateinit var view: PlayerView

    // ---------- the way in and out (the redesign's Motion): nothing else in the player changes ----------
    private lateinit var shade: android.view.View // over the video until its first frame, then fades away (300 ms)
    private lateinit var curtain: android.view.View // over everything: leaving fades the screen to black (200 ms)
    private var leaving = false
    private val ease = android.view.animation.PathInterpolator(0.2f, 0f, 0f, 1f)
    private val st = PlayerState()
    private var tv = false
    private val queue = mutableListOf<JSONObject>()
    private val ui = Handler(Looper.getMainLooper())
    private var currentId = ""
    private var finishedCurrent = false
    private var released = false
    private lateinit var reports: PlaybackReports
    private val localIds = mutableSetOf<String>() // playing a downloaded copy
    private var dismissedNext = "" // Back on the next-episode card: let the credits run
    private var nextLeftMs = 0L
    private var lastTick = 0L
    private val scope = MainScope()
    private var showLogo: String? = null // a show's title art: its episodes don't carry it
    private var mediaSession: MediaSession? = null // Google Assistant, HDMI-CEC and phone remote transport controls
    private var lastSessionState = -1
    private var lastSessionPos = -1L
    private var lastSessionAt = 0L // when [lastSessionPos] was published (elapsedRealtime)
    private var lastSessionSpeed = 0f
    private var lastSessionDur = -1L
    private var lastSessionHasNext = false

    // playback resilience: freeze watchdog, staged buffering notes, quiet auto-retry & seek lock
    private var bufferSince = 0L // when buffering or a silent freeze began
    private var lastPosSeen = -1L
    private var lastPosAt = 0L
    private var autoRetries = 0
    private var cleanSince = 0L
    private var pendingSeekTo: Long? = null
    private var pendingSeekAt = 0L
    private var navigatedAt = 0L // the last seek or skip: loading after it is quiet, then a spinner, then a note
    private var spinnerContext = "viewing"
    private var warningContext: String? = null
    private var uiSpinnerSince = 0L // when the TV spinner became visible (0 when hidden)
    private var uiWarningSince = 0L // when a TV warning note became visible (0 when hidden)
    private var uiWarningKind: String? = null
    private var uiFreezeSince = 0L // when silentFreeze became active (0 when not frozen)
    private var warmedNext: String? = null // the next episode's address, made ready near the end (CorePrewarm)
    private val retryRun = Runnable {
        if (released || st.error != null) return@Runnable
        val pos = player.currentPosition.coerceAtLeast(0L)
        player.prepare()
        if (pos > 0) player.seekTo(pos)
        player.playWhenReady = true
    }

    // holding Left/Right
    private var holdKey = 0
    private var holdDir = 0
    private var holdStart = 0L
    private var holdLast = 0L
    private var holdFrom = Mode.Hidden
    private var holdResume = false
    private var holdOrigin = 0L // where you were before skipping or scrubbing: Back returns here
    private var tapKey = 0 // key held down since tapSkip so a late settle keeps the pre-tap holdOrigin
    private var tapDownTime = -1L
    private var tapSettled = false // settle fired while tapKey stayed down
    private var holdSettled = false // this hold inherited an already-dispatched tap skip
    private var holding = false // the key is down right now; the playhead stays after it comes up
    // live scrubbing: the picture on screen follows the held position (Core Player shows its keyframes)
    private var scrubbedLive = false // a scrub is showing: the next landing ends it
    private var lastLiveMs = -1L

    private val current get() = queue.firstOrNull { it.optString("id") == currentId }

    private val report10s = object : Runnable {
        override fun run() {
            if (player.isPlaying) report(false)
            ui.postDelayed(this, 10_000)
        }
    }

    /** Keeps the clock, freeze watchdog, offers and next-episode countdown current. Zero UI churn when hidden. */
    private val tick = object : Runnable {
        override fun run() {
            refresh()
            val navigating = navigatedAt > 0 && System.currentTimeMillis() - navigatedAt < NAV_NOTE_MS
            val fast = st.mode != Mode.Hidden || st.offer != null || st.buffering || st.stallNote != null || navigating
            ui.postDelayed(this, if (fast) 250 else 1000)
        }
    }

    private val autoHide = Runnable {
        if (st.mode == Mode.Full && player.isPlaying && st.sheet == null && st.scrub == null) st.mode = Mode.Hidden
    }

    /** Moves the held position, faster the longer it's held: 1, then 3, then 8 minutes of film per second. */
    private val holdTick = object : Runnable {
        override fun run() {
            if (st.mode != Mode.Scrub || !holding) return
            val now = System.currentTimeMillis()
            val rate = when (now - holdStart) {
                in 0 until 1500 -> 60L
                in 1500 until 4000 -> 180L
                else -> 480L
            }
            st.scrub = ((st.scrub ?: 0L) + holdDir * rate * (now - holdLast)).coerceIn(0, maxOf(0, st.dur - 1000))
            holdLast = now
            liveScrub(st.scrub)
            ui.postDelayed(this, 50)
        }
    }
    private val hideSeek = Runnable { if (st.mode == Mode.Seek && st.scrub == null) st.mode = Mode.Hidden }
    private val commit = Runnable { commitScrub() }
    private val clearNote = Runnable { st.note = null }
    private val clearSkipped = Runnable { st.skipped = 0 }

    private fun refresh() {
        val now = System.currentTimeMillis()
        val rawPos = player.currentPosition
        val dur = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0
        val ready = player.playbackState == Player.STATE_READY
        val wantPlay = player.playWhenReady
        val loading = player.playbackState == Player.STATE_BUFFERING

        // Hold the playhead visually at our seek target until the player lands (prevents rubber-banding)
        val pending = pendingSeekTo
        val shownPos = if (pending != null && now - pendingSeekAt < 2000L && abs(rawPos - pending) > 2000L) {
            pending
        } else {
            if (pending != null) pendingSeekTo = null
            rawPos
        }

        // Silent-freeze watchdog: the player says READY + playWhenReady, but the clock stopped moving.
        // (Core Player watches its own video lane and recovers a stalled decoder itself.)
        var silentFreeze = false
        if (st.firstFrame && wantPlay && ready && st.mode != Mode.Scrub && st.error == null) {
            if (rawPos != lastPosSeen) {
                lastPosSeen = rawPos
                lastPosAt = now
                if (cleanSince == 0L) cleanSince = now
                if (autoRetries > 0 && now - cleanSince > 5000L) autoRetries = 0
            } else if (lastPosAt > 0 && now - lastPosAt > 1500L) {
                silentFreeze = true
            }
        } else {
            lastPosSeen = rawPos
            lastPosAt = now
        }

        st.outage = if (st.mode == Mode.Full) player.outageNote(rawPos) else null

        val stuck = loading || silentFreeze
        // Loading after a seek or skip is navigation, not trouble: quiet at first, then only a spinner. A big 4K
        // file can take a moment to land; that is no reason to blame the connection.
        val sinceNav = now - navigatedAt
        val navigating = navigatedAt > 0 && sinceNav < NAV_NOTE_MS
        var spinner = stuck
        var warningKind: String? = null
        if (stuck && st.firstFrame && wantPlay && st.mode != Mode.Scrub && st.error == null) {
            if (bufferSince == 0L) bufferSince = now
            val waited = now - bufferSince
            // Never blame "slow connection" or "can't reach" from elapsed buffering alone:
            // only confirmed network trouble from the engine names the network, and only the server's own word the internet.
            val (note, kind) = when {
                player.networkTrouble -> if (waited >= 10_000L) {
                    "Can't reach ${Api.name} · Retrying…" to "unreachable"
                } else {
                    "Reconnecting to ${Api.name}…" to "reconnecting"
                }
                player.filmLate -> "Waiting for the internet · Still trying…" to "film_late"
                navigating -> {
                    spinner = sinceNav >= NAV_QUIET_MS
                    null to null
                }
                silentFreeze -> if (waited >= 10_000L) {
                    "Still recovering playback…" to "recovering"
                } else {
                    null to null
                }
                waited >= 10_000L -> "Still loading…" to "loading"
                waited >= NAV_QUIET_MS -> "Buffering…" to "buffering"
                else -> null to null
            }
            st.stallNote = note
            warningKind = kind
            // Core Player rebuffers and reconnects by itself: a seek from here would only restart it.
        } else {
            bufferSince = 0L
            if (st.stallNote != null && !loading) st.stallNote = null
        }

        spinnerContext = when {
            silentFreeze -> "freeze"
            navigating -> "nav"
            else -> "viewing"
        }
        if (warningKind != null || st.stallNote == null) warningContext = warningKind

        if (silentFreeze && uiFreezeSince == 0L) {
            uiFreezeSince = now
            player.recordUiEvent("ui_freeze", "started|pos_ms=$rawPos")
        } else if (!silentFreeze && uiFreezeSince > 0L) {
            val dur = (now - uiFreezeSince).coerceAtLeast(0L)
            uiFreezeSince = 0L
            player.recordUiEvent("ui_freeze", "ended|dur_ms=$dur|pos_ms=$rawPos")
        }

        st.buffering = spinner
        st.playing = wantPlay // what you asked for: a moment's loading doesn't flip Pause to Play
        st.hasNext = player.hasNextMediaItem()
        if (dur != st.dur) st.dur = dur
        // Only push playhead updates into Compose when controls or an offer are visible (zero idle recompositions)
        if (st.mode != Mode.Hidden || st.pos == 0L) {
            st.pos = shownPos
            st.buffered = player.bufferedPosition
        }

        val o = offer()
        if (o?.kind == "next" && st.offer?.kind != "next") nextLeftMs = 10_000
        st.offer = o
        // the countdown runs only while you can see it: not under a panel, nor while the controls hide the card
        if (o?.kind == "next" && player.isPlaying && st.sheet == null && !(tv && st.mode == Mode.Full)) {
            nextLeftMs -= (now - lastTick).coerceIn(0, 1000)
            if (nextLeftMs <= 0) takeOffer()
        }
        st.nextLeft = if (st.offer?.kind == "next") nextLeftMs.coerceIn(0, 10_000) else 0
        lastTick = now
        warmNext(rawPos, dur)
        syncMediaSession(shownPos, dur)
    }

    /**
     * In an episode's last minute, the next one is made ready in the background (connected, opened, its first
     * seconds loaded), so Next or the countdown brings its picture up at once: the player takes that session over.
     * Moving back out of the last stretch lets it go, as does leaving the player.
     */
    private fun warmNext(pos: Long, dur: Long) {
        if (dur <= 0 || !st.firstFrame || st.error != null) return
        val left = dur - pos
        warmedNext?.let {
            if (left > NEXT_WARM_MS + 30_000L) { CorePrewarm.cancel(it); warmedNext = null }
            return
        }
        if (left > NEXT_WARM_MS || !player.hasNextMediaItem()) return
        if (current?.optString("type") != "episode") return
        // the very item the player will open next, so it finds this session by its address
        val media = player.getMediaItemAt(player.nextMediaItemIndex)
        val uri = media.localConfiguration?.uri ?: return
        if (uri.scheme == "file" || !CorePlayer.canOpen(uri)) return // a downloaded copy needs no warming
        warmedNext = uri.toString()
        // the next episode opens with these same choices (CorePlayer clears only the per-track overrides)
        CorePrewarm.warm(this, uri.toString(), 0, { authLines(uri) }, CorePlayer.prefLines(player.trackSelectionParameters), CorePlayer.sidecarLines(media))
    }

    /** Lets the next episode's session go, unless [keep] is the address now playing (the player took it over). */
    private fun dropWarmNext(keep: String? = null) {
        val w = warmedNext ?: return
        warmedNext = null
        if (w != keep) CorePrewarm.cancel(w)
    }

    /** Skip Intro inside the intro; the next-episode card in the credits / last 40 s of an episode. */
    private fun offer(): Offer? {
        val j = current ?: return null
        val pos = player.currentPosition / 1000.0
        val dur = st.dur / 1000.0
        val intro = j.optJSONObject("intro")
        val creditsAt = j.optJSONObject("credits")?.optDouble("start") ?: (if (dur > 0) dur - 40 else Double.MAX_VALUE)
        return when {
            intro != null && pos >= intro.optDouble("start") && pos < intro.optDouble("end") - 2 -> Offer("intro", "Skip intro", "", null)
            player.hasNextMediaItem() && j.optString("type") == "episode" && dismissedNext != currentId &&
                pos >= creditsAt && dur - pos > 3 -> {
                val n = queue.getOrNull(player.nextMediaItemIndex) ?: return null
                Offer(
                    "next", n.optString("title"), "Season ${n.optInt("season")}, Episode ${n.optInt("episode")}",
                    Api.img(n.optJSONObject("meta")?.optString("still")?.ifEmpty { null }, "w300"),
                )
            }
            else -> null
        }
    }

    // ---------- PlayerActions (the overlay calls these) ----------
    override fun loadingVisible(visible: Boolean, hasNote: Boolean) {
        if (released || !::player.isInitialized) return
        val now = android.os.SystemClock.elapsedRealtime()
        if (visible && uiSpinnerSince == 0L) {
            uiSpinnerSince = now
            player.recordUiEvent("ui_spinner", "shown|$spinnerContext")
        } else if (!visible && uiSpinnerSince > 0L) {
            val dur = (now - uiSpinnerSince).coerceAtLeast(0L)
            uiSpinnerSince = 0L
            player.recordUiEvent("ui_spinner", "hidden|dur_ms=$dur")
        }

        val activeWarn = if (visible && hasNote) warningContext else null
        if (activeWarn != uiWarningKind) {
            if (uiWarningKind != null && uiWarningSince > 0L) {
                val dur = (now - uiWarningSince).coerceAtLeast(0L)
                player.recordUiEvent("ui_warning", "hidden|kind=$uiWarningKind|dur_ms=$dur")
            }
            if (activeWarn != null) {
                uiWarningSince = now
                uiWarningKind = activeWarn
                player.recordUiEvent("ui_warning", "shown|kind=$activeWarn|net=${player.networkTrouble}")
            } else {
                uiWarningSince = 0L
                uiWarningKind = null
            }
        }
    }


    override fun togglePlay() {
        clearTapOrigin()
        if (st.scrub != null && st.mode != Mode.Scrub) {
            ui.removeCallbacks(settle)
            settle.run()
        }
        if (player.playbackState == Player.STATE_ENDED) player.seekTo(0)
        if (player.playWhenReady) {
            player.pause()
            showFull() // paused: title, bar and menu stay up
        } else {
            player.play()
            if (tv) st.mode = Mode.Hidden // back to just the picture, at once
            else if (st.mode == Mode.Full) poke()
        }
        st.playing = player.playWhenReady
    }

    private fun clearTapOrigin() {
        tapKey = 0
        tapDownTime = -1L
        tapSettled = false
    }

    /**
     * A press of Left/Right, as streaming apps do it: the turning mark adds up 10 s per tap immediately, and a single
     * keyframe seek fires once the taps pause (350 ms). Coalescing avoids hammering the hardware decoder with
     * back-to-back flushes on high-bitrate 4K/DV files, and cancels cleanly if the press turns into a hold.
     */
    private fun tapSkip(dir: Int, key: Int, downTime: Long) {
        ui.removeCallbacks(settle)
        ui.removeCallbacks(commit)
        ui.removeCallbacks(hideSeek)
        ui.removeCallbacks(autoHide)
        ui.removeCallbacks(clearSkipped)
        if (st.scrub == null) { holdOrigin = player.currentPosition; st.scrubFrom = holdOrigin }
        tapKey = key
        tapDownTime = downTime
        tapSettled = false
        val from = st.scrub ?: player.currentPosition
        val to = (from + dir * 10_000L).coerceIn(0, maxOf(0, st.dur - 1000))
        st.scrub = to
        if (st.skipped != 0 && (st.skipped > 0) != (dir > 0)) st.skipped = 0 // turned back: count afresh
        st.skipped += ((to - from) / 1000).toInt() // what the film really moves, near its start or end
        st.taps++
        st.thumbs?.ensure() // ready in case the next press is a hold
        ui.postDelayed(clearSkipped, 900)
        ui.postDelayed(settle, 350)
    }

    /** The taps have stopped: land on the accumulated target with one seek. */
    private val settle = Runnable {
        val to = st.scrub ?: return@Runnable
        if (scrubbedLive) seekSync(to) else skipTo(to)
        st.scrub = null
        // Keep holdOrigin only while the key from this tap is still down so a late hold can return to it.
        tapSettled = tapKey != 0 && abs(to - holdOrigin) > 1500
        refresh()
        if (st.mode == Mode.Full) poke()
    }

    /**
     * Left/Right held: the film holds still and the picture strip takes over. It stays after the key
     * comes up, so you can go back and forth: Left/Right step, a hold scrubs, OK lands and plays, Back cancels.
     */
    private fun startHold(dir: Int, key: Int, downTime: Long) {
        ui.removeCallbacks(clearSkipped)
        st.skipped = 0
        ui.removeCallbacks(commit)
        ui.removeCallbacks(settle)
        ui.removeCallbacks(autoHide)
        holdFrom = st.mode
        holdResume = player.playWhenReady
        val sameTap = tapKey != 0 && tapKey == key && tapDownTime == downTime
        val keepOrigin = st.scrub != null || sameTap
        if (!keepOrigin) { holdOrigin = player.currentPosition; st.scrubFrom = holdOrigin }
        holdSettled = sameTap && tapSettled
        clearTapOrigin()
        st.scrub = st.scrub ?: player.currentPosition
        player.playWhenReady = false
        st.mode = Mode.Scrub
        view.subtitleView?.visibility = android.view.View.INVISIBLE
        st.thumbs?.ensure(scrubbing = true)
        liveScrub(st.scrub) // a tap's target not yet landed: show it now
        runHold(dir, key)
    }

    private fun runHold(dir: Int, key: Int) {
        holdKey = key
        holdDir = dir
        holdStart = System.currentTimeMillis()
        holdLast = holdStart
        holding = true
        ui.removeCallbacks(holdTick)
        ui.post(holdTick)
    }

    private fun stopHold() {
        holding = false
        ui.removeCallbacks(holdTick)
    }

    /**
     * The picture follows the held position: Core Player shows the keyframe there (on core://, the server sends
     * just that frame), on the video itself. Ended by the next [seekSync].
     */
    private fun liveScrub(ms: Long?) {
        if (ms == null || ms == lastLiveMs) return
        // When scrub thumbnails are ready, keep the picture still under the Netflix-style strip,
        // and let the server warm where the drag rests instead.
        if (st.thumbs?.covers(ms) == true) { player.scrubHint(ms); return }
        // a held D-pad moves the target many times a second: one keyframe fetch per half second of movement at most
        if (lastLiveMs >= 0L && abs(ms - lastLiveMs) < 500L) { player.scrubHint(ms); return } // still warm where it rests
        lastLiveMs = ms
        scrubbedLive = true
        player.scrubTo(ms)
    }

    /** A hold cut short by something else (the next episode, an error): stop it and bring the subtitles back. */
    private fun abandonHold() {
        clearTapOrigin()
        holdSettled = false
        scrubbedLive = false // a new item or an error: the session it scrubbed is gone
        lastLiveMs = -1L
        if (st.mode != Mode.Scrub && !holding) return
        stopHold()
        view.subtitleView?.visibility = android.view.View.VISIBLE
        st.scrub = null
    }

    /** OK: land there and play: on the very picture the strip shows, when its time is known. */
    private fun landHold() {
        stopHold()
        val store = st.thumbs
        val to = st.scrub
        if (store != null && to != null && st.mode == Mode.Scrub) {
            store.landing(to)?.let { st.scrub = it.coerceIn(0, maxOf(0, st.dur - 1000)) }
        }
        view.subtitleView?.visibility = android.view.View.VISIBLE
        st.focusTo = null
        st.mode = Mode.Hidden
        commitScrub()
        player.playWhenReady = true
    }

    /** Back: as if nothing happened. */
    private fun cancelHold() {
        stopHold()
        val settled = holdSettled
        holdSettled = false
        clearTapOrigin()
        view.subtitleView?.visibility = android.view.View.VISIBLE
        st.focusTo = null
        st.mode = holdFrom
        st.scrub = null
        // the press that began the hold already jumped 10 s: go back to where you were
        // (a live scrub always lands: it holds the sound until it does)
        if (scrubbedLive || settled || abs(player.currentPosition - holdOrigin) > 1500) seekSync(holdOrigin, exact = true)
        if (holdResume) player.playWhenReady = true
        poke()
        if (st.mode == Mode.Seek) ui.postDelayed(hideSeek, 1200)
    }

    override fun scrub(deltaMs: Long) {
        if (st.mode == Mode.Hidden) st.mode = Mode.Seek
        if (st.scrub == null) st.scrubFrom = player.currentPosition
        val from = st.scrub ?: player.currentPosition
        st.scrub = (from + deltaMs).coerceIn(0, maxOf(0, st.dur - 1000))
        ui.removeCallbacks(commit)
        ui.removeCallbacks(hideSeek)
        ui.removeCallbacks(autoHide)
        ui.postDelayed(commit, 400) // one seek when you stop pressing, not one per press
    }

    override fun scrubTo(ms: Long, commit: Boolean) {
        st.scrub = ms.coerceIn(0, maxOf(0, st.dur - 1000))
        ui.removeCallbacks(this.commit)
        if (commit) commitScrub()
    }

    override fun commitScrub() {
        ui.removeCallbacks(commit)
        val to = st.scrub ?: return
        seekSync(to)
        st.scrub = null
        refresh()
        if (st.mode == Mode.Seek) ui.postDelayed(hideSeek, 1200) else poke()
    }

    /**
     * Lands on the nearest keyframe: the picture is there at once. An exact seek decodes forward from the keyframe
     * before. Back uses an exact landing to restore the original frame, even after a settled tap.
     */
    private fun seekSync(to: Long, exact: Boolean = false) {
        pendingSeekTo = to
        pendingSeekAt = System.currentTimeMillis()
        navigatedAt = pendingSeekAt
        st.pos = to
        if (scrubbedLive || exact) {
            scrubbedLive = false
            lastLiveMs = -1L
            player.commitScrub(to, exact = exact)
            seeked(to) // not a Media3 seek: no discontinuity is reported for it
        } else {
            player.seekTo(to) // Core Player lands on the keyframe by default
        }
    }

    /**
     * The taps' skip, as one move from where the film is: Core Player lands on a keyframe near [to] when there is one
     * (the picture is there at once) or exactly on it, from memory when it holds it.
     */
    private fun skipTo(to: Long) {
        val delta = to - player.currentPosition
        pendingSeekTo = to
        pendingSeekAt = System.currentTimeMillis()
        navigatedAt = pendingSeekAt
        st.pos = to
        if (delta == 0L) return
        player.skipBy(delta)
        seeked(to) // not a Media3 seek: no discontinuity is reported for it
    }

    override fun next() {
        if (!player.hasNextMediaItem()) return
        report(false)
        player.seekToNextMediaItem()
        poke()
    }

    /** Cancels any pending skip or scrub timer before an explicit jump or reload. */
    private fun cancelSkip() {
        ui.removeCallbacks(settle)
        ui.removeCallbacks(commit)
        clearTapOrigin()
        st.scrub = null
    }

    override fun takeOffer() {
        cancelSkip()
        when (st.offer?.kind) {
            "intro" -> current?.optJSONObject("intro")?.let { seekSync((it.optDouble("end") * 1000).toLong()) }
            "next" -> {
                send(currentId, 0, 0, ended = true)
                finishedCurrent = true
                player.seekToNextMediaItem()
            }
        }
        st.offer = null
    }

    override fun openSheet(s: Sheet) {
        when (s) {
            Sheet.Tracks -> buildTrackOptions(player.currentTracks)
            Sheet.Episodes -> buildEpisodes()
        }
        st.sheet = s
        ui.removeCallbacks(autoHide)
    }

    override fun closeSheet() {
        st.sheet = null
        st.focusTo = st.lastKey
        if (st.mode != Mode.Full) st.mode = Mode.Full
        poke()
    }

    /** Back on the next-episode buttons, or Watch credits: let the credits run. */
    override fun dismissOffer() {
        when (st.offer?.kind) {
            "next" -> dismissedNext = currentId
        }
        st.offer = null
        if (st.mode == Mode.Full) poke()
    }

    /** Start over: back to the first frame, playing. */
    override fun startOver() {
        cancelSkip()
        seekSync(0)
        player.playWhenReady = true
        st.mode = Mode.Hidden
    }

    private val settings by lazy { getSharedPreferences("settings", MODE_PRIVATE) }

    /** Small, Medium or Large, kept for every title. */
    override fun subSize(size: Int) {
        st.subSize = size.coerceIn(0, SubSizes.lastIndex)
        settings.edit().putString("subsize", SubSizes[st.subSize]).apply()
        applySubSize()
    }

    private fun applySubSize() {
        val scale = listOf(0.86f, 1.02f, 1.24f)[st.subSize]
        view.subtitleView?.setFractionalTextSize(SubtitleView.DEFAULT_TEXT_SIZE_FRACTION * scale)
    }

    override fun tapped() {
        when {
            st.sheet != null -> closeSheet()
            st.mode == Mode.Full -> st.mode = Mode.Hidden
            else -> showFull()
        }
    }

    override fun retry() {
        st.error = null
        player.prepare()
        player.play()
    }

    override fun close() = finish()

    private fun showFull(menu: Boolean = false) {
        ui.removeCallbacks(hideSeek)
        st.focusTo = if (menu) "act/0" else null // Down: straight to Audio & Subtitles
        st.mode = Mode.Full
        refresh()
        poke()
    }

    /** Restarts the auto-hide countdown (only while playing; paused stays up). */
    private fun poke() {
        ui.removeCallbacks(autoHide)
        if (player.playWhenReady) ui.postDelayed(autoHide, 5000)
    }

    private fun note(text: String) {
        st.note = text
        ui.removeCallbacks(clearNote)
        ui.postDelayed(clearNote, 2500)
    }

    /** The queue as a list to jump around in (episodes of the show). */
    private fun buildEpisodes() {
        st.episodes = if (queue.size < 2) emptyList() else queue.mapIndexed { i, j ->
            val dur = j.optJSONObject("info")?.optDouble("dur", 0.0) ?: 0.0
            TrackOption(
                "${j.optInt("episode")}. ${j.optString("title")}",
                dur.takeIf { it > 0 }?.let { mins((it * 1000).toLong()) } ?: "",
                j.optString("id") == currentId,
                Api.img(j.optJSONObject("meta")?.optString("still")?.ifEmpty { null }, "w500"),
            ) {
                st.sheet = null
                if (j.optString("id") != currentId) {
                    report(false)
                    player.seekTo(i, 0)
                }
                st.mode = Mode.Hidden
            }
        }
    }

    private fun loadThumbs(j: JSONObject?) {
        // pictures for scrubbing: fetched right away at home, only when first needed on a thin link
        if (j != null) st.thumbs?.load(j.optString("id"), j.optInt("thumbs"), eager = !Api.away, partial = j.optBoolean("thumbs_partial"))
    }

    // ---------- lifecycle ----------

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        volumeControlStream = AudioManager.STREAM_MUSIC
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }

        Api.init(this)
        val viewer = Api.viewer()
        reports = PlaybackReports(Viewer(
            intent.getStringExtra("serverScope") ?: viewer.server,
            intent.getStringExtra("viewer") ?: viewer.profile,
        ))
        Px.init(this)
        Offline.init(this, overMetered = true)
        resumeIndex = savedInstanceState?.getInt("index") ?: intent.getIntExtra("index", 0)
        resumePosition = savedInstanceState?.getLong("pos") ?: intent.getLongExtra("pos", 0L)
        resumePlaying = savedInstanceState?.getBoolean("playing", true) ?: true
        scope.launch {
            val result = PlaybackQueue.prepare(this@PlayerActivity, intent, Companion::itemFor)
            val prepared = result.getOrNull()
            lifecycle.withStarted {
                if (isFinishing) return@withStarted
                if (prepared == null || resumeIndex !in prepared.entries.indices) {
                    val message = if (result.exceptionOrNull() is MissingDownload)
                        "Offline copy unavailable. Download it again." else "Reopen this title to play it."
                    android.widget.Toast.makeText(this@PlayerActivity, message, android.widget.Toast.LENGTH_LONG).show()
                    finish()
                } else {
                    queue.addAll(prepared.entries)
                    localIds.addAll(prepared.localIds)
                    initializePlayer(resumeIndex, resumePosition, prepared.items)
                }
            }
        }
    }

    private var resumeIndex = 0
    private var resumePosition = 0L
    private var resumePlaying = true

    private fun rememberPlayback() {
        if (!::player.isInitialized || released) return
        resumeIndex = player.currentMediaItemIndex
        resumePosition = if (st.mode == Mode.Scrub) holdOrigin else player.currentPosition.coerceAtLeast(0L)
        resumePlaying = player.playWhenReady
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        rememberPlayback()
        outState.putInt("index", resumeIndex)
        outState.putLong("pos", resumePosition)
        outState.putBoolean("playing", resumePlaying)
    }

    private fun initializePlayer(index: Int, startPos: Long, items: List<MediaItem>) {
        tv = MainActivity.isTv(this)
        showLogo = intent.getStringExtra("logo")
        if (tv) st.thumbs = ThumbStore(this, scope)
        val fps =queue[index].optJSONObject("info")?.optDouble("fps", 0.0) ?: 0.0
        switchedRate = tv && matchRefreshRate(fps)

        player = newPlayer()
        setupMediaSession()
        buildViews()
        currentId = queue[index].optString("id")
        showTitle(queue[index])
        loadThumbs(queue[index])
        buildEpisodes()
        start(index, startPos, items)
        ui.postDelayed(report10s, 10_000)
        ui.post(tick)

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                when {
                    st.error != null -> finish()
                    st.sheet != null -> closeSheet()
                    st.scrub != null && st.mode == Mode.Seek -> { ui.removeCallbacks(commit); st.scrub = null; st.mode = Mode.Hidden } // cancel the seek
                    st.scrub != null -> {
                        ui.removeCallbacks(settle)
                        clearTapOrigin()
                        if (st.mode == Mode.Hidden) { st.scrub = null; finish() }
                        else { settle.run(); if (st.mode == Mode.Full && player.playWhenReady) st.mode = Mode.Hidden }
                    }
                    st.mode == Mode.Full && tv -> if (player.playWhenReady) st.mode = Mode.Hidden else finish() // paused: leave
                    st.mode == Mode.Seek -> st.mode = Mode.Hidden
                    st.offer?.kind == "next" -> dismissOffer() // keep watching as it is
                    else -> finish()
                }
            }
        })
    }

    private var switchedRate = false

    /** Core Player, the only player: anything it can't play ends in an error that says so. */
    private fun newPlayer(): CorePlayer {
        val c = CorePlayer(this) { uri -> authLines(uri) }
        c.uiTelemetryEnabled = true
        c.onDiagnostics = { report -> Api.diag("tv", BuildConfig.VERSION_NAME, report) }
        c.addListener(listener)
        return c
    }

    private fun start(index: Int, pos: Long, items: List<MediaItem>) {
        applyLanguagePrefs(queue[index])
        player.setMediaItems(items, index, pos)
        player.prepare()
        player.playWhenReady = resumePlaying
    }

    // ---------- per-show audio/subtitle language memory ----------

    private val langPrefs by lazy { getSharedPreferences("languages", MODE_PRIVATE) }

    private fun applyLanguagePrefs(j: JSONObject) {
        player.trackSelectionParameters = languageParams(this, j, player.trackSelectionParameters)
    }

    // ---------- the audio & subtitles menu ----------

    private fun buildTrackOptions(tracks: Tracks) {
        val audio = mutableListOf<TrackOption>()
        val text = mutableListOf<TrackOption>()
        var anyText = false
        for (g in tracks.groups) {
            for (i in 0 until g.length) {
                if (!g.isTrackSupported(i)) continue
                val f = g.getTrackFormat(i)
                val sel = g.isTrackSelected(i)
                when (g.type) {
                    C.TRACK_TYPE_AUDIO -> audio += TrackOption(langName(f.language, f.label), audioDetail(f), sel) { pickAudio(g, i) }
                    C.TRACK_TYPE_TEXT -> {
                        if (sel) anyText = true
                        text += TrackOption(langName(f.language, f.label), textDetail(f), sel) { pickText(g, i) }
                    }
                }
            }
        }
        // two rows still alike ("English", "English"): number them, so each one can be told apart and picked
        val dupes = text.groupingBy { it.title to it.detail }.eachCount().filterValues { it > 1 }.keys
        if (dupes.isNotEmpty()) {
            val seen = mutableMapOf<Pair<String, String>, Int>()
            for (k in text.indices) {
                val o = text[k]
                val key = o.title to o.detail
                if (key !in dupes) continue
                val n = (seen[key] ?: 0) + 1
                seen[key] = n
                text[k] = TrackOption(o.title, listOf(o.detail, "Track $n").filter { it.isNotEmpty() }.joinToString(" · "), o.selected, o.image, o.pick)
            }
        }
        if (text.isNotEmpty()) text.add(0, TrackOption("Off", "", !anyText) { pickText(null, 0) })
        st.audio = audio
        st.text = text
        st.combos = combos(tracks)
    }

    /**
     * Pills under the bar, as streaming apps show them: the likely pairs, picked in one press. Each of the first two audio languages
     * on its own, then the language playing with its own subtitles and with English ones. Other... has the rest.
     */
    private fun combos(tracks: Tracks): List<TrackOption> {
        class T(val g: Tracks.Group, val i: Int, val lang: String, val selected: Boolean, val forced: Boolean)
        val audio = mutableListOf<T>()
        val text = mutableListOf<T>()
        for (g in tracks.groups) for (i in 0 until g.length) {
            if (!g.isTrackSupported(i)) continue
            val f = g.getTrackFormat(i)
            val lang = f.language?.takeIf { it.isNotEmpty() && it != "und" }?.let { Locale.forLanguageTag(it).language } ?: continue
            val forced = f.selectionFlags and C.SELECTION_FLAG_FORCED != 0 || f.label?.contains("forced", true) == true
            when (g.type) {
                C.TRACK_TYPE_AUDIO -> audio += T(g, i, lang, g.isTrackSelected(i), forced)
                C.TRACK_TYPE_TEXT -> text += T(g, i, lang, g.isTrackSelected(i), forced)
            }
        }
        val now = audio.firstOrNull { it.selected } ?: audio.firstOrNull() ?: return emptyList()
        val subOn = text.firstOrNull { it.selected && !it.forced }
        val name = { l: String -> langName(l, null) }
        val out = mutableListOf<TrackOption>()
        val langs = (listOf(now) + audio).distinctBy { it.lang }.take(2)
        for (a in langs) out += TrackOption(name(a.lang), "", a.lang == now.lang && subOn == null) { pickCombo(a.g, a.i, null, 0) }
        val subs = text.filter { !it.forced && (it.lang == now.lang || it.lang == "en") }.distinctBy { it.lang }.sortedBy { if (it.lang == now.lang) 0 else 1 }
        for (t in subs) {
            val words = if (t.lang == now.lang) "${name(now.lang)} with Subtitles" else "${name(now.lang)} with ${name(t.lang)} Subtitles"
            out += TrackOption(words, "", subOn?.lang == t.lang) { pickCombo(now.g, now.i, t.g, t.i) }
        }
        return out.take(4)
    }

    private fun pickCombo(ag: Tracks.Group, ai: Int, tg: Tracks.Group?, ti: Int) {
        val aLang = ag.getTrackFormat(ai).language
        val b = player.trackSelectionParameters.buildUpon()
            .setOverrideForType(TrackSelectionOverride(ag.mediaTrackGroup, ai))
            .apply { if (aLang != null) setPreferredAudioLanguage(aLang) }
        val k = current?.let(::langKey)
        val ed = if (k != null) langPrefs.edit() else null
        if (k != null && aLang != null) ed?.putString("a:$k", aLang)
        if (tg == null) {
            b.clearOverridesOfType(C.TRACK_TYPE_TEXT).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
            if (k != null) ed?.putString("t:$k", "off")
        } else {
            val tLang = tg.getTrackFormat(ti).language
            b.setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setIgnoredTextSelectionFlags(0)
                .setOverrideForType(TrackSelectionOverride(tg.mediaTrackGroup, ti))
                .setPreferredTextLanguage(tLang)
            if (k != null && tLang != null) ed?.putString("t:$k", tLang)
        }
        ed?.apply()
        player.trackSelectionParameters = b.build()
    }

    private fun pickAudio(g: Tracks.Group, i: Int) {
        val lang = g.getTrackFormat(i).language
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, i))
            .apply { if (lang != null) setPreferredAudioLanguage(lang) }
            .build()
        current?.let { j -> lang?.let { langPrefs.edit().putString("a:${langKey(j)}", it).apply() } }
    }

    private fun pickText(g: Tracks.Group?, i: Int) {
        val b = player.trackSelectionParameters.buildUpon()
        val k = current?.let(::langKey)
        if (g == null) {
            b.clearOverridesOfType(C.TRACK_TYPE_TEXT).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
            k?.let { langPrefs.edit().putString("t:$it", "off").apply() }
        } else {
            val lang = g.getTrackFormat(i).language
            b.setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setIgnoredTextSelectionFlags(0)
                .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, i))
                .setPreferredTextLanguage(lang)
            if (k != null && lang != null) langPrefs.edit().putString("t:$k", lang).apply()
        }
        player.trackSelectionParameters = b.build()
    }

    /** "English": the language, in the TV's own words. A file's raw track title is only the last resort. */
    private fun langName(code: String?, label: String?): String {
        val name = code?.takeIf { it.isNotEmpty() && it != "und" }
            ?.let { Locale.forLanguageTag(it).getDisplayLanguage(Locale.getDefault()) }
            ?.takeIf { it.isNotEmpty() && it != code }
        val clean = Api.cleanTrackLabel(label?.substringBefore('|'))
        return name ?: clean.takeIf { it.isNotEmpty() } ?: "Unknown"
    }

    /** "Dolby Digital+ 5.1": what it is, never a file's raw track title. */
    private fun audioDetail(f: Format): String {
        val codec = when (f.sampleMimeType) {
            MimeTypes.AUDIO_E_AC3_JOC -> "Dolby Atmos"
            MimeTypes.AUDIO_E_AC3 -> "Dolby Digital+"
            MimeTypes.AUDIO_AC3 -> "Dolby Digital"
            MimeTypes.AUDIO_TRUEHD -> "TrueHD"
            MimeTypes.AUDIO_DTS_X -> "DTS:X"
            MimeTypes.AUDIO_DTS_HD -> "DTS-HD"
            MimeTypes.AUDIO_DTS, MimeTypes.AUDIO_DTS_EXPRESS -> "DTS"
            MimeTypes.AUDIO_AAC -> "AAC"
            MimeTypes.AUDIO_OPUS -> "Opus"
            MimeTypes.AUDIO_FLAC -> "FLAC"
            MimeTypes.AUDIO_VORBIS -> "Vorbis"
            MimeTypes.AUDIO_MPEG -> "MP3"
            MimeTypes.AUDIO_RAW -> "PCM"
            else -> ""
        }
        val ch = when (f.channelCount) {
            Format.NO_VALUE -> ""
            1 -> "Mono"
            2 -> "Stereo"
            6 -> "5.1"
            8 -> "7.1"
            else -> "${f.channelCount} ch"
        }
        val commentary = "Commentary".takeIf { f.label?.contains("commentary", ignoreCase = true) == true }
        return listOfNotNull(commentary, listOf(codec, ch).filter { it.isNotEmpty() }.joinToString(" ").ifEmpty { null }).joinToString(" · ")
    }

    /**
     * "SDH", "Forced": what tells two subtitle tracks apart. A track title saying something else ("Signs & Songs",
     * "Latin American") is kept too, minus the language it repeats, so two English tracks never read the same.
     */
    private fun textDetail(f: Format): String {
        val label = Api.cleanTrackLabel(f.label?.substringBefore('|'))
        val tags = listOfNotNull(
            "Forced".takeIf { f.selectionFlags and C.SELECTION_FLAG_FORCED != 0 || label.contains("forced", ignoreCase = true) },
            "SDH".takeIf { f.roleFlags and C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND != 0 || Regex("""(?i)\b(sdh|cc|hi)\b""").containsMatchIn(label) },
            "Commentary".takeIf { label.contains("commentary", ignoreCase = true) },
        )
        if (tags.isNotEmpty()) return tags.joinToString(" · ")
        // no language: the row's name is already the title (langName), repeating it says nothing
        if (f.language.isNullOrEmpty() || f.language == "und") return ""
        val lang = langName(f.language, null)
        val rest = label.replace(Regex("(?i)^" + Regex.escape(lang) + """\b[\s\-–—:·(\[]*"""), "")
            .trim(' ', '(', ')', '[', ']', '-', '–', '—', ':', '·')
        return rest.takeIf { it.isNotEmpty() && !it.equals(lang, true) && !it.equals(f.language.orEmpty(), true) }.orEmpty()
    }

    // ---------- media items ----------

    private fun showTitle(j: JSONObject) {
        val (t, s) = titles(j)
        st.title = t
        st.sub = s
        val m = j.optJSONObject("meta")
        st.logo = Api.img(m?.optString("logo")?.ifEmpty { null }, "w500") ?: showLogo
        st.cover =Api.img(m?.optString("backdrop")?.ifEmpty { null }, "w1280")
            ?: Api.img(m?.optString("still")?.ifEmpty { null }, "w780")
        updateSessionMetadata(j, st.dur)
    }

    /** Exposes playback state and transport controls to Google Assistant, HDMI-CEC and Google Home remotes. */
    private fun setupMediaSession() {
        mediaSession = MediaSession(this, "MediaCore").apply {
            setCallback(object : MediaSession.Callback() {
                override fun onPlay() {
                    if (!released && !player.playWhenReady) togglePlay()
                }
                override fun onPause() {
                    if (!released && player.playWhenReady) togglePlay()
                }
                override fun onStop() {
                    if (!released) finish()
                }
                override fun onSeekTo(pos: Long) {
                    if (released) return
                    cancelSkip()
                    seekSync(pos.coerceIn(0, maxOf(0, st.dur - 1000)))
                    refresh()
                }
                override fun onFastForward() {
                    if (released || st.dur <= 0) return
                    cancelSkip()
                    skipTo((player.currentPosition + 10_000L).coerceIn(0, maxOf(0, st.dur - 1000)))
                    refresh()
                }
                override fun onRewind() {
                    if (released || st.dur <= 0) return
                    cancelSkip()
                    skipTo((player.currentPosition - 10_000L).coerceIn(0, maxOf(0, st.dur - 1000)))
                    refresh()
                }
                override fun onSkipToNext() {
                    if (!released) next()
                }
                override fun onSkipToPrevious() {
                    if (released) return
                    if (player.currentPosition > 5_000L || !player.hasPreviousMediaItem()) {
                        startOver()
                    } else {
                        report(false)
                        player.seekToPreviousMediaItem()
                        poke()
                    }
                }
            }, ui)
            isActive = true
        }
    }

    private fun updateSessionMetadata(j: JSONObject, durMs: Long) {
        val s = mediaSession ?: return
        val (title, sub) = titles(j)
        val b = PlatformMediaMetadata.Builder()
            .putString(PlatformMediaMetadata.METADATA_KEY_TITLE, title)
        if (sub.isNotEmpty()) b.putString(PlatformMediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE, sub)
        if (durMs > 0) b.putLong(PlatformMediaMetadata.METADATA_KEY_DURATION, durMs)
        s.setMetadata(b.build())
        lastSessionDur = durMs
    }

    private fun syncMediaSession(posMs: Long, durMs: Long) {
        val s = mediaSession ?: return
        if (durMs > 0 && durMs != lastSessionDur) current?.let { updateSessionMetadata(it, durMs) }
        val state = when {
            st.error != null -> PlaybackState.STATE_ERROR
            player.playbackState == Player.STATE_BUFFERING -> PlaybackState.STATE_BUFFERING
            player.playbackState == Player.STATE_ENDED -> PlaybackState.STATE_STOPPED
            player.playWhenReady -> PlaybackState.STATE_PLAYING
            else -> PlaybackState.STATE_PAUSED
        }
        val hasNext = player.hasNextMediaItem()
        val speed = if (state == PlaybackState.STATE_PLAYING) 1f else 0f
        // the session extrapolates from the last published position at its speed: republish only when the
        // real position strays from that (a seek, a stall), not every few seconds of ordinary playback
        val now = android.os.SystemClock.elapsedRealtime()
        val expected = lastSessionPos + ((now - lastSessionAt) * lastSessionSpeed.toDouble()).toLong()
        val posJumped = lastSessionPos < 0L || abs(posMs - expected) > 2500L
        if (state == lastSessionState && speed == lastSessionSpeed && hasNext == lastSessionHasNext && !posJumped) return
        lastSessionState = state
        lastSessionPos = posMs
        lastSessionAt = now
        lastSessionSpeed = speed
        lastSessionHasNext = hasNext
        var actions = PlaybackState.ACTION_PLAY or
            PlaybackState.ACTION_PAUSE or
            PlaybackState.ACTION_PLAY_PAUSE or
            PlaybackState.ACTION_SEEK_TO or
            PlaybackState.ACTION_FAST_FORWARD or
            PlaybackState.ACTION_REWIND or
            PlaybackState.ACTION_SKIP_TO_PREVIOUS or
            PlaybackState.ACTION_STOP
        if (hasNext) actions = actions or PlaybackState.ACTION_SKIP_TO_NEXT
        s.setPlaybackState(
            PlaybackState.Builder()
                .setActions(actions)
                .setState(state, posMs.coerceAtLeast(0L), speed, now)
                .build(),
        )
    }

    private val listener = object : Player.Listener {
        override fun onMediaItemTransition(item: MediaItem?, reason: Int) {
            if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO && currentId.isNotEmpty()) {
                send(currentId, 0, 0, ended = true) // the previous episode played to the end
            }
            val changed = item?.mediaId != currentId
            currentId = item?.mediaId ?: ""
            finishedCurrent = false
            current?.let { showTitle(it); loadThumbs(it) }
            buildEpisodes()
            if (changed) {
                dropWarmNext(keep = item?.localConfiguration?.uri?.toString())
                navigatedAt = 0L
                bufferSince = 0L
                uiSpinnerSince = 0L
                uiWarningSince = 0L
                uiWarningKind = null
                uiFreezeSince = 0L
                st.stallNote = null
                autoRetries = 0
                cleanSince = 0L
                pendingSeekTo = null
                lastSessionPos = -1L
                ui.removeCallbacks(retryRun)
                st.firstFrame = false
                cancelSkip()
                abandonHold()
                st.mode = Mode.Hidden
                val fps = current?.optJSONObject("info")?.optDouble("fps", 0.0) ?: 0.0
                switchedRate = tv && matchRefreshRate(fps)
                // a track picked for one episode doesn't exist in the next; the language preference carries over
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon().clearOverrides().build()
            }
            refresh()
        }

        override fun onRenderedFirstFrame() {
            st.firstFrame = true
            if (!Api.away) st.thumbs?.ensure() // warm up the 5-frame filmstrip right after the first frame lands
            if (::shade.isInitialized && shade.alpha > 0f) shade.animate().alpha(0f).setDuration(if (Move.reduced) 100 else 300).setInterpolator(ease).start()
        }

        override fun onPositionDiscontinuity(oldPosition: Player.PositionInfo, newPosition: Player.PositionInfo, reason: Int) {
            if (reason == Player.DISCONTINUITY_REASON_SEEK) seeked(newPosition.positionMs)
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            st.playing = player.playWhenReady
            if (!isPlaying && player.playbackState == Player.STATE_READY) report(false) // paused
            if (isPlaying && st.mode == Mode.Full) poke()
        }

        override fun onPlaybackStateChanged(state: Int) {
            refresh()
            if (state == Player.STATE_ENDED) {
                finishedCurrent = true
                send(currentId, 0, 0, ended = true)
                finish()
            }
        }

        override fun onTracksChanged(tracks: Tracks) {
            buildTrackOptions(tracks) // the pills under the bar follow what's playing
            // audio-only files never render a frame
            if (!tracks.isTypeSupported(C.TRACK_TYPE_VIDEO)) st.firstFrame = true
        }

        override fun onPlayerError(error: PlaybackException) {
            // the server answered, just not with the file (signed out, removed, no access): retrying can't help.
            // Core Player reports HTTP and core:// refusals as connection errors; its message carries either the HTTP
            // status ("Core Player: server: 404: the file is gone") or core:// reason ("server: not allowed", "server: no such file").
            val msg = error.message.orEmpty()
            val httpCode = Regex("server: (\\d{3})\\b").find(msg)?.groupValues?.get(1)?.toIntOrNull()
            val authRefused = error.errorCode == PlaybackException.ERROR_CODE_IO_NO_PERMISSION ||
                httpCode == 401 || httpCode == 403 ||
                msg.contains("server: not allowed", ignoreCase = true)
            val missing = error.errorCode == PlaybackException.ERROR_CODE_IO_FILE_NOT_FOUND ||
                httpCode == 404 || httpCode == 410 ||
                msg.contains("server: no such file", ignoreCase = true)
            val refused = authRefused || missing
            val network = !refused &&
                error.errorCode in PlaybackException.ERROR_CODE_IO_UNSPECIFIED..PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE
            if (network && autoRetries < 2 && !released) {
                autoRetries++
                st.buffering = true
                warningContext = "connection_lost"
                st.stallNote = "Connection lost · Reconnecting…"
                ui.removeCallbacks(retryRun)
                ui.postDelayed(retryRun, autoRetries * 1200L)
                return
            }
            report(false)
            val decoder = error.errorCode in listOf(
                PlaybackException.ERROR_CODE_DECODING_FAILED, PlaybackException.ERROR_CODE_DECODER_INIT_FAILED,
                PlaybackException.ERROR_CODE_DECODER_QUERY_FAILED, PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED,
                PlaybackException.ERROR_CODE_DECODING_FORMAT_EXCEEDS_CAPABILITIES,
            )
            val format = error.errorCode == PlaybackException.ERROR_CODE_PARSING_CONTAINER_MALFORMED
            val hint = when {
                decoder -> "This TV can't decode this video."
                format -> "This file looks damaged or isn't in a format the player reads."
                authRefused -> "${Api.name} refused this video. Try signing in again."
                missing -> "${Api.name} couldn't find this video. It may have been moved or removed."
                network -> "Lost the connection to ${Api.name}. Check that you're on the home Wi-Fi."
                else -> "Something went wrong while playing."
            }
            ui.removeCallbacks(retryRun)
            st.stallNote = null
            cancelSkip()
            abandonHold()
            st.mode = Mode.Hidden
            st.sheet = null
            st.error = PlayError("Can't play this", hint, "${error.errorCodeName}  ${error.cause?.message ?: error.message ?: ""}".trim())
        }
    }

    /** A seek landed (or a scrub ended): loading after it isn't a stall. */
    private fun seeked(posMs: Long) {
        bufferSince = 0L
        st.stallNote = null
        lastPosSeen = posMs
        lastPosAt = System.currentTimeMillis()
        lastSessionPos = -1L
    }

    private fun report(ended: Boolean) {
        if (currentId.isEmpty() || finishedCurrent || released) return
        val dur = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0
        // while the picture strip is up the film sits at a preview, not where you are: report where you were
        val pos = if (st.mode == Mode.Scrub) holdOrigin else player.currentPosition
        send(currentId, pos, dur, ended)
    }

    private fun send(id: String, pos: Long, dur: Long, ended: Boolean) {
        Offline.report(reports.owner, reports.next(id, pos, dur, ended), id in localIds)
    }

    // ---------- remote control ----------

    /** -1 or 1 for the keys that move through the film, else 0. */
    private fun skipDir(keyCode: Int) = when (keyCode) {
        KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_MEDIA_REWIND -> -1
        KeyEvent.KEYCODE_DPAD_RIGHT, KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> 1
        else -> 0
    }

    /** The strip is up: Left/Right step, a hold scrubs, OK lands and plays, Back cancels. Nothing else counts. */
    private fun scrubKeys(event: KeyEvent) {
        val down = event.action == KeyEvent.ACTION_DOWN
        val first = down && event.repeatCount == 0
        val dir = skipDir(event.keyCode)
        when {
            dir != 0 -> when {
                first -> {
                    st.scrub = ((st.scrub ?: player.currentPosition) + dir * 10_000L).coerceIn(0, maxOf(0, st.dur - 1000))
                    liveScrub(st.scrub)
                }
                down -> if (!holding) runHold(dir, event.keyCode)
                event.keyCode == holdKey -> stopHold()
            }
            event.keyCode == KeyEvent.KEYCODE_BACK -> if (event.action == KeyEvent.ACTION_UP) cancelHold()
            event.keyCode in listOf(
                KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER,
                KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_MEDIA_PLAY, KeyEvent.KEYCODE_HEADSETHOOK,
            ) -> if (first) landHold()
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (!::player.isInitialized || released) return super.dispatchKeyEvent(event)
        // Volume and mute go straight to the system without waking or poking our overlay,
        // so holding Volume Up/Down ramps smoothly via Android TV / HDMI-CEC.
        when (event.keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP, KeyEvent.KEYCODE_VOLUME_DOWN, KeyEvent.KEYCODE_VOLUME_MUTE -> return super.dispatchKeyEvent(event)
        }
        if (tv && st.mode == Mode.Scrub) { scrubKeys(event); return true }
        if (event.action == KeyEvent.ACTION_UP && tapKey != 0 && event.keyCode == tapKey && event.downTime == tapDownTime) {
            clearTapOrigin()
        }
        val down = event.action == KeyEvent.ACTION_DOWN
        val first = down && event.repeatCount == 0
        // media keys do the same thing whatever is on screen
        when (event.keyCode) {
            KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_HEADSETHOOK -> { if (first) togglePlay(); return true }
            KeyEvent.KEYCODE_MEDIA_PLAY -> { if (first && !player.playWhenReady) togglePlay(); return true }
            KeyEvent.KEYCODE_MEDIA_PAUSE -> { if (first && player.playWhenReady) togglePlay(); return true }
            KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> if (!tv) { if (down) scrub(scrubStep(event.repeatCount) * 3); return true }
            KeyEvent.KEYCODE_MEDIA_REWIND -> if (!tv) { if (down) scrub(-scrubStep(event.repeatCount)); return true }
            KeyEvent.KEYCODE_MEDIA_NEXT -> { if (first) next(); return true }
        }
        if (tv) {
            // a press skips, a hold scrubs: with nothing on screen, on the bar, or from the remote's own keys
            val dir = skipDir(event.keyCode)
            val isDpad = event.keyCode == KeyEvent.KEYCODE_DPAD_LEFT || event.keyCode == KeyEvent.KEYCODE_DPAD_RIGHT
            val free = st.error == null && st.sheet == null && (st.mode != Mode.Full || st.barFocused || !isDpad)
            if (dir != 0 && free) {
                if (st.dur <= 0) return true // nothing loaded yet to skip through
                if (first) tapSkip(dir, event.keyCode, event.downTime)
                else if (down) startHold(dir, event.keyCode, event.downTime)
                return true
            }
        }
        if (st.error != null || st.sheet != null) return super.dispatchKeyEvent(event)
        if (st.mode == Mode.Full) {
            if (down) poke()
            if (first && event.keyCode == KeyEvent.KEYCODE_MENU) { if (player.playWhenReady) st.mode = Mode.Hidden; return true }
            return super.dispatchKeyEvent(event)
        }
        // Hidden or seeking: OK pauses (or takes the offer), Left/Right skip, Up/Down/Menu open the controls
        if (down) {
            when (event.keyCode) {
                KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> {
                    if (first) when {
                        st.scrub != null && st.mode == Mode.Seek -> commitScrub()
                        st.scrub != null -> togglePlay()
                        st.offer != null -> takeOffer()
                        else -> togglePlay()
                    }
                    return true
                }
                KeyEvent.KEYCODE_DPAD_LEFT -> { scrub(-scrubStep(event.repeatCount)); return true }
                KeyEvent.KEYCODE_DPAD_RIGHT -> { scrub(scrubStep(event.repeatCount)); return true }
                KeyEvent.KEYCODE_DPAD_UP, KeyEvent.KEYCODE_MENU -> { if (first) showFull(); return true }
                KeyEvent.KEYCODE_DPAD_DOWN -> { if (first) showFull(menu = true); return true }
            }
        }
        if (event.action == KeyEvent.ACTION_UP && event.keyCode in listOf(
                KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER,
                KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_DPAD_RIGHT, KeyEvent.KEYCODE_DPAD_UP, KeyEvent.KEYCODE_DPAD_DOWN,
            )
        ) return true // the matching key-up must not reach the controls that just appeared
        return super.dispatchKeyEvent(event)
    }

    // ---------- refresh-rate matching (24p films at 24 Hz: no judder) ----------

    private fun matchRefreshRate(fps: Double): Boolean {
        if (fps <= 0) return false
        @Suppress("DEPRECATION")
        val display = (if (Build.VERSION.SDK_INT >= 30) display else windowManager.defaultDisplay) ?: return false
        val cur = display.mode
        val modes = display.supportedModes.filter {
            it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight
        }
        // exact rate, then double (48/50/60 Hz), then near-exact (24 for 23.976)
        val pick = listOf(1 to 0.01, 2 to 0.02, 1 to 0.06, 2 to 0.12).firstNotNullOfOrNull { (mult, tol) ->
            modes.firstOrNull { abs(it.refreshRate - fps * mult) < tol }
        } ?: return false
        if (pick.modeId == cur.modeId) return false
        window.attributes = window.attributes.also { it.preferredDisplayModeId = pick.modeId }
        return true
    }

    // ---------- views ----------

    private fun buildViews() {
        val root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        view = PlayerView(this).apply {
            player = this@PlayerActivity.player
            useController = false
            setShowBuffering(PlayerView.SHOW_BUFFERING_NEVER)
            resizeMode = AspectRatioFrameLayout.RESIZE_MODE_FIT
            keepScreenOn = true
            isFocusable = false
            descendantFocusability = ViewGroup.FOCUS_BLOCK_DESCENDANTS
            subtitleView?.apply {
                // soft shadow rather than a heavy outline; a little higher than the edge
                setStyle(
                    CaptionStyleCompat(
                        Color.WHITE, Color.TRANSPARENT, Color.TRANSPARENT,
                        CaptionStyleCompat.EDGE_TYPE_DROP_SHADOW, 0xE6000000.toInt(), subtitleFace(),
                    ),
                )
                setBottomPaddingFraction(0.09f)
            }
        }
        st.subSize = SubSizes.indexOf(settings.getString("subsize", null)).takeIf { it >= 0 } ?: 1
        applySubSize()
        root.addView(view, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        shade = android.view.View(this).apply { setBackgroundColor(Color.BLACK) }
        root.addView(shade, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))

        val overlay = ComposeView(this).apply {
            setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnViewTreeLifecycleDestroyed)
            setContent {
                AppTheme {
                    @kotlin.OptIn(ExperimentalFoundationApi::class)
                    CompositionLocalProvider(LocalBringIntoViewSpec provides rememberMinimalSpec()) {
                        PlayerOverlay(st, this@PlayerActivity, tv, onChrome = { lift ->
                            // moved as a whole: image subtitles (PGS) ignore padding
                            view.subtitleView?.let { sv -> sv.animate().translationY(-lift * sv.height).setDuration(if (Move.reduced) 0L else Move.Screen.toLong()).setInterpolator(ease).start() }
                        })
                    }
                }
            }
        }
        root.addView(overlay, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        curtain = android.view.View(this).apply { setBackgroundColor(Color.BLACK); alpha = 0f }
        root.addView(curtain, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        setContentView(root)
    }

    /** The app's own Source Sans for subtitles, at a sturdy 600, as a file: a variable font's weight needs one. */
    private fun subtitleFace(): Typeface = runCatching {
        val f = java.io.File(cacheDir, "subtitles-${BuildConfig.VERSION_CODE}.ttf")
        if (f.length() == 0L) resources.openRawResource(R.font.source_sans).use { i -> f.outputStream().use { i.copyTo(it) } }
        Typeface.Builder(f).setFontVariationSettings("'wght' 600").build()
    }.getOrNull() ?: Typeface.create("sans-serif-medium", Typeface.NORMAL)

    /** Leaving while on screen: fade to black first; the app underneath then fades up from black. */
    override fun finish() {
        if (leaving || !::curtain.isInitialized || !lifecycle.currentState.isAtLeast(androidx.lifecycle.Lifecycle.State.STARTED)) {
            leaving = true
            super.finish()
            @Suppress("DEPRECATION") overridePendingTransition(0, 0)
            return
        }
        leaving = true
        curtain.animate().alpha(1f).setDuration(if (Move.reduced) 100 else Move.Black.toLong()).setInterpolator(ease).withEndAction {
            super.finish()
            @Suppress("DEPRECATION") overridePendingTransition(0, 0)
        }.start()
    }

    override fun onPause() {
        super.onPause()
        report(false) // before the screen underneath wakes and asks: onStop only comes after that
    }

    override fun onStop() {
        super.onStop()
        // leaving (Home button, Back, screen off): save the spot and free the decoder
        report(false)
        rememberPlayback()
        release()
        if (!isChangingConfigurations) finish()
    }

    override fun onDestroy() {
        super.onDestroy()
        release()
        scope.cancel()
        if (isFinishing) PlaybackQueue.discard(this, intent)
    }

    private fun release() {
        if (released || !::player.isInitialized) return
        released = true
        mediaSession?.isActive = false
        mediaSession?.release()
        mediaSession = null
        dropWarmNext() // leaving before the next episode: its connection and thread go now
        st.thumbs?.release()
        scope.cancel()
        ui.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        player.release()
    }

    companion object {
        /** After a seek or skip: this long with no sign of loading, then a spinner alone until [NAV_NOTE_MS]. */
        private const val NAV_QUIET_MS = 1_500L
        private const val NAV_NOTE_MS = 4_000L
        /** The next episode is made ready this long before the current one ends. */
        private const val NEXT_WARM_MS = 60_000L


        /** Where Play starts [item]: resuming part-way backs up 2.5 s so the scene or sentence picks up from its start. */
        private fun startPos(item: Item, fromStart: Boolean): Long = when {
            fromStart || item.watched -> 0L
            item.pos > 5_000L -> (item.pos - 2_500L).coerceAtLeast(0L)
            else -> item.pos
        }

        /** The device key for a stream from the server (core:// or http://); nothing for a local file. Not on the main thread. */
        private fun authLines(uri: Uri): List<String> =
            if (uri.scheme == "http" || uri.scheme == "core") listOfNotNull(Api.authHeader()?.let { "Authorization: $it" }) else emptyList()

        /** Movies remember per film, episodes per show. */
        private fun langKey(j: JSONObject) = j.optString("show_id").ifEmpty { j.optString("id") }

        /** [base] with the audio and subtitle languages kept for this film or show. */
        private fun languageParams(ctx: Context, j: JSONObject, base: TrackSelectionParameters): TrackSelectionParameters {
            val langPrefs = ctx.getSharedPreferences("languages", MODE_PRIVATE)
            val k = langKey(j)
            val audio = langPrefs.getString("a:$k", null)
            val text = langPrefs.getString("t:$k", null)
            return base.buildUpon().apply {
                // prefer saved language, otherwise English (the file's default if absent)
                setPreferredAudioLanguage(audio ?: "en")
                when (text) {
                    null -> {}
                    // off stays off, as when it was picked: forced or default tracks don't switch it back on
                    "off" -> setIgnoredTextSelectionFlags(C.SELECTION_FLAG_DEFAULT).setPreferredTextLanguage(null).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                    else -> setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setPreferredTextLanguage(text)
                }
            }.build()
        }

        /** What the player opens for an item: a downloaded copy, else the server's stream (core:// when it offers it). */
        private fun itemFor(j: JSONObject, local: java.io.File?): MediaItem {
            val id = j.optString("id")
            val subs = j.optJSONArray("subs").objects().mapIndexed { n, s ->
                val subUri = if (local != null) Offline.localSub(id, n)?.let { Uri.fromFile(it) } else null
                MediaItem.SubtitleConfiguration.Builder(subUri ?: Uri.parse(Api.sub(id, n)))
                    .setMimeType(
                        when (s.optString("mime")) {
                            "text/x-ssa" -> MimeTypes.TEXT_SSA
                            "text/vtt" -> MimeTypes.TEXT_VTT
                            else -> MimeTypes.APPLICATION_SUBRIP
                        },
                    )
                    .setLanguage(s.optString("lang").ifEmpty { null })
                    .setLabel(s.optString("label"))
                    .setSelectionFlags(if (s.optBoolean("forced")) C.SELECTION_FLAG_FORCED else 0)
                    .build()
            }
            val (title, sub) = titles(j)
            return MediaItem.Builder()
                .setUri(local?.let { Uri.fromFile(it) } ?: Uri.parse(Api.playbackUrl(id)))
                .setMediaId(id)
                .setSubtitleConfigurations(subs)
                .setMediaMetadata(MediaMetadata.Builder().setTitle(title).setSubtitle(sub).build())
                .build()
        }

        private fun titles(j: JSONObject): Pair<String, String> {
            val meta = j.optJSONObject("meta")
            return if (j.optString("type") == "episode") {
                j.optString("show") to "S${j.optInt("season")}, E${j.optInt("episode")} · ${j.optString("title")}"
            } else {
                (meta?.optString("title")?.ifEmpty { null } ?: j.optString("title")) to
                    (j.optInt("year").takeIf { it > 0 }?.toString() ?: "")
            }
        }

        /**
         * Instant start: makes [item] ready to play from where Play would start it, in the background, so pressing
         * Play brings the picture up at once (the player takes this session over). Returns the address warmed, for
         * [CorePrewarm.cancel] when the page closes without Play; null when there's nothing to warm (a downloaded copy).
         */
        suspend fun prewarm(ctx: Context, item: Item, fromStart: Boolean = false): String? {
            if (Api.base.isEmpty() || kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { Offline.localVideo(item.id) != null }) return null
            val media = itemFor(item.raw, null)
            val uri = media.localConfiguration?.uri ?: return null
            if (!CorePlayer.canOpen(uri)) return null
            val params = languageParams(ctx, item.raw, TrackSelectionParameters.getDefaults(ctx))
            CorePrewarm.warm(ctx, uri.toString(), startPos(item, fromStart), { authLines(uri) }, CorePlayer.prefLines(params), CorePlayer.sidecarLines(media))
            return uri.toString()
        }

        suspend fun play(ctx: Context, queue: List<Item>, index: Int, fromStart: Boolean = false, logo: String? = null) {
            val start = queue.getOrNull(index) ?: return
            val pos = startPos(start, fromStart)
            val viewer = Api.viewer()
            val launched = PlaybackQueue.launch(
                ctx, Intent(ctx, PlayerActivity::class.java)
                    .putExtra("serverScope", viewer.server)
                    .putExtra("viewer", viewer.profile)
                    .putExtra("index", index)
                    .putExtra("pos", pos)
                    .putExtra("logo", logo),
                queue,
            )
            check(launched) // Home restores the screen if launch failed during its fade.
        }
    }
}
