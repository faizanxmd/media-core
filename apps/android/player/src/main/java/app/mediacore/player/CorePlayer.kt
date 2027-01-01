package app.mediacore.player

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.hardware.display.DisplayManager
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.Choreographer
import android.view.Display
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.SimpleBasePlayer
import androidx.media3.common.SimpleBasePlayer.MediaItemData
import androidx.media3.common.SimpleBasePlayer.PositionSupplier
import androidx.media3.common.SimpleBasePlayer.State
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.VideoSize
import androidx.media3.common.text.CueGroup
import androidx.media3.common.util.UnstableApi
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture
import org.json.JSONObject
import java.util.concurrent.Executors

/**
 * Core Player behind the Media3 [Player] interface, so the app's screens, PlayerView and
 * SubtitleView drive it as they would any Media3 player. It opens `core://` (packets from
 * the server) and local files. A session [HeadStart] made ready for the same address
 * is taken over instead of opening afresh.
 *
 * Everything that matters happens in the Rust player (player/playback): reading the file, timing,
 * A/V sync, subtitles. This class only translates: Media3 calls become calls to it, its
 * events become Media3 state. One Rust player instance ("session") plays one item; moving to another
 * item, losing the surface or recovering from an error closes it and opens a fresh one.
 *
 * [headers] gives the headers for a stream (the device key); it runs off the main thread
 * because it may ask the server first.
 */
