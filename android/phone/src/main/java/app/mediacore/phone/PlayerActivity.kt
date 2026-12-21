package app.mediacore.phone

import android.app.PictureInPictureParams
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Rational
import android.view.KeyEvent
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.annotation.OptIn
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.CaptionStyleCompat
import androidx.media3.ui.PlayerView
import androidx.media3.ui.SubtitleView
import app.mediacore.core.Api
import app.mediacore.core.authHeaderLines
import app.mediacore.core.itemTitles
import app.mediacore.core.langKey
import app.mediacore.core.Item
import app.mediacore.core.Offline
import app.mediacore.core.ThumbStore
import app.mediacore.player.CorePlayer
import app.mediacore.player.PlaybackSession
import app.mediacore.player.PlayerHelpers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import app.mediacore.core.PlaybackQueue
import androidx.lifecycle.withStarted
import kotlinx.coroutines.launch
import org.json.JSONObject
import java.util.Locale
import kotlin.math.abs

/**
 * Direct play with Core Player (our own Rust engine, player/): streams packets over core://
 * (or reads offline file:// copies directly) on hardware decoders, with in-flight DV P7->8.1,
 * server-side audio->PCM for unsupported codecs, instant prewarm, and live keyframe scrubbing.
 */
@OptIn(UnstableApi::class)
class PlayerActivity : ComponentActivity(), PlayerActions {
    private lateinit var player: CorePlayer
    private lateinit var view: PlayerView
    private val st = PlayerState()
    private lateinit var session: PlaybackSession
    private val queue get() = session.queue
    private val ui = Handler(Looper.getMainLooper())
    private val currentId get() = session.currentId
    private var released = false
    private var dismissedNext = "" // Back on the next-episode card: let the credits run
    private var nextLeftMs = 0L
    private var lastTick = 0L
    private var scrubbedLive = false
    private var lastLiveMs = -1L
    private val scope = MainScope()

    private val current get() = session.current

    private val report10s = object : Runnable {
        override fun run() {
            if (player.isPlaying) report(false)
            ui.postDelayed(this, 10_000)
        }
    }

    /** Keeps the clock, offers, next-episode prewarm and countdown current. Cheap when hidden. */
    private val tick = object : Runnable {
        override fun run() {
            refresh()
            ui.postDelayed(this, if (st.mode != Mode.Hidden || st.offer != null) 250 else 1000)
        }
    }

    private val autoHide = Runnable {
        if (st.mode == Mode.Full && player.isPlaying && st.sheet == null && st.scrub == null) st.mode = Mode.Hidden
    }

    private val commit = Runnable { commitScrub() }
    private val clearSkipped = Runnable { st.skipped = 0 }
    private var scrubResume = false
    private var scrubFrom = Mode.Hidden
    // Where the film was when a scrub began. Until the scrub lands, this (not the preview the
    // player shows) is what is saved and reported as watch progress.
    private var holdOrigin = 0L

    /** A finger is on the bar, or a live preview is showing that hasn't landed yet. */
    private val scrubbing get() = st.mode == Mode.Scrub || scrubbedLive

    // A cancelled scrub's way back to [holdOrigin], until the player's position shows it.
    private var landing: Long? = null

    /** Where the film really is: during a scrub, where it was when the scrub began. */
    private fun committedPosition(): Long {
        if (scrubbing) return holdOrigin
        val pos = player.currentPosition
        landing?.let { if (abs(pos - it) > 1500) return it }
        landing = null
        return pos
    }

    /** Whether the film is meant to play: during a scrub, whether it was playing before. */
    private fun committedPlaying(): Boolean = if (st.mode == Mode.Scrub) scrubResume else player.playWhenReady

