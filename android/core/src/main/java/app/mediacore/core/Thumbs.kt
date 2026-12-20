package app.mediacore.core

import android.content.Context
import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.Request
import java.io.File
import java.io.RandomAccessFile

/**
 * The scrub pictures of what's playing (the server's thumbs.rs makes them). The whole file is
 * downloaded once and pictures are read out of it locally, so scrubbing never waits on the network.
 *
 * An `MCT2` strip also gives each picture's exact time (a real keyframe): a scrub released on a
 * picture lands on it ([landing]). An `MCT1` strip has a picture every [stepMs].
 */
class ThumbStore(ctx: Context, private val scope: CoroutineScope) {
    private val dir = File(ctx.cacheDir, "thumbs").apply { mkdirs() }
    private val reader = Dispatchers.IO.limitedParallelism(1)
    private val cache = LruCache<Int, ImageBitmap>(32)
    private val wanted = LinkedHashSet<Int>() // newest last
    private var decoding = false
    private var version by mutableIntStateOf(0) // a picture arrived
    private var raf: RandomAccessFile? = null // accessed only on [reader]
    private var offsets = LongArray(0) // accessed on Main for bounds, passed to [reader]
    private var pts: LongArray? = null // µs of each picture (MCT2), sorted
    private var every = 10
    private var thumbCount = 0
    private var id = ""
    private var count = 0
    private var job: Job? = null

    var ready by mutableStateOf(false)
        private set

    val stepMs: Long get() = every * 1000L

    /** Switches to a video. [eager]: fetch its pictures soon; otherwise on the first [ensure]. */
    fun load(id: String, count: Int, eager: Boolean) {
        if (id == this.id) return
        this.id = id
        this.count = count
        close()
        if (count <= 0) return
        val f = file()
        if (f.exists()) job = scope.launch { open(f) }
        else if (eager) job = scope.launch { delay(1000); fetch(f) } // right after the film starts
    }

    /** Scrubbing has begun: if the pictures aren't here yet, get them now. */
    fun ensure() {
        if (ready || count <= 0 || job?.isActive == true) return
        job = scope.launch { fetch(file()) }
    }

    /** The picture nearest [ms], or null while it's being read (it then redraws whoever asked) or outside a partial strip's range. */
    fun at(ms: Long): ImageBitmap? {
        version
        if (!ready || thumbCount <= 0) return null
        val i = slotOrNull(ms) ?: return null
        cache.get(i)?.let { return it }
        request(i)
        return null
    }

    /** The closest picture to [ms] already in memory, up to 3 steps away; never reads the file. A stand-in while the exact one is read. */
    fun near(ms: Long): ImageBitmap? {
        version
        if (!ready || thumbCount <= 0) return null
        val i = slotOrNull(ms) ?: return null
        for (d in 1..3) {
            cache.get(i - d)?.let { return it }
            cache.get(i + d)?.let { return it }
        }
        return null
    }

    /** Pre-decodes the neighbor frames around [ms] so a 7-frame filmstrip never flashes empty. */
    fun prefetch(ms: Long) {
        if (!ready || thumbCount <= 0) return
        val center = slotOrNull(ms) ?: return
        for (d in listOf(-3, 3, -2, 2, -1, 1, 0)) { // newest is read first: the center, then its neighbors
            val i = center + d
            if (i in 0 until thumbCount && cache.get(i) == null) request(i)
        }
    }

    /**
     * Where a scrub should land when the picture shown is the one for [ms] (as [at] picks it): that picture's
     * own time, in ms. Null when the strip doesn't know its pictures' times (MCT1) or [ms] is outside a partial strip.
     */
    fun landing(ms: Long): Long? {
        val p = pts ?: return null
        if (!ready || thumbCount <= 0) return null
        val i = slotOrNull(ms) ?: return null
        // Up to the next ms: a keyframe seek lands on the keyframe at or before it, this one.
        return (p[i] + 999) / 1000
    }

