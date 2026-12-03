package app.mediacore.phone

import android.app.ActivityManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.net.Uri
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
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.Tracks
import androidx.media3.exoplayer.SeekParameters
import androidx.media3.exoplayer.upstream.DefaultBandwidthMeter
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.DefaultRenderersFactory
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.Renderer
import androidx.media3.exoplayer.mediacodec.MediaCodecSelector
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.exoplayer.trackselection.DefaultTrackSelector
import androidx.media3.exoplayer.video.MediaCodecVideoRenderer
import androidx.media3.exoplayer.video.VideoRendererEventListener
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.CaptionStyleCompat
import androidx.media3.ui.PlayerView
import androidx.media3.ui.SubtitleView
import app.mediacore.core.Api
import app.mediacore.core.Item
import app.mediacore.core.Offline
import app.mediacore.core.Speed
import app.mediacore.core.StallWatch
import app.mediacore.core.ThumbStore
import app.mediacore.core.mins
import app.mediacore.core.objects
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import org.json.JSONArray
import org.json.JSONObject
import java.util.Locale

/**
 * Direct play only: the original file is streamed over HTTP and decoded on
 * the phone (MKV, HEVC, Dolby Vision, PGS/SRT/ASS subtitles; DTS/TrueHD via
 * FFmpeg only when it can't). The server never transcodes.
 * The controls are our own Compose overlay (PhonePlayer.kt) on a bare PlayerView.
 */
@OptIn(UnstableApi::class)
class PlayerActivity : ComponentActivity(), PlayerActions {
    private lateinit var player: ExoPlayer
    private lateinit var view: PlayerView
    private val st = PlayerState()
    private val queue = mutableListOf<JSONObject>()
    private val ui = Handler(Looper.getMainLooper())
    private var currentId = ""
    private var finishedCurrent = false
    private var released = false
    private val localIds = mutableSetOf<String>() // playing a downloaded copy
    private val lightIds = mutableSetOf<String>() // playing the Light copy (a slow connection)
    private val stall = StallWatch()
    private var slowFor = "" // the title the slow-connection card was offered for: once per film
    private var slowAt = 0L // when it was offered; it goes after 30 s
    private val meter by lazy { DefaultBandwidthMeter.getSingletonInstance(this) }
    private var dismissedNext = "" // Back on the next-episode card: let the credits run
    private var nextLeftMs = 0L
    private var lastTick = 0L
    private val scope = MainScope()

    private val current get() = queue.firstOrNull { it.optString("id") == currentId }

    private val report10s = object : Runnable {
        override fun run() {
            if (player.isPlaying) report(false)
            ui.postDelayed(this, 10_000)
        }
    }

    /** Keeps the clock, the offers and the next-episode countdown current. Cheap when nothing is shown. */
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