    private fun refresh() {
        val rawPos = player.currentPosition
        val dur = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0
        if (dur != st.dur) st.dur = dur
        st.playing = player.isPlaying
        st.buffering = player.playbackState == Player.STATE_BUFFERING
        st.hasNext = player.hasNextMediaItem()
        if (st.firstFrame && st.error == null) session.warmNext(player, rawPos, dur)
        val o = offer()
        if (o?.kind == "next" && st.offer?.kind != "next") nextLeftMs = 10_000
        st.offer = o
        // Only push playhead updates into Compose when controls or an offer are visible (zero idle recompositions)
        if (st.mode != Mode.Hidden || st.pos == 0L || st.offer != null || st.skipped != 0) {
            st.pos = rawPos
            st.buffered = player.bufferedPosition
        }
        val now = System.currentTimeMillis()
        if (o?.kind == "next" && player.isPlaying && st.sheet == null) {
            nextLeftMs -= (now - lastTick).coerceIn(0, 1000)
            if (nextLeftMs <= 0) takeOffer()
        }
        st.countdown = if (st.offer?.kind == "next") ((nextLeftMs + 999) / 1000).toInt().coerceIn(0, 10) else 0
        lastTick = now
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

    override fun togglePlay() {
        if (st.scrub != null && st.mode != Mode.Scrub) commitScrub()
        if (player.playbackState == Player.STATE_ENDED) player.seekTo(0)
        if (player.playWhenReady) {
            player.pause()
            showFull() // paused: title, bar and menu stay up
        } else {
            player.play()
            if (st.mode == Mode.Full) poke()
        }
        st.playing = player.playWhenReady
    }

    /** A double tap, or one of the 10 s buttons. Taps add up and snap to a nearby keyframe via CorePlayer. */
    override fun skip(dir: Int) {
        if (st.dur <= 0) return
        val from = st.scrub ?: player.currentPosition
        val to = (from + dir * 10_000L).coerceIn(0, maxOf(0, st.dur - 1000))
        if (to == from || (to > from) != (dir > 0)) return
        st.scrub = to
        val seconds = ((kotlin.math.abs(to - from) + 500) / 1000).coerceAtLeast(1).toInt() * dir
        st.skipped = if (st.skipped * dir > 0) st.skipped + seconds else seconds
        ui.removeCallbacks(clearSkipped)
        ui.postDelayed(clearSkipped, 850)
        ui.removeCallbacks(commit)
        ui.removeCallbacks(autoHide)
        ui.postDelayed(commit, 300)
    }

    /** A finger moving through the film: live keyframe scrubbing on Core Player until the finger lifts. */
    override fun scrubStart() {
        if (st.mode == Mode.Scrub) return
        ui.removeCallbacks(commit)
        ui.removeCallbacks(autoHide)
        ui.removeCallbacks(clearSkipped)
        st.skipped = 0
        scrubFrom = Mode.Full
        scrubResume = player.playWhenReady
        // Taps waiting to land haven't moved the film yet; a live preview has.
        if (!scrubbedLive) holdOrigin = committedPosition()
        landing = null
        st.scrub = st.scrub ?: player.currentPosition
        player.playWhenReady = false
        st.mode = Mode.Scrub
        view.subtitleView?.visibility = android.view.View.INVISIBLE
        st.thumbs?.ensure(scrubbing = true)
        liveScrub(st.scrub)
    }

    override fun scrubMove(ms: Long) {
        val to = ms.coerceIn(0, maxOf(0, st.dur - 1000))
        st.scrub = to
        liveScrub(to)
    }

    override fun scrubEnd() {
        if (st.mode != Mode.Scrub) return
        // Land on the very picture the preview shows, when the strip knows its time.
        val store = st.thumbs
        val to = st.scrub
        if (store != null && to != null) {
            store.landing(to)?.let { st.scrub = it.coerceIn(0, maxOf(0, st.dur - 1000)) }
        }
        view.subtitleView?.visibility = android.view.View.VISIBLE
        st.mode = scrubFrom
        commitScrub()
        if (scrubResume) player.playWhenReady = true
        poke()
    }

    /** The drag was cut short (the gesture cancelled, the app sent to the background): back to where it began. */
    override fun scrubCancel() {
        if (!scrubbing) return
        ui.removeCallbacks(commit)
        view.subtitleView?.visibility = android.view.View.VISIBLE
        if (st.mode == Mode.Scrub) st.mode = scrubFrom
        st.scrub = null
        if (scrubbedLive) {
            // A live preview always lands: it holds the sound until it does.
            scrubbedLive = false
            lastLiveMs = -1L
            player.commitScrub(holdOrigin, exact = true)
            landing = holdOrigin
        }
        if (scrubResume) player.playWhenReady = true
        scrubResume = false
        refresh()
    }

    private fun liveScrub(ms: Long?) {
        if (ms == null) return
        // When scrub thumbnails are ready, keep the main video still while the preview box updates,
        // and let the server warm where the drag rests instead.
        if (st.thumbs?.covers(ms) == true) { player.scrubHint(ms); return }
        if (lastLiveMs >= 0L && abs(ms - lastLiveMs) < 500L) { player.scrubHint(ms); return } // still warm where it rests
        lastLiveMs = ms
        scrubbedLive = true
        player.scrubTo(ms)
    }

    private fun commitScrub() {
        ui.removeCallbacks(commit)
        val to = st.scrub ?: return
        st.scrub = null
        landing = null
        if (scrubbedLive) {
            scrubbedLive = false
            lastLiveMs = -1L
            player.commitScrub(to, exact = false)
        } else {
            val delta = to - player.currentPosition
            if (delta != 0L) player.skipBy(delta)
        }
        refresh()
        poke()
    }

    override fun next() {
        if (!player.hasNextMediaItem()) return
        report(false)
        player.seekToNextMediaItem()
        poke()
    }

    override fun takeOffer() {
        ui.removeCallbacks(commit)
        st.scrub = null
        scrubbedLive = false
        lastLiveMs = -1L
        when (st.offer?.kind) {
            "intro" -> current?.optJSONObject("intro")?.let { player.seekTo((it.optDouble("end") * 1000).toLong()) }
            "next" -> {
                session.complete()
                player.seekToNextMediaItem()
            }
        }
        st.offer = null
    }

    override fun openSheet(s: Sheet) {
        when (s) {
            Sheet.Audio, Sheet.Subtitles -> buildTrackOptions(player.currentTracks)
            Sheet.Episodes -> buildEpisodes()
        }
        st.sheet = s
        ui.removeCallbacks(autoHide)
    }

    override fun closeSheet() {
        st.sheet = null
        if (st.mode != Mode.Full) st.mode = Mode.Full
        poke()
    }

    override fun toggleZoom() {
        st.zoomed = !st.zoomed
        view.resizeMode = if (st.zoomed) AspectRatioFrameLayout.RESIZE_MODE_ZOOM else AspectRatioFrameLayout.RESIZE_MODE_FIT
        poke()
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

    private fun showFull() {
        st.mode = Mode.Full
        refresh()
        poke()
    }

    /** Restarts the auto-hide countdown (only while playing; paused stays up). */
    private fun poke() {
        ui.removeCallbacks(autoHide)
        if (player.playWhenReady) ui.postDelayed(autoHide, 3000)
    }

    /** The queue as a list to jump around in (episodes of the show). */
    private fun buildEpisodes() {
        st.episodes = session.episodes { index, changed ->
            st.sheet = null
            if (changed) {
                report(false)
                player.seekTo(index, 0)
            }
            st.mode = Mode.Hidden
        }
    }

    private fun loadThumbs(j: JSONObject?) {
        if (j != null) st.thumbs?.load(j.optString("id"), j.optInt("thumbs"), eager = !Api.away, partial = j.optBoolean("thumbs_partial"))
    }

    // ---------- lifecycle ----------

    private fun hideSystemBars() {
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    private fun videoAspectRatio(): Rational {
        val sz = player.videoSize
        if (sz.width <= 0 || sz.height <= 0) return Rational(16, 9)
        val w = (sz.width * sz.pixelWidthHeightRatio).toInt().coerceAtLeast(1)
        val h = sz.height
        val r = w.toDouble() / h.toDouble()
        // Android PiP requires ratio between 1:2.39 and 2.39:1
        return when {
            r > 2.35 -> Rational(235, 100)
            r < 0.43 -> Rational(43, 100)
            else -> Rational(w, h)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        // the window's colour mode follows the title (applyColorMode), once the queue is known
        WindowCompat.setDecorFitsSystemWindows(window, false)
        hideSystemBars()

        Api.init(this)
        session = PlaybackSession(this, savedInstanceState)
        Offline.init(this)
        scope.launch {
            val result = session.prepare()
            lifecycle.withStarted { session.start(result, ::initializePlayer) }
        }
    }

    private var stopped = false

    private fun rememberPlayback() {
        if (!::player.isInitialized || released) return
        session.remember(player, committedPosition(), committedPlaying())
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        // After onStop (Android 9 and later) what onStop remembered stands.
        if (!stopped) rememberPlayback()
        session.save(outState)
    }

    /**
     * HDR window mode only for an HDR title (HDR10, HLG, Dolby Vision) on a screen that shows HDR: there it gets the
     * panel's full HDR brightness instead of being squeezed into the SDR range. An SDR title keeps the ordinary mode,
     * which spares the panel's HDR brightness and battery.
     */
    private fun applyColorMode(j: JSONObject?) {
        val hdr = j?.optJSONObject("info")?.optString("hdr").orEmpty()
        val wanted = if (hdr.isNotEmpty() && !hdr.equals("SDR", ignoreCase = true) && resources.configuration.isScreenHdr) {
            ActivityInfo.COLOR_MODE_HDR
        } else {
            ActivityInfo.COLOR_MODE_DEFAULT
        }
        if (window.colorMode != wanted) window.colorMode = wanted
    }

    private fun initializePlayer(index: Int, startPos: Long, items: List<MediaItem>) {
        st.thumbs = ThumbStore(this, scope)
        player = newPlayer()
        buildViews()
        applyColorMode(queue[index])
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
                    st.offer?.kind == "next" -> { dismissedNext = currentId; st.offer = null }
                    else -> finish()
                }
            }
        })
    }

