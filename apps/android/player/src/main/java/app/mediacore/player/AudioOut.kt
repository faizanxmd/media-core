package app.mediacore.player

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTimestamp
import android.media.AudioTrack
import java.nio.ByteBuffer

/**
 * One AudioTrack, fed by the Rust player's audio lane. The Rust player copies each chunk into
 * [buffer] and calls [write] with its size; position comes back through [playedUs].
 *
 * Compressed encodings (DD+, DD, DTS) go to the TV untouched: its own decoder plays them.
 */
class AudioOut private constructor(
    private val track: AudioTrack,
    private val rate: Int,
    /** PCM: the head position counts frames. Compressed, it counts bytes (frame size 1). */
    private val pcm: Boolean,
    capacity: Int,
) {
    private val buf: ByteBuffer = ByteBuffer.allocateDirect(capacity)
    private val ts = AudioTimestamp()
    /** Frames counted by the track before our last flush; positions are relative to it. */
    private var base = 0L
    /** The head right after our last flush: a count far below it was reset to 0 since. */
    private var flushHead = 0L
    /** When we last flushed: a timestamp from before it describes the old stream. */
    private var flushedAt = 0L
    /** When playing last started, and the last hardware timestamp since the flush. */
    private var playingSince = 0L
    private var lastFrames = 0L
    private var lastAt = 0L
    /** Estimated output latency (µs), subtracted when falling back to playbackHeadPosition. */
    private val latencyUs: Long = if (pcm) estimateLatencyUs(track, rate) else 0L
    @Volatile private var at = 0L

    fun buffer(): ByteBuffer = buf

    /** Writes the first [size] bytes of [buffer] without blocking; returns bytes taken (< 0: error). */
    fun write(size: Int, ptsUs: Long): Int {
        buf.position(0).limit(size)
        val n = track.write(buf, size, AudioTrack.WRITE_NON_BLOCKING)
        buf.clear()
        return n
    }

    fun play() {
        if (track.playState != AudioTrack.PLAYSTATE_PLAYING) {
            track.play()
            playingSince = System.nanoTime()
        }
    }

    fun pause() {
        if (track.playState == AudioTrack.PLAYSTATE_PLAYING) track.pause()
    }

    fun flush() {
        val before = track.playbackHeadPosition.toLong() and 0xFFFFFFFFL
        track.pause()
        track.flush()
        val after = track.playbackHeadPosition.toLong() and 0xFFFFFFFFL
        // Most devices reset the head to 0 on flush; some keep counting.
        base = if (after == 0L) 0L else maxOf(before, after)
        flushHead = after
        flushedAt = System.nanoTime()
        playingSince = 0L
        lastFrames = 0L
        lastAt = 0L
    }

    /**
     * Microseconds heard since the last flush, or -1 before the hardware reports. The time of
     * that report (System.nanoTime) is then read with [playedAtNs].
     */
    fun playedUs(): Long {
        val oneSec = rate.toLong()
        // Some TVs keep returning the timestamp from before a flush until the new sound is
        // playing; taken as is, it would make the clock jump by everything played before.
        // One from before a pause is stale the same way: it would make the sound heard look
        // short by the whole pause. (The 32-bit head wraps after 24 h at 48 kHz: never within
        // one session.)
        if (track.getTimestamp(ts) && ts.nanoTime > flushedAt && ts.nanoTime > playingSince) {
            // Some TVs reset the count late, when playing starts again after the flush: only
            // treat it as a reset when the head was well past 1 s at flush and is now back
            // under 1 s (a timestamp merely trailing flushHead by HAL latency is not a reset).
            if (base > 0L && flushHead > oneSec && ts.framePosition < oneSec) base = 0L
            val frames = ts.framePosition - base
            if (frames < 0) return -1
            at = ts.nanoTime
            lastFrames = frames
            lastAt = at
            return frames * 1_000_000L / rate
        }
        if (lastAt > playingSince) {
            // A report missed while playing: the last real timestamp still holds (the Rust player
            // carries it forward). The head position runs ahead by the output's latency, and
            // switching to it would jolt the clock.
            at = lastAt
            return lastFrames * 1_000_000L / rate
        }
        if (lastAt > 0L || !pcm) {
            // Just resumed after a pause on a track that previously delivered hardware
            // timestamps: wait for a fresh one rather than falling back to the head estimate.
            // (Compressed, the head counts bytes, not frames: only timestamps tell the time.)
            return -1
        }
        // PCM before any real hardware timestamp has arrived: wait for HEAD_FALLBACK_NS so
        // working outputs start cleanly on their first real AudioTimestamp (never 50-200 ms
        // ahead), then fall back to latency-compensated playbackHeadPosition for HALs that
        // never report AudioTimestamp.
        val now = System.nanoTime()
        if (playingSince == 0L || now - playingSince < HEAD_FALLBACK_NS) {
            return -1
        }
        val head = track.playbackHeadPosition.toLong() and 0xFFFFFFFFL
        if (base > 0L && flushHead > oneSec && head < oneSec) base = 0L
        val frames = head - base
        if (frames <= 0) return -1
        val us = frames * 1_000_000L / rate - latencyUs
        if (us <= 0) return -1
        at = now
        return us
    }

    fun playedAtNs(): Long = at

    fun setVolume(v: Float) {
        track.setVolume(v)
    }

    fun release() {
        runCatching { track.pause(); track.flush() }
        track.release()
    }

    companion object {
        /**
         * Grace period after [play] to wait for a real hardware [AudioTimestamp] before falling
         * back to latency-compensated [AudioTrack.getPlaybackHeadPosition]. Long enough for
         * normal HALs to report first, short enough to beat the Rust player's 800 ms start grace.
         */
        private const val HEAD_FALLBACK_NS = 400_000_000L
        private const val DEFAULT_PCM_LATENCY_US = 80_000L

        private val getLatencyMethod = runCatching {
            AudioTrack::class.java.getMethod("getLatency")
        }.getOrNull()

        /**
         * Estimated PCM output latency (µs) behind [AudioTrack.getPlaybackHeadPosition], used only
         * when [AudioTrack.getTimestamp] never reports. AudioTrack.getLatency() (hidden, read by
         * reflection) includes the track's own buffer, already drained past the head, so that
         * part is subtracted.
         */
        private fun estimateLatencyUs(track: AudioTrack, rate: Int): Long {
            val rawMs = runCatching {
                (getLatencyMethod?.invoke(track) as? Int)?.toLong()
            }.getOrNull()
            if (rawMs != null && rawMs in 1L..5_000L && rate > 0) {
                val bufUs = track.bufferSizeInFrames.toLong() * 1_000_000L / rate
                val halUs = rawMs * 1_000L - bufUs
                if (halUs in 1L..1_000_000L) return halUs
            }
            return DEFAULT_PCM_LATENCY_US
        }

        private val attrs: AudioAttributes = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
            .build()

        fun format(encoding: Int, rate: Int, channels: Int): AudioFormat = AudioFormat.Builder()
            .setEncoding(encoding)
            .setSampleRate(rate)
            .setChannelMask(channelMask(channels))
            .build()

        fun channelMask(n: Int): Int = when (n) {
            1 -> AudioFormat.CHANNEL_OUT_MONO
            2 -> AudioFormat.CHANNEL_OUT_STEREO
            3 -> AudioFormat.CHANNEL_OUT_STEREO or AudioFormat.CHANNEL_OUT_FRONT_CENTER
            4 -> AudioFormat.CHANNEL_OUT_QUAD
            5 -> AudioFormat.CHANNEL_OUT_QUAD or AudioFormat.CHANNEL_OUT_FRONT_CENTER
            6 -> AudioFormat.CHANNEL_OUT_5POINT1
            7 -> AudioFormat.CHANNEL_OUT_5POINT1 or AudioFormat.CHANNEL_OUT_BACK_CENTER
            8 -> AudioFormat.CHANNEL_OUT_7POINT1_SURROUND
            else -> AudioFormat.CHANNEL_OUT_STEREO
        }

        /** Highest bitrate each compressed encoding can reach, for sizing the track's buffer. */
        private fun maxBitrate(encoding: Int): Int = when (encoding) {
            AudioFormat.ENCODING_AC3 -> 640_000
            AudioFormat.ENCODING_E_AC3, AudioFormat.ENCODING_E_AC3_JOC -> 6_144_000
            AudioFormat.ENCODING_DTS -> 1_536_000
            AudioFormat.ENCODING_DTS_HD -> 18_000_000
            AudioFormat.ENCODING_DOLBY_TRUEHD -> 24_500_000
            else -> 0
        }

        fun open(encoding: Int, rate: Int, channels: Int): AudioOut? = runCatching {
            val fmt = format(encoding, rate, channels)
            val mask = channelMask(channels)
            val min = AudioTrack.getMinBufferSize(rate, mask, encoding).coerceAtLeast(1)
            val pcm = encoding == AudioFormat.ENCODING_PCM_16BIT || encoding == AudioFormat.ENCODING_PCM_FLOAT
            // A quarter second of sound: enough to ride out a busy moment, short enough to pause crisply.
            val size = if (pcm) {
                val bytesPerFrame = channels * (if (encoding == AudioFormat.ENCODING_PCM_FLOAT) 4 else 2)
                maxOf(min * 2, rate / 4 * bytesPerFrame)
            } else {
                maxOf(min * 2, maxBitrate(encoding) / 8 / 4)
            }
            val track = AudioTrack.Builder()
                .setAudioAttributes(attrs)
                .setAudioFormat(fmt)
                .setBufferSizeInBytes(size)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
            if (track.state != AudioTrack.STATE_INITIALIZED) {
                track.release()
                null
            } else {
                // One write never needs more than the biggest frame: 64 KiB covers DTS-HD MA too.
                AudioOut(track, rate, pcm, maxOf(64 * 1024, size))
            }
        }.getOrNull()

        /** Can [encoding] go to the output compressed (passthrough)? */
        fun canPassThrough(encoding: Int, rate: Int, channels: Int): Boolean = runCatching {
            if (android.os.Build.VERSION.SDK_INT >= 29) {
                AudioTrack.isDirectPlaybackSupported(format(encoding, rate, channels), attrs)
            } else {
                false
            }
        }.getOrDefault(false)
    }
}
