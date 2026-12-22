package app.mediacore.phone

import android.app.PictureInPictureParams
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.net.Uri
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
import app.mediacore.common.Api
import app.mediacore.common.PlaybackReports
import app.mediacore.common.Viewer
import app.mediacore.common.Item
import app.mediacore.common.Offline
import app.mediacore.common.ThumbStore
import app.mediacore.common.mins
import app.mediacore.common.objects
import app.mediacore.player.CorePlayer
import app.mediacore.player.CorePrewarm
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.withContext
import app.mediacore.common.MissingDownload
import app.mediacore.common.PlaybackQueue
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
    private var warmedNext: String? = null
    private var copiesAsked: kotlinx.coroutines.Job? = null
    private var pickedCopy: JSONObject? = null // the copy chosen by hand for the title on screen
    private var scrubbedLive = false
    private var lastLiveMs = -1L
    private val scope = MainScope()

    private val current get() = queue.firstOrNull { it.optString("id") == currentId }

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
        st.outage = if (st.mode != Mode.Hidden) player.outageNote(rawPos) else null
        st.hasNext = player.hasNextMediaItem()
        maybeWarmNext(rawPos, dur)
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

    /** Warms the next episode in the last 60 s so advancing starts at once. */
    private fun maybeWarmNext(posMs: Long, durMs: Long) {
        if (!player.hasNextMediaItem() || durMs <= 0L) return
        val left = durMs - posMs
        warmedNext?.let {
            if (left > NEXT_WARM_MS + 30_000L) {
                CorePrewarm.cancel(it)
                warmedNext = null
            }
            return
        }
        if (left > NEXT_WARM_MS || !st.firstFrame || st.error != null) return
        val media = player.getMediaItemAt(player.nextMediaItemIndex)
        val uri = media.localConfiguration?.uri ?: return
        if (uri.scheme == "file" || !CorePlayer.canOpen(uri)) return
        warmedNext = uri.toString()
        CorePrewarm.warm(
            this,
            uri.toString(),
            0,
            { authLines(uri) },
            CorePlayer.prefLines(player.trackSelectionParameters),
            CorePlayer.sidecarLines(media),
        )
    }

    private fun dropWarmedNext(keep: String? = null) {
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
                send(currentId, 0, 0, ended = true)
                finishedCurrent = true
                player.seekToNextMediaItem()
            }
        }
        st.offer = null
    }

    override fun openSheet(s: Sheet) {
        when (s) {
            Sheet.Audio, Sheet.Subtitles -> buildTrackOptions(player.currentTracks)
            Sheet.Episodes -> buildEpisodes()
            Sheet.Quality -> {}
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

    /** Asks which other copies of this title there are. No button until there is a choice. */
    private fun loadCopies() {
        val id = currentId
        copiesAsked?.cancel()
        st.copies = emptyList()
        copiesAsked = scope.launch {
            val copies = runCatching { Api.get("/api/v1/copies/${Uri.encode(id)}") }.getOrNull()
                ?.optJSONArray("copies").objects()
            if (id == currentId) st.copies = copies.map(::copyOption)
        }
    }

    private fun copyOption(j: JSONObject): TrackOption {
        val info = j.optJSONObject("info")
        val hdr = info?.optString("hdr").orEmpty()
        val name = listOf(
            qualityClass(info?.optInt("w") ?: 0, info?.optInt("h") ?: 0) ?: info?.optString("res").orEmpty(),
            hdr,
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
        if (released) return
        val i = player.currentMediaItemIndex
        val old = queue.getOrNull(i) ?: return
        report(false)
        val pos = if (sameCut(old, j)) committedPosition() else j.optJSONObject("watch")?.optLong("pos") ?: 0L
        val items = List(player.mediaItemCount) { if (it == i) itemFor(j, local) else player.getMediaItemAt(it) }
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
        val viewer = Api.viewer()
        reports = PlaybackReports(Viewer(
            intent.getStringExtra("serverScope") ?: viewer.server,
            intent.getStringExtra("viewer") ?: viewer.profile,
        ))
        Offline.init(this)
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
                    val items = prepared.items.toMutableList()
                    savedInstanceState?.getString("copy")?.let { saved ->
                        val copy = JSONObject(saved)
                        pickedCopy = copy
                        queue[resumeIndex] = copy
                        items[resumeIndex] = itemFor(copy, null)
                    }
                    initializePlayer(resumeIndex, resumePosition, items)
                }
            }
        }
    }

    private var resumeIndex = 0
    private var resumePosition = 0L
    private var resumePlaying = true
    private var stopped = false

    private fun rememberPlayback() {
        if (!::player.isInitialized || released) return
        resumeIndex = player.currentMediaItemIndex
        resumePosition = committedPosition().coerceAtLeast(0L)
        resumePlaying = committedPlaying()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        // After onStop (Android 9 and later) what onStop remembered stands.
        if (!stopped) rememberPlayback()
        outState.putInt("index", resumeIndex)
        outState.putLong("pos", resumePosition)
        outState.putBoolean("playing", resumePlaying)
        pickedCopy?.let { outState.putString("copy", it.toString()) }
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
        currentId = queue[index].optString("id")
        applyColorMode(queue[index])
        showTitle(queue[index])
        loadThumbs(queue[index])
        loadCopies()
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
        val c = CorePlayer(this) { uri -> authLines(uri) }
        c.onDiagnostics = { report -> Api.diag("phone", BuildConfig.VERSION_NAME, report) }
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
        if (text.isNotEmpty()) text.add(0, TrackOption("Off", "", !anyText) { pickText(null, 0) })
        st.subsActive = anyText
        st.audio = audio
        st.text = text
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

    private fun langName(code: String?, label: String?): String {
        val name = code?.takeIf { it.isNotEmpty() && it != "und" }
            ?.let { Locale.forLanguageTag(it).getDisplayLanguage(Locale.getDefault()) }
            ?.takeIf { it.isNotEmpty() && it != code }
        val clean = Api.cleanTrackLabel(label?.substringBefore('|'))
        return name ?: clean.takeIf { it.isNotEmpty() } ?: "Unknown"
    }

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
        val (t, s) = titles(j)
        st.title = t
        st.sub = s
        val m = j.optJSONObject("meta")
        st.cover = Api.img(m?.optString("backdrop")?.ifEmpty { null }, "w1280")
            ?: Api.img(m?.optString("still")?.ifEmpty { null }, "w780")
    }

    private val listener = object : Player.Listener {
        override fun onMediaItemTransition(item: MediaItem?, reason: Int) {
            if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO && currentId.isNotEmpty()) {
                send(currentId, 0, 0, ended = true)
            }
            val changed = item?.mediaId != currentId
            dropWarmedNext(keep = item?.localConfiguration?.uri?.toString())
            currentId = item?.mediaId ?: ""
            finishedCurrent = false
            current?.let { showTitle(it); loadThumbs(it) }
            buildEpisodes()
            if (changed) {
                if (pickedCopy?.optString("id") != currentId) pickedCopy = null
                loadCopies()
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
                finishedCurrent = true
                send(currentId, 0, 0, ended = true)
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
            val decoder = error.errorCode in listOf(
                PlaybackException.ERROR_CODE_DECODING_FAILED, PlaybackException.ERROR_CODE_DECODER_INIT_FAILED,
                PlaybackException.ERROR_CODE_DECODER_QUERY_FAILED, PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED,
                PlaybackException.ERROR_CODE_DECODING_FORMAT_EXCEEDS_CAPABILITIES,
            )
            val network = error.errorCode in PlaybackException.ERROR_CODE_IO_UNSPECIFIED..PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE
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

    private fun report(ended: Boolean) {
        if (currentId.isEmpty() || finishedCurrent || released) return
        val dur = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0
        send(currentId, committedPosition(), dur, ended)
    }

    private fun send(id: String, pos: Long, dur: Long, ended: Boolean) {
        Offline.report(reports.owner, reports.next(id, pos, dur, ended), id in localIds)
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
        dropWarmedNext()
        st.thumbs?.release()
        scope.cancel()
        ui.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        player.release()
    }

    companion object {
        private const val NEXT_WARM_MS = 60_000L

        private fun startPos(item: Item, fromStart: Boolean): Long = when {
            fromStart || item.watched -> 0L
            item.pos > 5_000L -> (item.pos - 2_500L).coerceAtLeast(0L)
            else -> item.pos
        }

        private fun authLines(uri: Uri): List<String> =
            if (uri.scheme == "http" || uri.scheme == "core") listOfNotNull(Api.authHeader()?.let { "Authorization: $it" }) else emptyList()

        private fun langKey(j: JSONObject) = j.optString("show_id").ifEmpty { j.optString("id") }

        private fun languageParams(ctx: Context, j: JSONObject, base: TrackSelectionParameters): TrackSelectionParameters {
            val langPrefs = ctx.getSharedPreferences("languages", MODE_PRIVATE)
            val k = langKey(j)
            val audio = langPrefs.getString("a:$k", null)
            val text = langPrefs.getString("t:$k", null)
            return base.buildUpon().apply {
                setPreferredAudioLanguage(audio ?: "en")
                when (text) {
                    null -> {}
                    "off" -> setIgnoredTextSelectionFlags(C.SELECTION_FLAG_DEFAULT).setPreferredTextLanguage(null).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                    else -> setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setPreferredTextLanguage(text)
                }
            }.build()
        }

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

        /** Warms [item] in the background while its title page is open so Play starts immediately. */
        suspend fun prewarm(ctx: Context, item: Item, fromStart: Boolean = false): String? {
            if (Api.base.isEmpty() || withContext(Dispatchers.IO) { Offline.localVideo(item.id) != null }) return null
            val media = itemFor(item.raw, null)
            val uri = media.localConfiguration?.uri ?: return null
            if (!CorePlayer.canOpen(uri)) return null
            val params = languageParams(ctx, item.raw, TrackSelectionParameters.getDefaults(ctx))
            CorePrewarm.warm(ctx, uri.toString(), startPos(item, fromStart), { authLines(uri) }, CorePlayer.prefLines(params), CorePlayer.sidecarLines(media))
            return uri.toString()
        }

        suspend fun play(ctx: Context, queue: List<Item>, index: Int, fromStart: Boolean = false) {
            val start = queue.getOrNull(index) ?: return
            val pos = startPos(start, fromStart)
            val viewer = Api.viewer()
            PlaybackQueue.launch(
                ctx, Intent(ctx, PlayerActivity::class.java)
                    .putExtra("serverScope", viewer.server)
                    .putExtra("viewer", viewer.profile)
                    .putExtra("index", index)
                    .putExtra("pos", pos),
                queue,
            )
        }
    }
}