@UnstableApi
class CorePlayer(
    context: Context,
    private val headers: (Uri) -> List<String> = { emptyList() },
) : SimpleBasePlayer(Looper.getMainLooper()) {

    private val app = context.applicationContext
    private val main = Handler(Looper.getMainLooper())
    private val opener = Executors.newSingleThreadExecutor { r -> Thread(r, "core-open") }

    private var items: List<MediaItem> = emptyList()
    private var resting: List<MediaItemData> = emptyList() // [items] as they are while not open: the state is asked for often
    private var index = 0
    private var prepared = false
    private var playWhenReady = false
    private var playReason = Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST
    private var released = false
    private var params: TrackSelectionParameters = TrackSelectionParameters.getDefaults(context)
    private var volume = 1f

    private var holder: SurfaceHolder? = null
    private var surface: Surface? = null
    private var appliedFrameRate = 0f

    private var session: Session? = null
    /** Where the current item stands while no session can say (before it opens, after it closes). */
    private var restingUs = 0L
    private var error: PlaybackException? = null
    private var ended = false
    private var videoSize = VideoSize.UNKNOWN
    private var cues = CueGroup.EMPTY_TIME_ZERO
    // One-shot flags, reported in the next state and then cleared.
    private var firstFrame = false
    private var autoAdvanced = false

    /**
     * The network is failing under the Rust player (it keeps trying and plays what it has meanwhile): true from the
     * Rust player's word until it says the network is back, or the session changes. A seek's ordinary loading never sets it.
     */
    var networkTrouble = false
        private set

    /** The server is there but waits for the film itself (TorBox or the internet is slow or gone); it keeps trying. */
    var filmLate = false
        private set

    /** The film needs more than the network to this device brings, so it waits now and then. */
    var tooHeavy = false
        private set

    /** TorBox doesn't answer the server, but up to here (ms) the server has the film. Null while it answers. */
    private var savedUntilMs: Long? = null

    /** What to say about that while the film is at [atMs], if anything. */
    fun outageNote(atMs: Long): String? {
        val left = ((savedUntilMs ?: return null) - atMs) / 1000
        if (left <= 0) return "TorBox isn't answering"
        return "TorBox isn't answering · " + (if (left >= 60) "${left / 60} min" else "$left s") + " saved"
    }

    /**
     * Receives Core Player's diagnostics report (JSON) for each playback attempt, on the main thread: at the first
     * picture, every [DIAG_EVERY_MS] while the session lives, and once more as it closes (failed or not). The app sends
     * it on to its server; it must not block.
     */
    var onDiagnostics: ((String) -> Unit)? = null

    /** Set true by apps that call [recordUiEvent] for spinner/warning/freeze transitions. */
    var uiTelemetryEnabled = false

    /** Records an app UI diagnostic transition (`ui_spinner`, `ui_warning`, `ui_freeze`) on the active attempt. */
    fun recordUiEvent(kind: String, detail: String) {
        val h = session?.handle ?: return
        if (h == 0L) return
        runCatching { NativePlayer.uiEvent(h, kind, detail) }
    }

    private val diagTick = object : Runnable {
        override fun run() {
            reportDiag(session?.handle ?: 0L, closing = false)
            main.postDelayed(this, DIAG_EVERY_MS)
        }
    }

    private fun reportDiag(h: Long, closing: Boolean) {
        val cb = onDiagnostics ?: return
        if (h == 0L) return
        val j = runCatching { NativePlayer.diagnostics(h, closing) }.getOrNull() ?: return
        runCatching { cb(j) }
    }

    /** A session that never got a Rust player (it couldn't be made): reported here, the player having no record. */
    private fun reportNoEngine(message: String) {
        val cb = onDiagnostics ?: return
        val uri = items.getOrNull(index)?.localConfiguration?.uri ?: return
        val path = if (uri.scheme == "core") uri.path.orEmpty().removePrefix("/") else uri.path.orEmpty()
        val j = JSONObject()
            .put("v", 1)
            .put("attempt", java.util.UUID.randomUUID().toString().replace("-", "").take(16))
            .put("age_ms", 0)
            .put("outcome", "failed_start")
            .put("cause", "device")
            .put("error", message)
            .put("path", path)
        runCatching { cb(j.toString()) }
    }

    // ---------- state ----------
    //
    // Media3 asks for the whole state after every call and whenever invalidateState() says it
    // changed. invalidateState() is only called from Rust player events and surface callbacks, never
    // inside a handle* call, so one-shot flags (first frame, auto-advance) reach listeners once.

    override fun getState(): State {
        val s = session
        val playback = when {
            items.isEmpty() || !prepared || error != null -> Player.STATE_IDLE
            ended -> Player.STATE_ENDED
            s?.phase == "ready" -> Player.STATE_READY
            else -> Player.STATE_BUFFERING
        }
        val b = State.Builder()
            .setAvailableCommands(COMMANDS)
            .setPlayWhenReady(playWhenReady, playReason)
            .setPlaybackSuppressionReason(
                if (focus.suppressed) Player.PLAYBACK_SUPPRESSION_REASON_TRANSIENT_AUDIO_FOCUS_LOSS
                else Player.PLAYBACK_SUPPRESSION_REASON_NONE,
            )
            .setPlaybackState(playback)
            .setPlayerError(error)
            .setIsLoading(playback == Player.STATE_BUFFERING)
            .setTrackSelectionParameters(params)
            .setVolume(volume)
            .setVideoSize(videoSize)
            .setCurrentCues(cues)
            .setNewlyRenderedFirstFrame(firstFrame)
        if (items.isNotEmpty()) {
            b.setPlaylist(resting.toMutableList().also { if (s != null) it[index] = itemData(index, items[index], s) })
                .setCurrentMediaItemIndex(index)
                .setContentPositionMs(PositionSupplier { positionUs() / 1000 })
                .setContentBufferedPositionMs(PositionSupplier { bufferedUs() / 1000 })
        }
        if (autoAdvanced) b.setPositionDiscontinuity(Player.DISCONTINUITY_REASON_AUTO_TRANSITION, 0)
        firstFrame = false
        autoAdvanced = false
        return b.build()
    }

    /** What the player says of an item; [s] when it is the one open. */
    private fun itemData(i: Int, item: MediaItem, s: Session?): MediaItemData =
        MediaItemData.Builder("$i/${item.mediaId}")
            .setMediaItem(item)
            .setIsSeekable(true)
            .setDurationUs(s?.durationUs ?: C.TIME_UNSET)
            .apply { s?.tracks?.let { setTracks(it.tracks(s.video, s.audio, s.text)) } }
            .build()

    private fun positionUs(): Long {
        val s = session ?: return restingUs
        if (s.handle == 0L) return s.pendingSeekUs ?: s.startUs
        NativePlayer.snapshot(s.handle, s.snap)
        return s.snap[2]
    }

    private fun bufferedUs(): Long {
        val s = session ?: return restingUs
        if (s.handle == 0L) return positionUs()
        NativePlayer.snapshot(s.handle, s.snap)
        return maxOf(s.snap[4], s.snap[2])
    }

    // ---------- commands ----------

    override fun handleSetMediaItems(mediaItems: MutableList<MediaItem>, startIndex: Int, startPositionMs: Long): ListenableFuture<*> {
        closeSession()
        items = mediaItems.toList()
        resting = items.mapIndexed { i, item -> itemData(i, item, null) }
        index = if (startIndex == C.INDEX_UNSET) 0 else startIndex.coerceIn(0, (items.size - 1).coerceAtLeast(0))
        restingUs = if (startPositionMs == C.TIME_UNSET) 0 else startPositionMs * 1000
        ended = false
        error = null
        openSession()
        return done()
    }

    override fun handlePrepare(): ListenableFuture<*> {
        prepared = true
        if (error != null) {
            error = null
            closeSession()
        }
        openSession()
        return done()
    }

    override fun handleSetPlayWhenReady(playWhenReady: Boolean): ListenableFuture<*> {
        this.playWhenReady = playWhenReady
        playReason = Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST
        applyPlay()
        return done()
    }

    override fun handleSeek(mediaItemIndex: Int, positionMs: Long, seekCommand: Int): ListenableFuture<*> {
        val us = if (positionMs == C.TIME_UNSET) 0 else positionMs.coerceAtLeast(0) * 1000
        val to = if (mediaItemIndex == C.INDEX_UNSET) index else mediaItemIndex
        if (to != index) {
            moveTo(to, us)
            return done()
        }
        ended = false
        val s = session
        when {
            s == null -> { restingUs = us; openSession() }
            s.handle == 0L -> s.pendingSeekUs = us
            else -> NativePlayer.seek(s.handle, us, false) // the keyframe there: the picture comes at once
        }
        return done()
    }

    override fun handleSetTrackSelectionParameters(trackSelectionParameters: TrackSelectionParameters): ListenableFuture<*> {
        val before = params
        params = trackSelectionParameters
        applySelection(before)
        return done()
    }

    override fun handleSetVolume(volume: Float): ListenableFuture<*> {
        this.volume = volume
        applyVolume()
        return done()
    }

    override fun handleStop(): ListenableFuture<*> {
        closeSession()
        focus.abandon()
        noisy.listen(false)
        prepared = false
        ended = false
        return done()
    }

    override fun handleRelease(): ListenableFuture<*> {
        closeSession()
        vsync.stop()
        applyFrameRate(surface, 0f)
        focus.abandon()
        noisy.listen(false)
        released = true
        holder?.removeCallback(surfaceCallback)
        holder = null
        surface = null
        appliedFrameRate = 0f
        opener.shutdown()
        return done()
    }

    // ---------- live scrubbing ----------

    /**
     * Shows the keyframe at or before [ms] on the video surface while the viewer drags (over
     * `core://`, the server sends that one picture). Call it as often as the drag moves; end it with
     * [commitScrub]. The sound pauses until then.
     */
    fun scrubTo(ms: Long) {
        val h = session?.handle?.takeIf { it != 0L } ?: return
        ended = false
        NativePlayer.scrub(h, ms.coerceAtLeast(0) * 1000)
    }

    /**
     * Where a drag shown with thumbnails (no picture asked for) rests now. Over `core://`, a server that takes it
     * warms its cache there once the drag settles, so the landing that follows starts sooner. Nothing moves: not
     * the picture, the clock or the position. Cheap; call it as the drag moves.
     */
    fun scrubHint(ms: Long) {
        val h = session?.handle?.takeIf { it != 0L } ?: return
        NativePlayer.scrubHint(h, ms.coerceAtLeast(0) * 1000)
    }

    /** Ends a drag at [ms], at the keyframe before it (or, [exact], the very frame), playing or paused as set. */
    fun commitScrub(ms: Long, exact: Boolean) {
        val us = ms.coerceAtLeast(0) * 1000
        ended = false
        val s = session
        when {
            s == null -> { restingUs = us; openSession() }
            s.handle == 0L -> s.pendingSeekUs = us
            else -> NativePlayer.commitScrub(s.handle, us, exact)
        }
        invalidateState()
    }

    // ---------- skipping ----------

    /**
     * A remote's skip of [deltaMs] (±) from where the film is: onto a keyframe near the target when the file has one
     * there (one picture to decode), else exactly to it, from the buffer when it holds it. Not a Media3 seek: no
     * discontinuity is reported for it.
     */
    fun skipBy(deltaMs: Long) {
        if (deltaMs == 0L) return
        val d = deltaMs * 1000
        ended = false
        val s = session
        when {
            s == null -> { restingUs = (restingUs + d).coerceAtLeast(0); openSession() }
            s.handle == 0L -> s.pendingSeekUs = ((s.pendingSeekUs ?: s.startUs) + d).coerceAtLeast(0)
            else -> NativePlayer.skip(s.handle, d)
        }
        invalidateState()
    }

    // ---------- video output ----------

    override fun handleSetVideoOutput(videoOutput: Any): ListenableFuture<*> {
        holder?.removeCallback(surfaceCallback)
        holder = null
        when (videoOutput) {
            is SurfaceView -> attach(videoOutput.holder)
            is SurfaceHolder -> attach(videoOutput)
            is Surface -> setSurface(videoOutput)
            else -> setSurface(null) // TextureView isn't supported: the picture needs a real surface
        }
        return done()
    }

    override fun handleClearVideoOutput(videoOutput: Any?): ListenableFuture<*> {
        val mine = videoOutput == null || videoOutput === surface || videoOutput === holder ||
            (videoOutput is SurfaceView && videoOutput.holder === holder)
        if (mine) {
            holder?.removeCallback(surfaceCallback)
            holder = null
            setSurface(null)
        }
        return done()
    }

    private fun attach(h: SurfaceHolder) {
        holder = h
        h.addCallback(surfaceCallback)
        setSurface(h.surface?.takeIf { it.isValid })
    }

    private val surfaceCallback = object : SurfaceHolder.Callback {
        override fun surfaceCreated(h: SurfaceHolder) = surfaceNow(h.surface)
        override fun surfaceChanged(h: SurfaceHolder, format: Int, width: Int, height: Int) {
            if (h.surface !== surface) surfaceNow(h.surface)
        }
        // The decoder must stop drawing before this returns, so the Rust player closes right here.
        override fun surfaceDestroyed(h: SurfaceHolder) = surfaceNow(null)
    }

    /** Outside a Media3 call, state changes have to be announced. */
    private fun surfaceNow(s: Surface?) {
        if (released) return
        setSurface(s)
        invalidateState()
    }

    /** A new surface needs a new decoder, so the session reopens on it where it was. */
    private fun setSurface(s: Surface?) {
        if (s === surface) return
        val old = surface
        closeSession()
        applyFrameRate(old, 0f)
        surface = s
        appliedFrameRate = 0f
        openSession()
    }

    /**
     * Hints the video's source frame rate to SurfaceFlinger (Android 11+) so TVs and high-refresh
     * screens switch to a matching 24p/25p/etc. mode or pace frames cleanly. Pass 0f to clear.
     */
    private fun applyFrameRate(sf: Surface?, fps: Float) {
        if (Build.VERSION.SDK_INT < 30) return
        val rate = if (fps.isFinite() && fps > 0f) fps else 0f
        if (sf == null || !sf.isValid) {
            appliedFrameRate = 0f
            return
        }
        if (rate == appliedFrameRate) return
        appliedFrameRate = rate
        runCatching {
            if (rate == 0f) {
                sf.setFrameRate(0f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
            } else if (Build.VERSION.SDK_INT >= 31) {
                sf.setFrameRate(
                    rate,
                    Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE,
                    Surface.CHANGE_FRAME_RATE_ALWAYS,
                )
            } else {
                sf.setFrameRate(rate, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)
            }
        }
    }

    // ---------- sessions ----------

    private fun moveTo(i: Int, us: Long) {
        closeSession()
        index = i.coerceIn(0, items.size - 1)
        restingUs = us
        ended = false
        error = null
        openSession()
    }

    private fun openSession() {
        if (!prepared || released || session != null) return
        val item = items.getOrNull(index) ?: return
        val uri = item.localConfiguration?.uri ?: return
        // A core:// address with port 0: the server never said where it sends films from. Set here, not through
        // fail(): this runs inside handle* calls, which mustn't invalidate the state themselves.
        if (uri.scheme == "core" && uri.port == 0) {
            error = PlaybackException("Core Player: $NO_PLAY_PORT", null, PlaybackException.ERROR_CODE_UNSPECIFIED)
            return
        }
        val sf = surface ?: return // opens when the surface arrives
        val s = Session(restingUs)
        session = s
        val prefs = prefLines(params)
        val sidecars = sidecarLines(item)
        val startPaused = !playWhenReady
        opener.execute {
            val caps = DeviceCaps.lines(app)
            // A session made ready on the title page: no connecting, opening or seeking.
            val warm = if (NativePlayer.loaded) HeadStart.take(uri.toString()) else 0L
            val hdr = if (warm != 0L) emptyArray() else runCatching { headers(uri) }.getOrDefault(emptyList()).toTypedArray()
            // Under the session's lock, so a close (the surface going away) either stops this
            // open or finds its handle to close: never a player left drawing on a dead surface.
            val h = synchronized(s) {
                if (s.closed || !NativePlayer.loaded) {
                    if (warm != 0L) NativePlayer.headStartClose(warm)
                    0L
                } else if (warm != 0L) {
                    NativePlayer.openPrepared(warm, sf, caps, s, s.startUs, prefs, sidecars)
                } else {
                    NativePlayer.open(uri.toString(), hdr, sf, caps, s, s.startUs, prefs, sidecars)
                }.also {
                    s.native = it
                    if (uiTelemetryEnabled && it != 0L) runCatching { NativePlayer.uiEvent(it, "ui_telemetry", "") }
                    // The Rust player starts out playing; told at once, it never makes a sound first.
                    if (startPaused && it != 0L) NativePlayer.pause(it)
                }
            }
            main.post { opened(s, h) }
        }
    }

    private fun opened(s: Session, h: Long) {
        if (session !== s || s.closed) return // closeSession closed it
        if (h == 0L) {
            val why = if (NativePlayer.loaded) "couldn't start" else "not installed on this device"
            reportNoEngine(why)
            fail(why, PlaybackException.ERROR_CODE_FAILED_RUNTIME_CHECK)
            return
        }
        s.handle = h
        main.removeCallbacks(diagTick)
        main.postDelayed(diagTick, DIAG_EVERY_MS)
        vsync.start()
        if (s.videoFps > 0f) applyFrameRate(surface, s.videoFps)
        applyVolume()
        s.pendingSeekUs?.let { NativePlayer.seek(h, it, false) }
        s.pendingSeekUs = null
        applyPlay()
        applySelection(s.openedWith)
        invalidateState()
    }

    // ---------- play, volume and audio focus ----------

    /** Plays or holds the Rust player: playWhenReady, unless audio focus says hold. */
    private fun applyPlay() {
        noisy.listen(playWhenReady && !released)
        val h = session?.handle?.takeIf { it != 0L }
        if (h != null) {
            if (playWhenReady && !focus.suppressed && focus.acquire()) NativePlayer.play(h) else NativePlayer.pause(h)
        }
        vsync.updatePlaying()
    }

    private val vsync = VsyncTracker()

    /**
     * Tracks live display refresh rate changes (e.g. 60 Hz <-> 24p mode switches) and lightly
     * samples Choreographer vsync phase timestamps (on open, display change, and every ~2 s while
     * playing — never per frame) so the Rust player can snap frame release times to the vsync grid.
     */
    private inner class VsyncTracker : DisplayManager.DisplayListener {
        private val dm: DisplayManager? = app.getSystemService(DisplayManager::class.java)
        private var listening = false
        private var sampling = false
        private var framePending = false
        private var periodNs = 0L

        private val frameCallback = Choreographer.FrameCallback { frameTimeNanos ->
            framePending = false
            if (!listening || released) return@FrameCallback
            val h = session?.handle?.takeIf { it != 0L } ?: return@FrameCallback
            val p = periodNs.takeIf { it > 0L } ?: readPeriodNs().also { periodNs = it }
            NativePlayer.nativeSetVsync(h, p, frameTimeNanos)
        }

        private val periodicSample: Runnable = object : Runnable {
            override fun run() {
                if (!sampling || !listening || released) return
                sampleNow()
                main.postDelayed(this, VSYNC_SAMPLE_INTERVAL_MS)
            }
        }

        fun start() {
            if (!listening) {
                dm?.registerDisplayListener(this, main)
                listening = true
            }
            val p = readPeriodNs()
            if (p > 0L) {
                periodNs = p
                session?.handle?.takeIf { it != 0L }?.let { NativePlayer.nativeSetVsync(it, p, 0L) }
            }
            sampleNow()
            updatePlaying()
        }

        fun stop() {
            if (sampling) {
                sampling = false
                main.removeCallbacks(periodicSample)
            }
            if (framePending) {
                framePending = false
                runCatching { Choreographer.getInstance().removeFrameCallback(frameCallback) }
            }
            if (listening) {
                listening = false
                runCatching { dm?.unregisterDisplayListener(this) }
            }
            periodNs = 0L
        }

        fun updatePlaying() {
            val want = listening && !released && playWhenReady && !focus.suppressed &&
                (session?.handle?.let { it != 0L } == true)
            if (want == sampling) return
            sampling = want
            if (want) {
                // Resuming: the last sample may be long stale, so take one at once.
                sampleNow()
                main.postDelayed(periodicSample, VSYNC_SAMPLE_INTERVAL_MS)
            } else {
                main.removeCallbacks(periodicSample)
            }
        }

        private fun sampleNow() {
            if (!listening || framePending || released) return
            if (session?.handle?.takeIf { it != 0L } == null) return
            framePending = true
            runCatching { Choreographer.getInstance().postFrameCallback(frameCallback) }
                .onFailure { framePending = false }
        }

        private fun readPeriodNs(): Long {
            val d = dm?.getDisplay(Display.DEFAULT_DISPLAY)
            val hz = d?.refreshRate?.takeIf { it.isFinite() && it > 1f } ?: return 0L
            return (1_000_000_000.0 / hz.toDouble() + 0.5).toLong()
        }

        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}

        override fun onDisplayChanged(displayId: Int) {
            if (displayId != Display.DEFAULT_DISPLAY || !listening || released) return
            val p = readPeriodNs()
            if (p > 0L) {
                val changed = p != periodNs
                periodNs = p
                session?.handle?.takeIf { it != 0L }?.let {
                    NativePlayer.nativeSetVsync(it, p, if (changed) -1L else 0L)
                }
                sampleNow()
            }
        }
    }

    private val noisy = Noisy()

    /**
     * Headphones or a Bluetooth speaker going away pauses, as ExoPlayer does: the sound would
     * otherwise jump to the TV's own speakers. Listened for only while playing.
     */
    private inner class Noisy : BroadcastReceiver() {
        private var on = false

        fun listen(want: Boolean) {
            if (want == on) return
            on = want
            if (want) app.registerReceiver(this, IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY), null, main)
            else runCatching { app.unregisterReceiver(this) }
        }

        override fun onReceive(context: Context, intent: Intent) {
            if (released || !playWhenReady || intent.action != AudioManager.ACTION_AUDIO_BECOMING_NOISY) return
            playWhenReady = false
            playReason = Player.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_BECOMING_NOISY
            applyPlay()
            invalidateState()
        }
    }

    private fun applyVolume() {
        val h = session?.handle?.takeIf { it != 0L } ?: return
        NativePlayer.setVolume(h, if (focus.ducked) volume * DUCKED else volume)
    }

    private val focus = Focus()

    /**
     * Audio focus, handled the way ExoPlayer does: playing asks for it. Another app taking it for
     * good pauses; taking it for a moment (an assistant answering) holds playback until it comes
     * back; asking to duck lowers the volume meanwhile.
     */
    private inner class Focus : AudioManager.OnAudioFocusChangeListener {
        private val am: AudioManager? = app.getSystemService(AudioManager::class.java)
        private val request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build(),
            )
            .setOnAudioFocusChangeListener(this, main)
            .build()
        private var held = false
        var suppressed = false
            private set
        var ducked = false
            private set

        /** Holds focus (asking if needed); false while another app keeps it. */
        fun acquire(): Boolean {
            if (!held) held = am?.requestAudioFocus(request) != AudioManager.AUDIOFOCUS_REQUEST_FAILED
            return held
        }

        fun abandon() {
            if (held) am?.abandonAudioFocusRequest(request)
            held = false
            suppressed = false
            ducked = false
        }

        override fun onAudioFocusChange(change: Int) {
            if (released) return
            when (change) {
                AudioManager.AUDIOFOCUS_GAIN -> {
                    suppressed = false
                    ducked = false
                }
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> suppressed = true
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> ducked = true
                AudioManager.AUDIOFOCUS_LOSS -> {
                    abandon()
                    playWhenReady = false
                    playReason = Player.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_FOCUS_LOSS
                }
                else -> return
            }
            applyPlay()
            applyVolume()
            invalidateState()
        }
    }

    private fun closeSession() {
        val s = session ?: return
        vsync.stop()
        restingUs = positionUs()
        session = null
        val h = synchronized(s) {
            s.closed = true
            s.native.also { s.native = 0L }
        }
        s.handle = 0L
        networkTrouble = false
        filmLate = false
        tooHeavy = false
        savedUntilMs = null
        main.removeCallbacks(diagTick)
        // The attempt's last report, saying how it ended, while the Rust player can still tell.
        reportDiag(h, closing = true)
        // Returns once the decoders have let go of the surface (quick: it never waits on the network).
        if (h != 0L) NativePlayer.close(h)
        applyFrameRate(surface, 0f)
        cues = CueGroup.EMPTY_TIME_ZERO
    }

    private fun fail(message: String, code: Int) {
        closeSession()
        error = PlaybackException("Core Player: $message", null, code)
        invalidateState()
    }

    /** The Rust player reached the end of this item: on to the next, or stop there. */
    private fun finished() {
        if (index + 1 < items.size) {
            autoAdvanced = true
            moveTo(index + 1, 0)
        } else {
            ended = true
        }
    }

    // ---------- tracks ----------

    /** Applies what the app picked (overrides, subtitles on or off) to the playing file. */
    private fun applySelection(before: TrackSelectionParameters) {
        val s = session ?: return
        if (s.handle == 0L) return
        val t = s.tracks ?: return
        val p = params
        val audio = p.overrides.values.firstOrNull { it.type == C.TRACK_TYPE_AUDIO }?.let { t.idOf(it.mediaTrackGroup) }
        if (audio != null && audio != s.audio) {
            NativePlayer.selectAudio(s.handle, audio)
            s.audio = audio
        }
        val textOff = C.TRACK_TYPE_TEXT in p.disabledTrackTypes
        val wasOff = C.TRACK_TYPE_TEXT in before.disabledTrackTypes
        val override = p.overrides.values.firstOrNull { it.type == C.TRACK_TYPE_TEXT }?.let { t.idOf(it.mediaTrackGroup) }
        val text = when {
            textOff -> -1
            override != null -> override
            // Turned back on without naming a track: the preferred language's.
            wasOff && s.text == -1 -> p.preferredTextLanguages.firstNotNullOfOrNull { t.byLanguage(C.TRACK_TYPE_TEXT, it)?.id }
            else -> null
        }
        if (text != null && text != s.text) {
            NativePlayer.selectSubtitle(s.handle, text)
            s.text = text
            if (text == -1) cues = CueGroup.EMPTY_TIME_ZERO
        }
    }

    // ---------- Rust player events ----------

    private fun event(s: Session, kind: Int, j: JSONObject) {
        when (kind) {
            EV_OPENED -> {
                s.durationUs = if (j.isNull("duration")) C.TIME_UNSET else j.getLong("duration")
                s.tracks = CoreTracks(j)
                s.video = j.idOr("video")
                s.audio = j.idOr("audio")
                s.text = j.idOr("text")
                s.videoFps = videoFpsFrom(j, s.video)
                applyFrameRate(surface, s.videoFps)
                applySelection(s.openedWith)
            }
            EV_PHASE -> {
                s.phase = j.optString("phase")
                when (s.phase) {
                    "ended" -> finished()
                    "failed" -> {
                        val (k, m) = s.lastError ?: ("" to "stopped")
                        fail(m, errorCode(k))
                        return
                    }
                }
            }
            EV_VIDEO_SIZE -> {
                val w = j.optInt("width")
                val h = j.optInt("height")
                if (w > 0 && h > 0) videoSize = VideoSize(w, h, j.optDouble("aspect", 1.0).toFloat().takeIf { it > 0f } ?: 1f)
            }
            EV_FIRST_FRAME -> {
                firstFrame = true
                // Startup timing reaches the server at once, not at the next tick.
                if (!s.reportedStart) {
                    s.reportedStart = true
                    reportDiag(s.handle, closing = false)
                }
            }
            EV_NETWORK -> {
                networkTrouble = j.optBoolean("trouble")
                filmLate = j.optBoolean("film_late")
                tooHeavy = j.optBoolean("too_heavy")
                savedUntilMs = if (j.isNull("saved_until_ms")) null else j.optLong("saved_until_ms")
            }
            EV_ERROR -> s.lastError = j.optString("kind") to j.optString("message")
            EV_TRACKS -> {
                s.audio = j.idOr("audio")
                s.text = j.idOr("text")
            }
            else -> return
        }
        invalidateState()
    }

    private fun JSONObject.idOr(key: String): Int = if (isNull(key)) -1 else optInt(key, -1)

    private fun videoFpsFrom(opened: JSONObject, videoId: Int): Float {
        if (videoId < 0) return 0f
        val arr = opened.optJSONArray("tracks") ?: return 0f
        for (i in 0 until arr.length()) {
            val t = arr.optJSONObject(i) ?: continue
            if (t.optInt("id", -1) == videoId && !t.isNull("fps")) {
                val fps = t.optDouble("fps", 0.0).toFloat()
                return if (fps.isFinite() && fps > 0f) fps else 0f
            }
        }
        return 0f
    }

    private fun errorCode(kind: String): Int = when (kind) {
        "io", "http" -> PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED
        "malformed" -> PlaybackException.ERROR_CODE_PARSING_CONTAINER_MALFORMED
        "unsupported" -> PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED
        "platform" -> PlaybackException.ERROR_CODE_DECODER_INIT_FAILED
        else -> PlaybackException.ERROR_CODE_UNSPECIFIED
    }

    /**
     * One Rust player instance playing one item. The Rust player calls it from its own threads; everything
     * it hears is handed to the main thread and dropped if this session has been closed since.
     */
    private inner class Session(val startUs: Long) : Bridge {
        /** Both guarded by the session's lock. */
        @Volatile var closed = false
        var native = 0L
        /** The handle in use (main thread), set once the session is set up. */
        var handle = 0L
        var phase = "opening"
        var reportedStart = false
        var durationUs = C.TIME_UNSET
        var tracks: CoreTracks? = null
        var video = -1
        var videoFps = 0f
        var audio = -1
        var text = -1
        var pendingSeekUs: Long? = null
        var lastError: Pair<String, String>? = null
        val snap = LongArray(7)
        /** The selection the Rust player was opened with: a change made while it opened applies after. */
        val openedWith = params

        override fun openAudio(encoding: Int, sampleRate: Int, channels: Int): AudioOut? =
            AudioOut.open(encoding, sampleRate, channels)

        override fun onEvent(kind: Int, json: String) {
            if (closed) return
            val j = runCatching { JSONObject(json) }.getOrNull() ?: return
            main.post { if (session === this && !closed) event(this, kind, j) }
        }

        override fun onCues(json: String, bitmaps: Array<IntArray>?) {
            if (closed) return
            val g = CoreCues.parse(json, bitmaps) // bitmaps are built here, off the main thread
            main.post {
                if (session === this && !closed) {
                    cues = g
                    invalidateState()
                }
            }
        }
    }

    private fun done(): ListenableFuture<*> = Futures.immediateVoidFuture()

    companion object {
        /** In the error for an address without a port, so the app can put it in its own words. */
        const val NO_PLAY_PORT = "no port to play from"

        /** Volume while another app asks us to duck (ExoPlayer's 0.2). */
        private const val DUCKED = 0.2f
        /** How often Choreographer refreshes vsync phase while playing (avoids per-frame overhead). */
        private const val VSYNC_SAMPLE_INTERVAL_MS = 2_000L
        /** How often a playing session's diagnostics go to the server. */
        private const val DIAG_EVERY_MS = 30_000L

        private const val EV_OPENED = 1
        private const val EV_PHASE = 2
        private const val EV_VIDEO_SIZE = 3
        private const val EV_FIRST_FRAME = 4
        private const val EV_NETWORK = 6
        private const val EV_ERROR = 7
        private const val EV_TRACKS = 8

        private val COMMANDS = Player.Commands.Builder().addAll(
            Player.COMMAND_PLAY_PAUSE,
            Player.COMMAND_PREPARE,
            Player.COMMAND_STOP,
            Player.COMMAND_RELEASE,
            Player.COMMAND_SEEK_TO_DEFAULT_POSITION,
            Player.COMMAND_SEEK_IN_CURRENT_MEDIA_ITEM,
            Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM,
            Player.COMMAND_SEEK_TO_PREVIOUS,
            Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM,
            Player.COMMAND_SEEK_TO_NEXT,
            Player.COMMAND_SEEK_TO_MEDIA_ITEM,
            Player.COMMAND_SEEK_BACK,
            Player.COMMAND_SEEK_FORWARD,
            Player.COMMAND_SET_MEDIA_ITEM,
            Player.COMMAND_CHANGE_MEDIA_ITEMS,
            Player.COMMAND_GET_CURRENT_MEDIA_ITEM,
            Player.COMMAND_GET_TIMELINE,
            Player.COMMAND_GET_METADATA,
            Player.COMMAND_GET_TRACKS,
            Player.COMMAND_SET_TRACK_SELECTION_PARAMETERS,
            Player.COMMAND_SET_VIDEO_SURFACE,
            Player.COMMAND_GET_TEXT,
            Player.COMMAND_GET_VOLUME,
            Player.COMMAND_SET_VOLUME,
        ).build()

        /** The app's language choices as the Rust player reads them when it picks tracks for a file. */
        fun prefLines(p: TrackSelectionParameters): Array<String> {
            val textOff = C.TRACK_TYPE_TEXT in p.disabledTrackTypes
            val audio = p.preferredAudioLanguages.ifEmpty { listOf("en") }
            val text = p.preferredTextLanguages
            return arrayOf(
                "audio=" + audio.joinToString(","),
                "subs=" + text.joinToString(","),
                "subson=" + if (!textOff && text.isNotEmpty()) "1" else "0",
                // Neither picked nor turned off (a first open): the file's default track shows.
                // Turned off, subtitles stay off.
                "subsdef=" + if (!textOff && text.isEmpty()) "1" else "0",
                "pass=1",
            )
        }

        /** An item's subtitle files as the Rust player takes them: "uri|mime|language|label|forced|sdh". */
        fun sidecarLines(item: MediaItem): Array<String> =
            item.localConfiguration?.subtitleConfigurations.orEmpty().map {
                val sdh = it.roleFlags and C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND != 0
                val forced = it.selectionFlags and C.SELECTION_FLAG_FORCED != 0
                listOf(it.uri.toString(), it.mimeType.orEmpty(), it.language.orEmpty(), it.label.orEmpty().replace('|', '/'),
                    if (forced) "1" else "0", if (sdh) "1" else "0").joinToString("|")
            }.toTypedArray()
    }
}