    private fun newPlayer(): CorePlayer {
        val c = CorePlayer(this) { uri -> authHeaderLines(uri) }
        c.onDiagnostics = { report -> Api.diag("phone", BuildConfig.VERSION_NAME, report) }
        c.addListener(listener)
        return c
    }

    private fun start(index: Int, pos: Long, items: List<MediaItem>) {
        applyLanguagePrefs(queue[index])
        player.setMediaItems(items, index, pos)
        player.prepare()
        player.playWhenReady = session.playing
    }

    // ---------- per-show audio/subtitle language memory ----------

    private val langPrefs by lazy { getSharedPreferences("languages", MODE_PRIVATE) }

    private fun applyLanguagePrefs(j: JSONObject) {
        player.trackSelectionParameters = PlayerHelpers.languageParams(this, langKey(j), player.trackSelectionParameters)
    }

    // ---------- the audio & subtitles menu ----------

    private fun buildTrackOptions(tracks: Tracks) {
        val menu = session.tracks(tracks, ::textDetail, ::pickAudio, ::pickText)
        st.audio = menu.audio
        st.text = menu.text
        st.subsActive = menu.subsActive
    }

    private fun pickAudio(g: Tracks.Group, i: Int) =
        PlayerHelpers.pickAudio(player, langPrefs, current?.let(::langKey), g, i)