    /**
     * The picture shown for [ms]: the one nearest it in time (MCT2), else the one of its step.
     * For MCT2 strips (including partial strips from in-progress checkpoints), returns null when
     * the nearest available frame is more than 30 s away so scrubbing past the covered range
     * never shows a misleading stale picture.
     */
    private fun slotOrNull(ms: Long): Int? {
        val p = pts ?: return (ms / 1000 / every).toInt().coerceIn(0, thumbCount - 1)
        val us = ms * 1000
        var i = p.binarySearch(us)
        val idx = if (i >= 0) {
            i.coerceIn(0, thumbCount - 1)
        } else {
            i = -i - 1 // the first after
            when {
                i <= 0 -> 0
                i >= thumbCount -> thumbCount - 1
                us - p[i - 1] <= p[i] - us -> i - 1
                else -> i
            }
        }
        val maxGapUs = maxOf(30_000_000L, every * 3_000_000L)
        return if (kotlin.math.abs(p[idx] - us) <= maxGapUs) idx else null
    }

    private fun request(i: Int) {
        wanted.remove(i)
        wanted.add(i)
        if (wanted.size > 12) wanted.remove(wanted.first()) // scrubbing outran us: skip the old ones
        if (decoding) return
        decoding = true
        scope.launch {
            while (wanted.isNotEmpty()) {
                val next = wanted.last()
                wanted.remove(next)
                val forId = id
                val offs = offsets
                val pic = withContext(reader) { runCatching { decode(next, offs) }.getOrNull() }
                if (pic != null && forId == id) {
                    cache.put(next, pic)
                    version++
                }
            }
            decoding = false
        }
    }

    private fun decode(i: Int, offs: LongArray): ImageBitmap? {
        val r = raf ?: return null
        if (i < 0 || i + 1 >= offs.size) return null
        val len = (offs[i + 1] - offs[i]).toInt()
        if (len <= 0) return null
        val b = ByteArray(len)
        r.seek(offs[i])
        r.readFully(b)
        return BitmapFactory.decodeByteArray(b, 0, b.size)?.asImageBitmap()
    }

    private fun file() = File(dir, "$id-$count.v2.bin")

    private suspend fun fetch(f: File) {
        val base = Api.base
        if (base.isEmpty()) return
        val part = File(f.path + ".part")
        val ok = withContext(Dispatchers.IO) {
            runCatching {
                val call = Api.http.newCall(Request.Builder().url("$base/api/v1/thumbs/$id?v=2").build())
                coroutineContext[Job]?.invokeOnCompletion { if (it != null) call.cancel() }
                call.execute().use { r ->
                    if (!r.isSuccessful) error("HTTP ${r.code}")
                    part.outputStream().use { out -> r.body!!.byteStream().copyTo(out) }
                }
                if (!part.renameTo(f)) error("rename failed")
                // only the last few videos stay on the device
                dir.listFiles { x -> x.name.endsWith(".bin") }?.sortedByDescending { it.lastModified() }?.drop(6)?.forEach { it.delete() }
            }.onFailure { part.delete() }.isSuccess
        }
        if (ok) open(f)
    }

    private suspend fun open(f: File) {
        val forId = id
        val opened = withContext(reader) {
            var r: RandomAccessFile? = null
            runCatching {
                r = RandomAccessFile(f, "r")
                val magic = String(ByteArray(4).also { r!!.readFully(it) })
                check(magic == "MCT1" || magic == "MCT2")
                val secs = r!!.readInt()
                val n = r!!.readInt()
                check(n > 0)
                val offs = LongArray(n + 1) { r!!.readLong() }
                val times = if (magic == "MCT2") LongArray(n) { r!!.readLong() } else null
                runCatching { raf?.close() }
                raf = r
                Triple(secs, offs, times)
            }.onFailure { runCatching { r?.close() } }.getOrNull()
        } ?: return
        if (forId != id) { withContext(reader) { runCatching { raf?.close() }; raf = null }; return }
        every = opened.first.coerceAtLeast(1)
        offsets = opened.second
        pts = opened.third
        thumbCount = (offsets.size - 1).coerceAtLeast(0)
        ready = thumbCount > 0
    }

    private fun close() {
        job?.cancel()
        ready = false
        thumbCount = 0
        pts = null
        wanted.clear()
        cache.evictAll()
        // Close non-cancellably on reader so an immediate `scope.cancel()` in Activity.release() never leaks the FD.
        CoroutineScope(reader).launch { runCatching { raf?.close() }; raf = null }
    }

    fun release() {
        id = ""
        close()
    }
}
