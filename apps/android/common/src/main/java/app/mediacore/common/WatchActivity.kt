package app.mediacore.common

import android.graphics.Color
import android.graphics.Typeface
import android.media.AudioManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.annotation.OptIn
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.withStarted
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.CaptionStyleCompat
import androidx.media3.ui.PlayerView
import androidx.media3.ui.SubtitleView
import app.mediacore.player.CorePlayer
import app.mediacore.player.HeadStart
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import org.json.JSONObject
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * Watching a film or a show, on the TV and on the phone: the queue, playing and skipping, looking for a place,
 * the next episode, telling the server where you are, and what happens when something breaks. Each app's own
 * PlayerActivity adds only its look and its way of being controlled: a remote, or fingers.
 *
 * Core Player (player/) does the playing. If it can't play a film, the error says so: there is no other behind it.
 */
@OptIn(UnstableApi::class)
abstract class WatchActivity<S : Any>(
    /** "TV" or "phone". */
    private val device: String,
    private val appVersion: String,
    /** How long the controls stay up by themselves. */
    private val controlsStayMs: Long,
    /** How long after the last tap a skip lands. */
    private val skipWaitMs: Long,
) : ComponentActivity(), WatchActions<S> {
    protected abstract val st: WatchState<S>

    /** Lays the app's own controls over the film, which is in [root] already. */
    protected abstract fun buildScreen(root: FrameLayout)
    protected abstract fun back()

    protected lateinit var player: CorePlayer
        private set
    private lateinit var waiting: Waiting
    protected lateinit var film: PlayerView
        private set
    protected var released = false
        private set
    /** There is a player, and it hasn't been let go. */
    protected val watching get() = ::player.isInitialized && !released

    protected val ui = Handler(Looper.getMainLooper())
    protected val scope = MainScope()
    protected val queue = mutableListOf<JSONObject>()
    protected val localIds = mutableSetOf<String>() // playing a downloaded copy
    protected var currentId = ""
        private set
    protected val current get() = queue.firstOrNull { it.optString("id") == currentId }

    // ---------- opening ----------

    private lateinit var reports: PlaybackReports
    private var resumeIndex = 0
    private var resumePosition = 0L
    private var resumePlaying = true

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        volumeControlStream = AudioManager.STREAM_MUSIC
        WindowCompat.setDecorFitsSystemWindows(window, false)
        hideSystemBars()

        Api.init(this)
        val viewer = Api.viewer()
        reports = PlaybackReports(Viewer(
            intent.getStringExtra("serverScope") ?: viewer.server,
            intent.getStringExtra("viewer") ?: viewer.profile,
        ))
        resumeIndex = savedInstanceState?.getInt("index") ?: intent.getIntExtra("index", 0)
        resumePosition = savedInstanceState?.getLong("pos") ?: intent.getLongExtra("pos", 0L)
        resumePlaying = savedInstanceState?.getBoolean("playing", true) ?: true
        scope.launch {
            val result = PlaybackQueue.prepare(this@WatchActivity, intent, Opening::itemFor)
            // Only a film that streams needs the port: a downloaded one mustn't wait for a server that's away.
            if (Opening.lacksPort(result.getOrNull()?.items?.getOrNull(resumeIndex))) Api.learnPlayPort()
            lifecycle.withStarted {
                if (isFinishing) return@withStarted
                val prepared = result.getOrNull()
                if (prepared == null || resumeIndex !in prepared.entries.indices) {
                    val why = if (result.exceptionOrNull() is MissingDownload) "Offline copy unavailable. Download it again."
                        else "Reopen this title to play it."
                    Toast.makeText(this@WatchActivity, why, Toast.LENGTH_LONG).show()
                    finish()
                } else {
                    queue.addAll(prepared.entries)
                    localIds.addAll(prepared.localIds)
                    val items = prepared.items.map(Opening::withPort).toMutableList()
                    savedInstanceState?.let { restore(it, resumeIndex, items) }
                    open(items)
                }
            }
        }
    }

    /** The app comes back after Android threw it away: put back what [onSaveInstanceState] kept. */
    protected open fun restore(saved: Bundle, index: Int, items: MutableList<MediaItem>) {}

    private fun open(items: List<MediaItem>) {
        st.thumbs = ThumbStore(this, scope)
        player = CorePlayer(this, Opening::authLines)
        player.onDiagnostics = { report -> Api.diag(device.lowercase(), appVersion, report) }
        player.uiTelemetryEnabled = true
        waiting = Waiting(player, st)
        player.addListener(listener)
        val root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        film = filmView()
        root.addView(film, FILL)
        buildScreen(root)
        setContentView(root)

        val title = queue[resumeIndex]
        currentId = title.optString("id")
        titleChanged(title)
        player.trackSelectionParameters = Languages.apply(this, title, player.trackSelectionParameters)
        player.setMediaItems(items, resumeIndex, resumePosition)
        player.prepare()
        player.playWhenReady = resumePlaying
        keepUp()

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = back()
        })
    }

    private fun filmView() = PlayerView(this).apply {
        player = this@WatchActivity.player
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
            setFractionalTextSize(SubtitleView.DEFAULT_TEXT_SIZE_FRACTION * 1.02f)
        }
    }

    protected open fun subtitleFace(): Typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)

    protected fun subtitleSize(scale: Float) {
        film.subtitleView?.setFractionalTextSize(SubtitleView.DEFAULT_TEXT_SIZE_FRACTION * scale)
    }

    /** A layer of Compose to put over the film. */
    protected fun overlay(content: @Composable () -> Unit) = ComposeView(this).apply {
        setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnViewTreeLifecycleDestroyed)
        setContent(content)
    }

    protected fun hideSystemBars() {
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    // ---------- keeping the screen current ----------

    private var lastRefresh = 0L

    private val tick = object : Runnable {
        override fun run() {
            refresh()
            ui.postDelayed(this, if (busy()) 250 else 1000)
        }
    }

    private val report10s = object : Runnable {
        override fun run() {
            if (player.isPlaying) report()
            ui.postDelayed(this, 10_000)
        }
    }

    /** Starts the clock and the reports to the server. */
    protected fun keepUp() {
        rest()
        ui.post(tick)
        ui.postDelayed(report10s, 10_000)
    }

    /** Stops both, while nobody can see the film. */
    protected fun rest() {
        ui.removeCallbacks(tick)
        ui.removeCallbacks(report10s)
        ui.removeCallbacks(autoHide)
    }

    /** Something on screen moves: look four times a second instead of once. */
    private fun busy() =
        st.mode != Mode.Hidden || st.offer != null || st.buffering || waiting.busy(SystemClock.elapsedRealtime())

    protected open fun refresh() {
        val now = SystemClock.elapsedRealtime()
        val dur = duration()
        val pos = position()
        if (dur != st.dur) st.dur = dur
        st.playing = player.playWhenReady
        st.hasNext = player.hasNextMediaItem()
        st.buffering = waiting.look(now, retrying)
        st.outage = if (st.mode == Mode.Full) player.outageNote(player.currentPosition) else null
        // with nothing on screen that shows it, the clock isn't written: Compose stays idle over the film
        if (st.mode != Mode.Hidden || st.skipped != 0 || st.pos == 0L) {
            st.pos = pos
            st.buffered = player.bufferedPosition
        }

        val o = offer(dur)
        if (o?.next == true && st.offer?.next != true) nextLeftMs = NEXT_COUNTDOWN_MS
        st.offer = o
        if (o?.next == true && player.isPlaying && offerSeen()) {
            nextLeftMs -= (now - lastRefresh).coerceIn(0, 1000)
            if (nextLeftMs <= 0) takeOffer()
        }
        st.nextLeft = if (st.offer?.next == true) nextLeftMs.coerceAtLeast(0) else 0
        lastRefresh = now
        warmNext(dur)

        // five good seconds: a connection lost from here on gets its retries again
        if (!player.isPlaying) playingSince = 0L
        else if (playingSince == 0L) playingSince = now
        else if (now - playingSince > 5_000L) retries = 0
    }

    override fun loadingVisible(visible: Boolean, hasNote: Boolean) {
        if (watching) waiting.shown(visible, hasNote, SystemClock.elapsedRealtime())
    }

    protected fun duration(): Long = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0

    /** [ms], kept inside the film. */
    protected fun inFilm(ms: Long) = ms.coerceIn(0, maxOf(0, st.dur - 1000))

    // ---------- where the film is ----------

    /** Where the film was when the skip or scrub under way began. */
    protected var origin = 0L
        private set
    private var scrubbedLive = false // the film itself shows the place looked for; it holds its sound until it lands
    private var lastLiveMs = -1L
    private var modeBefore = Mode.Hidden
    private var playAfter = false

    private class Jump(val to: Long, val exact: Boolean, val at: Long)
    private var jump: Jump? = null // on its way there: the player may still say the old place for a moment

    /** Where you are: while looking for a place, where you were before; after a jump, where it goes. */
    protected fun position(): Long {
        if (st.mode == Mode.Scrub || scrubbedLive) return origin
        val pos = player.currentPosition
        jump?.let {
            if (abs(pos - it.to) > 2_000L && (it.exact || SystemClock.elapsedRealtime() - it.at < 2_000L)) return it.to
        }
        jump = null
        return pos
    }

    /** The film is about to jump to [to]. */
    private fun moving(to: Long, exact: Boolean) {
        val now = SystemClock.elapsedRealtime()
        jump = Jump(to, exact, now)
        waiting.moved(to, now)
        st.pos = to
    }

    /**
     * Lands on the keyframe there: the picture comes at once. [exact] decodes forward to the very frame, to put
     * back what was on screen.
     */
    protected fun goTo(to: Long, exact: Boolean = false) {
        moving(to, exact)
        if (scrubbedLive || exact) {
            scrubbedLive = false
            lastLiveMs = -1L
            player.commitScrub(to, exact)
        } else {
            player.seekTo(to)
        }
    }

    // ---------- skipping ----------

    private val clearSkipped = Runnable { st.skipped = 0 }
    private val landLater = Runnable { landSkip() }

    /** 10 s that way. Taps add up at once on screen, and the film moves once, when they stop. */
    protected fun addSkip(dir: Int) {
        if (st.scrub == null) origin = position()
        val from = st.scrub ?: player.currentPosition
        val to = inFilm(from + dir * 10_000L)
        if ((to - from) * dir <= 0) return
        st.scrub = to
        val seconds = ((to - from) / 1000f).roundToInt().takeIf { it != 0 } ?: dir // less near the film's ends
        st.skipped = if (st.skipped * dir > 0) st.skipped + seconds else seconds // turned back: count afresh
        for (r in listOf(landLater, clearSkipped, autoHide)) ui.removeCallbacks(r)
        ui.postDelayed(landLater, skipWaitMs)
        ui.postDelayed(clearSkipped, skipWaitMs + 550)
    }

    /** The taps have stopped: one move to where they add up. Core Player finds a keyframe near it, or its memory of it. */
    protected open fun landSkip() {
        ui.removeCallbacks(landLater)
        val to = st.scrub ?: return
        st.scrub = null
        val by = to - player.currentPosition
        if (by != 0L) {
            moving(to, exact = false)
            player.skipBy(by)
        }
        refresh()
        poke()
    }

    /** Taps that haven't landed yet don't. */
    protected open fun dropSkip() {
        ui.removeCallbacks(landLater)
        st.scrub = null
    }

    // ---------- looking for a place (scrubbing) ----------

    /** The film holds still while you look. [sameMove]: it began with a tap that has landed, so Back goes to before that. */
    protected fun beginScrub(sameMove: Boolean = false) {
        for (r in listOf(landLater, clearSkipped, autoHide)) ui.removeCallbacks(r)
        st.skipped = 0
        if (!sameMove && st.scrub == null) origin = position()
        jump = null
        modeBefore = st.mode
        playAfter = player.playWhenReady
        val from = st.scrub ?: player.currentPosition
        st.mode = Mode.Scrub
        player.playWhenReady = false
        film.subtitleView?.visibility = View.INVISIBLE
        st.thumbs?.ensure(scrubbing = true)
        scrubTo(from)
    }

    /**
     * Shows the place at [ms]: its scrub picture, or where there is none, the film's own keyframe, asked for once
     * per half second of film at most. Where the search rests, the server gets the film ready.
     */
    protected fun scrubTo(ms: Long) {
        val to = inFilm(ms)
        st.scrub = to
        if (st.thumbs?.covers(to) == true || lastLiveMs >= 0L && abs(to - lastLiveMs) < 500L) {
            player.scrubHint(to)
            return
        }
        lastLiveMs = to
        scrubbedLive = true
        player.scrubTo(to)
    }

    /** Lands on the very picture shown, when its time is known. */
    protected fun landScrub(mode: Mode = modeBefore, play: Boolean = playAfter) {
        val at = st.scrub ?: return
        endScrub(mode)
        goTo(st.thumbs?.landing(at)?.let(::inFilm) ?: at)
        if (play) player.playWhenReady = true
        refresh()
        poke()
    }

    /** As if nothing happened. [moved]: the film isn't where the search began. */
    protected fun cancelScrub(moved: Boolean = false) {
        endScrub(modeBefore)
        // a search shown on the film itself always lands: it holds the sound until it does
        if (moved || scrubbedLive || abs(player.currentPosition - origin) > 1_500L) goTo(origin, exact = true)
        if (playAfter) player.playWhenReady = true
        refresh()
        poke()
    }

    private fun endScrub(mode: Mode) {
        film.subtitleView?.visibility = View.VISIBLE
        st.mode = mode
        st.scrub = null
    }

    /** Another title, or an error: whatever was being skipped or looked for is gone. */
    protected open fun dropMoves() {
        dropSkip()
        endScrub(Mode.Hidden)
        scrubbedLive = false
        lastLiveMs = -1L
        jump = null
    }

    // ---------- the controls ----------

    private val autoHide = Runnable {
        if (st.mode == Mode.Full && player.isPlaying && st.sheet == null && st.scrub == null) st.mode = Mode.Hidden
    }

    /** Restarts the controls' countdown (only while playing; paused, they stay up). */
    protected fun poke() {
        ui.removeCallbacks(autoHide)
        if (player.playWhenReady) ui.postDelayed(autoHide, controlsStayMs)
    }

    protected fun showFull() {
        st.mode = Mode.Full
        refresh()
        poke()
    }

    override fun togglePlay() {
        if (st.mode != Mode.Scrub) landSkip()
        if (player.playbackState == Player.STATE_ENDED) goTo(0)
        if (player.playWhenReady) {
            player.pause()
            showFull()
        } else {
            player.play()
            resumed()
        }
        st.playing = player.playWhenReady
    }

    /** Playing again, by the button. */
    protected open fun resumed() = poke()

    override fun openSheet(s: S) {
        st.sheet = s
        ui.removeCallbacks(autoHide)
    }

    override fun closeSheet() {
        st.sheet = null
        st.mode = Mode.Full
        poke()
    }

    override fun retry() {
        st.error = null
        if (Opening.lacksPort(player.currentMediaItem)) {
            scope.launch { reopenWithPort() }
            return
        }
        player.prepare()
        player.play()
    }

    /** Trying again the same address can't help when it lacks the port: asks for it and opens anew. */
    private suspend fun reopenWithPort() {
        Api.learnPlayPort()
        if (!watching) return
        val items = List(player.mediaItemCount) { Opening.withPort(player.getMediaItemAt(it)) }
        player.setMediaItems(items, player.currentMediaItemIndex, player.currentPosition)
        player.prepare()
        player.play()
    }

    override fun close() = finish()

    /** Play, pause and next on a headset or a remote do the same whatever is on screen. */
    protected fun mediaKey(event: KeyEvent): Boolean {
        val first = event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0
        when (event.keyCode) {
            KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_HEADSETHOOK -> if (first) togglePlay()
            KeyEvent.KEYCODE_MEDIA_PLAY -> if (first && !player.playWhenReady) togglePlay()
            KeyEvent.KEYCODE_MEDIA_PAUSE -> if (first && player.playWhenReady) togglePlay()
            KeyEvent.KEYCODE_MEDIA_NEXT -> if (first) next()
            else -> return false
        }
        return true
    }

    // ---------- offers: skip the intro, the next episode ----------

    private var nextLeftMs = 0L
    private var dismissedNext = "" // Back on the next-episode card: let the credits run
    private var warmedNext: String? = null // the next episode's address, made ready near the end

    /** Skip Intro inside the intro; the next-episode card in the credits, or the last 40 s of an episode. */
    private fun offer(durMs: Long): Offer? {
        val j = current ?: return null
        val pos = player.currentPosition / 1000.0
        val dur = durMs / 1000.0
        val intro = j.optJSONObject("intro")
        if (intro != null && pos >= intro.optDouble("start") && pos < intro.optDouble("end") - 2) return Offer(next = false, "Skip intro")

        val creditsAt = j.optJSONObject("credits")?.optDouble("start") ?: if (dur > 0) dur - 40 else return null
        if (!nextIsEpisode() || dismissedNext == currentId || pos < creditsAt || dur - pos <= 3) return null
        val n = queue.getOrNull(player.nextMediaItemIndex) ?: return null
        return Offer(next = true, n.optString("title"), "Season ${n.optInt("season")}, Episode ${n.optInt("episode")}", still(n, "w300"))
    }

    private fun nextIsEpisode() = player.hasNextMediaItem() && current?.optString("type") == "episode"

    /** The countdown to the next episode runs only while you can see it. */
    protected open fun offerSeen() = st.sheet == null

    override fun takeOffer() {
        val o = st.offer ?: return
        dropSkip()
        if (o.next) {
            send(currentId, 0, 0, ended = true)
            finishedCurrent = true
            player.seekToNextMediaItem()
        } else {
            current?.optJSONObject("intro")?.let { goTo((it.optDouble("end") * 1000).toLong()) }
        }
        st.offer = null
    }

    /** Watch the credits: no next episode by itself. */
    open fun dismissOffer() {
        if (st.offer?.next == true) dismissedNext = currentId
        st.offer = null
    }

    override fun next() {
        if (!player.hasNextMediaItem()) return
        report()
        player.seekToNextMediaItem()
        poke()
    }

    /**
     * In an episode's last minute, the next one is made ready in the background (connected, opened, its first
     * seconds loaded), so Next or the countdown brings its picture up at once: the player takes that session over.
     * Moving back out of the last stretch lets it go, as does leaving the player.
     */
    private fun warmNext(dur: Long) {
        if (dur <= 0 || !st.firstFrame || st.error != null) return
        val left = dur - player.currentPosition
        if (warmedNext != null) {
            if (left > NEXT_WARM_MS + 30_000L) dropWarmed()
        } else if (left <= NEXT_WARM_MS && nextIsEpisode()) {
            // the very item the player will open next, with the same language choices, so it finds this session
            warmedNext = Opening.warm(this, player.getMediaItemAt(player.nextMediaItemIndex), 0, player.trackSelectionParameters)
        }
    }

    /** Lets the next episode's session go, unless [keep] is the address now playing (the player took it over). */
    private fun dropWarmed(keep: String? = null) {
        warmedNext?.let { if (it != keep) HeadStart.cancel(it) }
        warmedNext = null
    }

    // ---------- the title on screen ----------

    /** The film or episode playing is now [j]. */
    protected open fun titleChanged(j: JSONObject) {
        val (title, sub) = Opening.titles(j)
        st.title = title
        st.sub = sub
        st.cover = Api.img(j.optJSONObject("meta")?.optString("backdrop"), "w1280") ?: still(j, "w780")
        waiting.reset()
        st.thumbs?.load(j.optString("id"), j.optInt("thumbs"), eager = !Api.away, partial = j.optBoolean("thumbs_partial"))
        buildEpisodes()
    }

    private fun still(j: JSONObject, size: String) = Api.img(j.optJSONObject("meta")?.optString("still"), size)

    /** The queue as a list to jump around in (episodes of the show). */
    private fun buildEpisodes() {
        st.episodes = if (queue.size < 2) emptyList() else queue.mapIndexed { i, j ->
            val dur = j.optJSONObject("info")?.optDouble("dur", 0.0) ?: 0.0
            val playing = j.optString("id") == currentId
            TrackOption(
                "${j.optInt("episode")}. ${j.optString("title")}",
                if (dur > 0) mins((dur * 1000).toLong()) else "",
                playing,
                still(j, "w500"),
            ) {
                st.sheet = null
                if (!playing) {
                    report()
                    player.seekTo(i, 0)
                }
                st.mode = Mode.Hidden
            }
        }
    }

    // ---------- what the player says ----------

    private var retries = 0
    private var playingSince = 0L
    /** The connection was lost, and the player is about to try again by itself. */
    private var retrying = false
    private val retryLater = Runnable { if (watching && st.error == null) player.prepare() }

    private val listener = object : Player.Listener {
        override fun onMediaItemTransition(item: MediaItem?, reason: Int) {
            if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO && currentId.isNotEmpty()) {
                send(currentId, 0, 0, ended = true) // the previous episode played to the end
            }
            finishedCurrent = false
            val id = item?.mediaId.orEmpty()
            if (id != currentId) {
                currentId = id
                dropWarmed(keep = item?.localConfiguration?.uri?.toString())
                ui.removeCallbacks(retryLater)
                retrying = false
                retries = 0
                dropMoves()
                st.firstFrame = false
                current?.let(::titleChanged)
                // a track picked for one episode doesn't exist in the next; the language preference carries over
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon().clearOverrides().build()
            }
            refresh()
        }

        override fun onRenderedFirstFrame() {
            st.firstFrame = true
            poke()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            st.playing = player.playWhenReady
            if (!isPlaying && player.playbackState == Player.STATE_READY) report() // paused
            if (isPlaying) poke()
        }

        override fun onPlaybackStateChanged(state: Int) {
            if (state == Player.STATE_READY) retrying = false
            refresh()
            if (state == Player.STATE_ENDED) {
                finishedCurrent = true
                send(currentId, 0, 0, ended = true)
                finish()
            }
        }

        override fun onTracksChanged(tracks: Tracks) {
            st.audio = Languages.audio(this@WatchActivity, player) { current }
            st.text = Languages.subtitles(this@WatchActivity, player) { current }
            if (!tracks.isTypeSupported(C.TRACK_TYPE_VIDEO)) st.firstFrame = true // sound only: no frame will come
        }

        override fun onPlayerError(error: PlaybackException) {
            val trouble = troubleOf(error, device)
            ui.removeCallbacks(retryLater)
            retrying = trouble.network && retries < 2
            if (retrying) {
                retries++
                st.buffering = true
                ui.postDelayed(retryLater, retries * 1200L)
                return
            }
            report()
            dropMoves()
            st.sheet = null
            st.error = PlayError("Can't play this", trouble.says, "${error.errorCodeName}  ${error.message.orEmpty()}".trim())
        }
    }

    // ---------- telling the server where you are ----------

    private var finishedCurrent = false

    protected fun report() {
        if (watching && currentId.isNotEmpty() && !finishedCurrent) send(currentId, position(), duration(), ended = false)
    }

    private fun send(id: String, pos: Long, dur: Long, ended: Boolean) {
        Offline.report(reports.owner, reports.next(id, pos, dur, ended), id in localIds)
    }

    // ---------- leaving ----------

    /** Keeps the place, for when Android brings this screen back. */
    protected fun rememberPlace() {
        if (!watching) return
        resumeIndex = player.currentMediaItemIndex
        resumePosition = position().coerceAtLeast(0L)
        resumePlaying = if (st.mode == Mode.Scrub) playAfter else player.playWhenReady
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        rememberPlace()
        outState.putInt("index", resumeIndex)
        outState.putLong("pos", resumePosition)
        outState.putBoolean("playing", resumePlaying)
    }

    override fun onPause() {
        super.onPause()
        report() // before the screen underneath wakes and asks: onStop only comes after that
    }

    override fun onDestroy() {
        super.onDestroy()
        release()
        scope.cancel()
        if (isFinishing) PlaybackQueue.discard(this, intent)
    }

    protected open fun release() {
        if (!watching) return
        released = true
        dropWarmed() // leaving before the next episode: its connection goes now
        st.thumbs?.release()
        scope.cancel()
        ui.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        player.release()
    }

    protected companion object {
        /** Over the whole screen. */
        val FILL get() = FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT)
        /** The next episode is made ready this long before the current one ends. */
        private const val NEXT_WARM_MS = 60_000L
    }
}