    private fun pickText(g: Tracks.Group?, i: Int) =
        PlayerHelpers.pickText(player, langPrefs, current?.let(::langKey), g, i)

    private fun textDetail(f: Format): String {
        val label = Api.cleanTrackLabel(f.label)
        val lang = f.language?.takeIf { it.isNotEmpty() && it != "und" }
            ?.let { Locale.forLanguageTag(it).getDisplayLanguage(Locale.getDefault()) }
            .orEmpty()
        val extra = label.takeIf {
            it.isNotEmpty() &&
                !it.equals(lang, ignoreCase = true) &&
                !it.contains("forced", ignoreCase = true) &&
                !it.contains("commentary", ignoreCase = true) &&
                !Regex("""(?i)\b(sdh|cc|hi)\b""").containsMatchIn(it)
        }
        return listOfNotNull(
            extra,
            "Forced".takeIf { f.selectionFlags and C.SELECTION_FLAG_FORCED != 0 || label.contains("forced", ignoreCase = true) },
            "SDH".takeIf { f.roleFlags and C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND != 0 || Regex("""(?i)\b(sdh|cc|hi)\b""").containsMatchIn(label) },
            "Commentary".takeIf { label.contains("commentary", ignoreCase = true) },
        ).joinToString(" · ")
    }