    private fun refresh() {
        st.pos = player.currentPosition
        st.buffered = player.bufferedPosition
        st.dur = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0
        st.playing = player.isPlaying
        st.buffering = player.playbackState == Player.STATE_BUFFERING
        st.hasNext = player.hasNextMediaItem()
        stall.state(st.buffering, player.playbackState == Player.STATE_READY, player.playWhenReady)
        if (slowFor != currentId && stall.stuck()) checkSlow()
        val o = offer()
        if (o?.kind == "next" && st.offer?.kind != "next") nextLeftMs = 10_000
        st.offer = o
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
            slowFor == currentId && slowAt > 0 && System.currentTimeMillis() - slowAt < 30_000 && currentId !in lightIds ->
                Offer("slow", "Slow connection · Switch to Light", "", null)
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

    /** A double tap, or one of the 10 s buttons. With nothing on screen it shows only a small mark; taps add up and seek once they pause. */
    override fun skip(dir: Int) {
        if (st.dur <= 0) return
        val from = st.scrub ?: player.currentPosition
        val to = (from + dir * 10_000L).coerceIn(0, maxOf(0, st.dur - 1000))
        st.scrub = to
        if (st.mode == Mode.Hidden) {
            st.skipped += ((to - from) / 1000).toInt() // what the film really moved, near its start or end
            ui.removeCallbacks(clearSkipped)
            ui.postDelayed(clearSkipped, 1000)
        }
        ui.removeCallbacks(commit)
        ui.removeCallbacks(autoHide)
        ui.postDelayed(commit, 350)
    }

    /** A finger moving through the film: it holds still and the picture strip takes over until the finger lifts. */
    override fun scrubStart() {
        ui.removeCallbacks(commit)
        ui.removeCallbacks(autoHide)
        ui.removeCallbacks(clearSkipped)
        st.skipped = 0
        scrubFrom = st.mode
        scrubResume = player.playWhenReady
        st.scrub = st.scrub ?: player.currentPosition
        player.playWhenReady = false
        st.mode = Mode.Scrub
        view.subtitleView?.visibility = android.view.View.INVISIBLE
        st.thumbs?.ensure()
    }

    override fun scrubMove(ms: Long) {
        st.scrub = ms.coerceIn(0, maxOf(0, st.dur - 1000))
    }

    override fun scrubEnd() {
        view.subtitleView?.visibility = android.view.View.VISIBLE
        st.mode = scrubFrom
        commitScrub()
        if (scrubResume) player.playWhenReady = true
        poke()
    }

    private fun commitScrub() {
        ui.removeCallbacks(commit)
        val to = st.scrub ?: return
        seekSync(to)
        st.scrub = null
        refresh()
        poke()
    }

    /** Lands on the nearest keyframe: instant on long-GOP 4K files instead of decoding forward from the prior keyframe. */
    private fun seekSync(to: Long) {
        player.setSeekParameters(SeekParameters.CLOSEST_SYNC)
        player.seekTo(to)
    }

    override fun next() {
        if (!player.hasNextMediaItem()) return
        report(false)
        player.seekToNextMediaItem()
        poke()
    }

    /** Stuck on a connection that can't carry this title: offer its Light copy, once per film. */
    private fun checkSlow() {
        val j = current ?: return
        if (currentId in lightIds || currentId in localIds || j.optJSONObject("light") == null) return
        val need = (j.optJSONObject("info")?.optDouble("mbps", 0.0) ?: 0.0) * 1e6
        if (need > 0 && meter.bitrateEstimate >= need) { stall.clear(); return } // the connection keeps up: a hiccup
        slowFor = currentId
        slowAt = System.currentTimeMillis()
    }

    /** Reopens the same title's Light copy where it was, which takes a few seconds. */
    private fun switchToLight() {
        val j = current ?: return
        ui.removeCallbacks(commit)
        st.scrub = null
        val index = queue.indexOf(j)
        val pos = player.currentPosition
        lightIds += currentId
        slowAt = 0L
        stall.clear()
        player.setMediaItems(queue.map(::mediaItem), index, pos)
        player.prepare()
        player.playWhenReady = true
    }

    override fun takeOffer() {
        ui.removeCallbacks(commit)
        st.scrub = null
        when (st.offer?.kind) {
            "slow" -> switchToLight()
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
            Sheet.Audio, Sheet.Subtitles -> buildTrackOptions(player.currentTracks)
            Sheet.Episodes -> buildEpisodes()
            Sheet.Speed -> {}
        }
        st.sheet = s
        ui.removeCallbacks(autoHide)
    }

    override fun closeSheet() {
        st.sheet = null
        if (st.mode != Mode.Full) st.mode = Mode.Full
        poke()
    }

    override fun setSpeed(speed: Float) {
        player.setPlaybackSpeed(speed)
        st.speed = speed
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

    private fun loadThumbs(j: JSONObject?) {
        // pictures for scrubbing: fetched right away at home, only when first needed on a thin link
        if (j != null) st.thumbs?.load(j.optString("id"), j.optInt("thumbs"), eager = !Api.away)
    }

    // ---------- lifecycle ----------

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }

        Api.init(this)
        Speed.start(this)
        Offline.init(this)
        val arr = JSONArray(intent.getStringExtra("queue") ?: "[]")
        for (i in 0 until arr.length()) queue += arr.getJSONObject(i)
        if (queue.isEmpty()) { finish(); return }
        if (queue.any { it.optJSONObject("light") != null }) Speed.freshen()
        val index = intent.getIntExtra("index", 0).coerceIn(0, queue.size - 1)
        val startPos = intent.getLongExtra("pos", 0L)

        st.thumbs = ThumbStore(this, scope)
        player = newPlayer()
        buildViews()
        currentId = queue[index].optString("id")
        showTitle(queue[index])
        loadThumbs(queue[index])
        buildEpisodes()
        start(index, startPos)
        ui.postDelayed(report10s, 10_000)
        ui.post(tick)

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                when {
                    st.error != null -> finish()
                    st.sheet != null -> closeSheet()
                    st.offer?.kind == "next" -> { dismissedNext = currentId; st.offer = null }
                    st.offer?.kind == "slow" -> { slowAt = 0L; st.offer = null } // keep this one
                    else -> finish()
                }
            }
        })
    }

    private fun newPlayer(): ExoPlayer {
        val renderers = object : DefaultRenderersFactory(this) {
            override fun buildVideoRenderers(
                context: Context,
                extensionRendererMode: Int,
                mediaCodecSelector: MediaCodecSelector,
                enableDecoderFallback: Boolean,
                eventHandler: Handler,
                eventListener: VideoRendererEventListener,
                allowedVideoJoiningTimeMs: Long,
                out: ArrayList<Renderer>,
            ) {
                val builder = MediaCodecVideoRenderer.Builder(context)
                    .setMediaCodecSelector(mediaCodecSelector)
                    .setCodecAdapterFactory(getCodecAdapterFactory())
                    .setAllowedJoiningTimeMs(allowedVideoJoiningTimeMs)
                    .setEnableDecoderFallback(enableDecoderFallback)
                    .setEventHandler(eventHandler)
                    .setEventListener(eventListener)
                    .setMaxDroppedFramesToNotify(MAX_DROPPED_VIDEO_FRAME_COUNT_TO_NOTIFY)
                out.add(object : MediaCodecVideoRenderer(builder) {
                    override fun shouldDropBuffersToKeyframe(earlyUs: Long, elapsedRealtimeUs: Long, isLastBuffer: Boolean): Boolean =
                        earlyUs < -2_500_000L && super.shouldDropBuffersToKeyframe(earlyUs, elapsedRealtimeUs, isLastBuffer)
                })
            }
        }
            // the phone's own decoders first; FFmpeg only for what they can't do (DTS, TrueHD etc.)
            .setExtensionRendererMode(DefaultRenderersFactory.EXTENSION_RENDERER_MODE_ON)
            .setEnableDecoderFallback(true)
        val bufferMb = ((getSystemService(ACTIVITY_SERVICE) as ActivityManager).largeMemoryClass / 4).coerceIn(64, 192)
        val load = DefaultLoadControl.Builder()
            // buffer 1.5 s before starting/resuming after a seek (2.5 s away) and keep at least 15 s (>1 full GOP) ahead.
            .setBufferDurationsMs(15_000, 50_000, if (Api.away) 2_500 else 1_500, if (Api.away) 6_000 else 3_000)
            .setBackBuffer(if (bufferMb <= 64) 0 else 8_000, false)
            .setTargetBufferBytes(bufferMb * 1024 * 1024)
            .setPrioritizeTimeOverSizeThresholds(true)
            .build()
        val p = ExoPlayer.Builder(this, renderers)
            .setTrackSelector(DefaultTrackSelector(this))
            .setLoadControl(load)
            .setBandwidthMeter(meter) // how fast data is arriving, for the slow-connection card
            // http(s) through OkHttp; file:// (offline downloads) through the plain file reader
            .setMediaSourceFactory(DefaultMediaSourceFactory(DefaultDataSource.Factory(this, OkHttpDataSource.Factory(Api.http))))
            .setAudioAttributes(
                AudioAttributes.Builder().setUsage(C.USAGE_MEDIA).setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(),
                true,
            )
            .setHandleAudioBecomingNoisy(true)
            .build()
        // land on the nearest keyframe: seeks are instant instead of decoding up to the exact frame
        p.setSeekParameters(SeekParameters.CLOSEST_SYNC)
        p.addListener(listener)
        return p
    }

    private fun start(index: Int, pos: Long) {
        applyLanguagePrefs(queue[index])
        player.setMediaItems(queue.map(::mediaItem), index, pos)
        player.prepare()
        player.playWhenReady = true
    }

    // ---------- per-show audio/subtitle language memory ----------

    private val langPrefs by lazy { getSharedPreferences("languages", MODE_PRIVATE) }

    /** Movies remember per film, episodes per show. */
    private fun langKey(j: JSONObject) = j.optString("show_id").ifEmpty { j.optString("id") }

    private fun applyLanguagePrefs(j: JSONObject) {
        val k = langKey(j)
        val audio = langPrefs.getString("a:$k", null)
        val text = langPrefs.getString("t:$k", null)
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon().apply {
            if (audio != null) setPreferredAudioLanguage(audio)
            when (text) {
                null -> {}
                "off" -> setIgnoredTextSelectionFlags(C.SELECTION_FLAG_DEFAULT).setPreferredTextLanguage(null).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                else -> setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setPreferredTextLanguage(text)
            }
        }.build()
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

    /** "English": the language, in the phone's own words. A file's raw track title is only the last resort. */
    private fun langName(code: String?, label: String?): String {
        val name = code?.takeIf { it.isNotEmpty() && it != "und" }
            ?.let { Locale.forLanguageTag(it).getDisplayLanguage(Locale.getDefault()) }
            ?.takeIf { it.isNotEmpty() && it != code }
        return name ?: label?.substringBefore('|')?.trim()?.takeIf { it.isNotEmpty() } ?: "Unknown"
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

    /** "SDH", "Forced": only what tells two subtitle tracks apart. */
    private fun textDetail(f: Format): String {
        val label = f.label.orEmpty()
        return listOfNotNull(
            "Forced".takeIf { f.selectionFlags and C.SELECTION_FLAG_FORCED != 0 || label.contains("forced", ignoreCase = true) },
            "SDH".takeIf { f.roleFlags and C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND != 0 || Regex("""(?i)\b(sdh|cc|hi)\b""").containsMatchIn(label) },
            "Commentary".takeIf { label.contains("commentary", ignoreCase = true) },
        ).joinToString(" · ")
    }

    // ---------- media items ----------

    private fun mediaItem(j: JSONObject): MediaItem {
        val id = j.optString("id")
        val local = Offline.localVideo(id)
        if (local != null) localIds += id
        // Original or Light, by this connection's last measured speed; once switched to Light, it stays
        val light = local == null && (id in lightIds || Speed.useLight(j))
        if (light) lightIds += id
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
            .setUri(local?.let { Uri.fromFile(it) } ?: Uri.parse(if (light) Api.stream(id) + "?v=light" else Api.stream(id)))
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

    private fun showTitle(j: JSONObject) {
        val (t, s) = titles(j)
        st.title = t
        st.sub = s
        val m = j.optJSONObject("meta")
        st.cover =Api.img(m?.optString("backdrop")?.ifEmpty { null }, "w1280")
            ?: Api.img(m?.optString("still")?.ifEmpty { null }, "w780")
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
                stall.clear()
                st.firstFrame = false
                ui.removeCallbacks(commit)
                st.scrub = null
                st.mode = Mode.Hidden
                // a track picked for one episode doesn't exist in the next; the language preference carries over
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon().clearOverrides().build()
            }
            refresh()
        }

        override fun onRenderedFirstFrame() { st.firstFrame = true }

        override fun onPositionDiscontinuity(oldPosition: Player.PositionInfo, newPosition: Player.PositionInfo, reason: Int) {
            if (reason == Player.DISCONTINUITY_REASON_SEEK) stall.reset() // loading after a skip isn't a stall
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            st.playing = isPlaying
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
            if (st.sheet == Sheet.Audio || st.sheet == Sheet.Subtitles) buildTrackOptions(tracks)
            // audio-only files never render a frame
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
        send(currentId, player.currentPosition, dur, ended)
    }

    private fun send(id: String, pos: Long, dur: Long, ended: Boolean) {
        Api.progress(id, pos, dur, ended)
        if (id in localIds) Offline.savePos(id, pos, dur, ended) // synced to the server when back online
    }

    // ---------- headset buttons ----------

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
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
                // soft shadow rather than a heavy outline; a little higher than the edge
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
                        // moved as a whole: image subtitles (PGS) ignore padding
                        view.subtitleView?.let { sv -> sv.animate().translationY(if (up) -0.2f * sv.height else 0f).setDuration(Motion.FadeInMs.toLong()).start() }
                    })
                }
            }
        }
        root.addView(overlay, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        setContentView(root)
    }

    override fun onPause() {
        super.onPause()
        report(false) // before the screen underneath wakes and asks: onStop only comes after that
    }

    override fun onStop() {
        super.onStop()
        // leaving (Home button, Back, screen off): save the spot and free the decoder
        report(false)
        release()
        finish()
    }

    override fun onDestroy() {
        super.onDestroy()
        release()
    }

    private fun release() {
        if (released || !::player.isInitialized) return
        released = true
        st.thumbs?.release()
        scope.cancel()
        ui.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        player.release()
    }

    companion object {
        fun play(ctx: Context, queue: List<Item>, index: Int, fromStart: Boolean = false) {
            val start = queue.getOrNull(index) ?: return
            val pos = if (!fromStart && !start.watched) start.pos else 0L
            ctx.startActivity(
                Intent(ctx, PlayerActivity::class.java)
                    .putExtra("queue", JSONArray(queue.map { it.raw }).toString())
                    .putExtra("index", index)
                    .putExtra("pos", pos),
            )
        }
    }
}