    private fun showTitle(j: JSONObject) {
        val (t, s) = itemTitles(j)
        st.title = t
        st.sub = s
        val m = j.optJSONObject("meta")
        st.cover = Api.img(m?.optString("backdrop")?.ifEmpty { null }, "w1280")
            ?: Api.img(m?.optString("still")?.ifEmpty { null }, "w780")
    }

    private val listener = object : Player.Listener {
        override fun onMediaItemTransition(item: MediaItem?, reason: Int) {
            val changed = session.transition(item, reason)
            session.dropWarmNext(keep = item?.localConfiguration?.uri?.toString())
            current?.let { showTitle(it); loadThumbs(it) }
            buildEpisodes()
            if (changed) {
                applyColorMode(current)
                st.firstFrame = false
                st.resolution = null
                scrubbedLive = false
                lastLiveMs = -1L
                landing = null
                ui.removeCallbacks(commit)
                st.scrub = null
                st.mode = Mode.Hidden
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon().clearOverrides().build()
            }
            refresh()
        }

        override fun onVideoSizeChanged(videoSize: androidx.media3.common.VideoSize) {
            st.resolution = qualityClass(videoSize.width, videoSize.height)
        }

        override fun onRenderedFirstFrame() {
            onVideoSizeChanged(player.videoSize)
            st.firstFrame = true
            poke()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            st.playing = isPlaying
            if (!isPlaying && player.playbackState == Player.STATE_READY) report(false)
            if (isPlaying && st.mode == Mode.Full) poke()
        }

        override fun onPlaybackStateChanged(state: Int) {
            refresh()
            if (state == Player.STATE_ENDED) {
                session.complete()
                finish()
            }
        }

        override fun onTracksChanged(tracks: Tracks) {
            var anyText = false
            for (g in tracks.groups) {
                if (g.type == C.TRACK_TYPE_TEXT) {
                    for (i in 0 until g.length) if (g.isTrackSelected(i)) anyText = true
                }
            }
            st.subsActive = anyText
            if (st.sheet == Sheet.Audio || st.sheet == Sheet.Subtitles) buildTrackOptions(tracks)
            if (!tracks.isTypeSupported(C.TRACK_TYPE_VIDEO)) st.firstFrame = true
        }

        override fun onPlayerError(error: PlaybackException) {
            report(false)
            val decoder = PlayerHelpers.isDecoderError(error.errorCode)
            val network = PlayerHelpers.isNetworkError(error.errorCode)
            val hint = when {
                decoder -> "This phone can't decode this video."
                network -> "Lost the connection to ${Api.name}. Check that you're on the home Wi-Fi."
                else -> "Something went wrong while playing."
            }
            scrubbedLive = false
            lastLiveMs = -1L
            ui.removeCallbacks(commit)
            st.scrub = null
            st.mode = Mode.Hidden
            st.sheet = null
            st.error = PlayError("Can't play this", hint, "${error.errorCodeName}  ${error.cause?.message ?: error.message ?: ""}".trim())
        }
    }

    /** Leaving can come before there is a player: the queue still loading, or an offline copy that is gone. */
    private fun report(ended: Boolean) {
        if (released || !::player.isInitialized) return
        session.report(committedPosition(), player.duration, ended)
    }

    // ---------- headset buttons ----------

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (!::player.isInitialized || released) return super.dispatchKeyEvent(event)
        val down = event.action == KeyEvent.ACTION_DOWN
        val first = down && event.repeatCount == 0
        when (event.keyCode) {
            KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_HEADSETHOOK -> { if (first) togglePlay(); return true }
            KeyEvent.KEYCODE_MEDIA_PLAY -> { if (first && !player.playWhenReady) togglePlay(); return true }
            KeyEvent.KEYCODE_MEDIA_PAUSE -> { if (first && player.playWhenReady) togglePlay(); return true }
            KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> { if (down) skip(1); return true }
            KeyEvent.KEYCODE_MEDIA_REWIND -> { if (down) skip(-1); return true }
            KeyEvent.KEYCODE_MEDIA_NEXT -> { if (first) next(); return true }
        }
        return super.dispatchKeyEvent(event)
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
                setStyle(
                    CaptionStyleCompat(
                        Color.WHITE, Color.TRANSPARENT, Color.TRANSPARENT,
                        CaptionStyleCompat.EDGE_TYPE_DROP_SHADOW, 0xE6000000.toInt(), Typeface.create("sans-serif-medium", Typeface.NORMAL),
                    ),
                )
                setFractionalTextSize(SubtitleView.DEFAULT_TEXT_SIZE_FRACTION * 1.02f)
                setBottomPaddingFraction(0.09f)
            }
        }
        root.addView(view, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))

        val overlay = ComposeView(this).apply {
            setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnViewTreeLifecycleDestroyed)
            setContent {
                AppTheme {
                    PlayerOverlay(st, this@PlayerActivity, onChrome = { up ->
                        view.subtitleView?.let { sv -> sv.animate().translationY(if (up) -0.2f * sv.height else 0f).setDuration(Motion.FadeInMs.toLong()).start() }
                    })
                }
            }
        }
        root.addView(overlay, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        setContentView(root)
    }

    override fun onResume() {
        super.onResume()
        if (!st.inPip) hideSystemBars()
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        if (!released && ::player.isInitialized && player.isPlaying && st.error == null) {
            runCatching {
                enterPictureInPictureMode(
                    PictureInPictureParams.Builder()
                        .setAspectRatio(videoAspectRatio())
                        .build(),
                )
            }
        }
    }

    override fun onStart() {
        super.onStart()
        stopped = false
        if (!released && ::player.isInitialized) {
            ui.removeCallbacks(tick)
            ui.removeCallbacks(report10s)
            ui.post(tick)
            ui.postDelayed(report10s, 10_000)
        }
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        st.inPip = isInPictureInPictureMode
        if (isInPictureInPictureMode) {
            st.mode = Mode.Hidden
            st.sheet = null
            if (::view.isInitialized) {
                view.subtitleView?.animate()?.cancel()
                view.subtitleView?.translationY = 0f
            }
        } else {
            if (!lifecycle.currentState.isAtLeast(androidx.lifecycle.Lifecycle.State.STARTED)) {
                finish()
                return
            }
            hideSystemBars()
        }
    }

    override fun onPause() {
        super.onPause()
        report(false)
    }

    override fun onStop() {
        super.onStop()
        report(false)
        if (isFinishing) {
            release()
            return
        }
        if (released || !::player.isInitialized) return
        // Sent away (or recreated) mid-scrub: it never landed, so the film goes back to where it was.
        scrubCancel()
        if (!isChangingConfigurations) {
            ui.removeCallbacks(tick)
            ui.removeCallbacks(report10s)
            ui.removeCallbacks(autoHide)
            ui.removeCallbacks(commit)
            if (player.playWhenReady) {
                player.pause()
            }
            if (!st.inPip) showFull()
        }
        rememberPlayback()
        stopped = true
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
        session.dropWarmNext()
        st.thumbs?.release()
        scope.cancel()
        ui.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        player.release()
    }

    companion object {
        suspend fun prewarm(ctx: Context, item: Item, fromStart: Boolean = false) =
            PlaybackSession.prewarm(ctx, item, fromStart)

        suspend fun play(ctx: Context, queue: List<Item>, index: Int, fromStart: Boolean = false) {
            if (index !in queue.indices) return
            val intent = Intent(ctx, PlayerActivity::class.java)
            PlaybackSession.launch(ctx, intent, queue, index, fromStart)
        }
    }
}
