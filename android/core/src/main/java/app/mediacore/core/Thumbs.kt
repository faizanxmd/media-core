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
    private var index by mutableStateOf(ScrubIndex(10_000, 0, null))
    private val unavailable = mutableSetOf<Int>()
    private var id = ""
    private var count = 0
    private var partial = false
    private var checkedMissing = false
    private var job: Job? = null

    val stepMs: Long get() = index.stepMs

    /** Switches to a video. [eager]: fetch its pictures soon; otherwise on the first [ensure]. */
    fun load(id: String, count: Int, eager: Boolean, partial: Boolean = false) {
        if (id == this.id && count == this.count && partial == this.partial) return
        this.id = id
        this.count = count
        this.partial = partial
        checkedMissing = false
        close()
        if (count <= 0) return
        val f = file()
        if (!partial && f.exists()) job = scope.launch { open(f) }
        else if (eager) job = scope.launch { delay(1000); fetch(f) } // right after the film starts
    }

    /** Scrubbing has begun: if the pictures aren't here yet, get them now. */
    fun ensure(scrubbing: Boolean = false) {
        if (id.isEmpty() || offsets.isNotEmpty() || job?.isActive == true) return
        // An item queued before preparation completed may still list zero frames.
        // Check once on an actual scrub, never on every tap or during startup.
        if (count <= 0) {
            if (!scrubbing || checkedMissing) return
            checkedMissing = true
        }
        job = scope.launch { fetch(file()) }
    }

    // A black frame still has coverage. Fetching that same keyframe live would
    // spend bandwidth to reproduce the fade. Show the time for that slot instead.
    fun covers(ms: Long): Boolean = index.slot(ms) != null

    fun at(ms: Long): ImageBitmap? {
        version
        val i = index.slot(ms) ?: return null
        cache.get(i)?.let { return it }
        request(i)
        return null
    }

    fun prefetch(ms: Long) {
        for (d in listOf(-3, 3, -2, 2, -1, 1, 0)) {
            val i = index.slot(ms + d * stepMs) ?: continue
            if (cache.get(i) == null) request(i)
        }
    }

    /** Only snap to a picture we can actually show. */
    fun landing(ms: Long): Long? {
        version
        val i = index.slot(ms) ?: return null
        if (cache.get(i) == null) return null
        return index.landingMs(i)
    }

    private fun request(i: Int) {
        if (i in unavailable) return
        wanted.remove(i)
        wanted.add(i)
        if (wanted.size > 12) wanted.remove(wanted.first()) // scrubbing outran us: skip the old ones
        if (decoding) return
        decoding = true
        scope.launch {
            while (wanted.isNotEmpty()) {
                val next = wanted.last()
                wanted.remove(next)
                val current = index
                val offs = offsets
                val pic = withContext(reader) { runCatching { decode(next, offs) }.getOrNull() }
                if (current === index) {
                    if (pic == null) unavailable.add(next) else cache.put(next, pic)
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
        val bitmap = BitmapFactory.decodeByteArray(b, 0, b.size) ?: return null
        val pixels = IntArray(bitmap.width * bitmap.height)
        bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
        return if (blankPreview(pixels)) null else bitmap.asImageBitmap()
    }

    private fun file() = File(dir, "$id-$count.v2.bin")

    private suspend fun fetch(f: File) {
        val base = Api.base
        if (base.isEmpty()) return
        val forId = id
        val reusable = !partial && count > 0
        var temp: File? = null
        try {
            val downloaded = withContext(Dispatchers.IO) {
                runCatching {
                    val part = File.createTempFile("strip-", ".part", dir).also { temp = it }
                    val call = Api.http.newCall(Request.Builder().url("$base/api/v1/thumbs/$forId?v=2").build())
                    coroutineContext[Job]?.invokeOnCompletion { if (it != null) call.cancel() }
                    val checkpoint = call.execute().use { r ->
                        if (!r.isSuccessful) error("HTTP ${r.code}")
                        part.outputStream().use { out -> r.body!!.byteStream().copyTo(out) }
                        r.header("X-Thumbs-Partial") == "1"
                    }
                    // Checkpoints grow between sessions. Keep their descriptor open for
                    // this play only, even if an older item response omitted the flag.
                    if (!reusable || checkpoint) return@runCatching part
                    if (!part.renameTo(f)) error("rename failed")
                    dir.listFiles { x -> x.name.endsWith(".bin") }?.sortedByDescending { it.lastModified() }?.drop(6)?.forEach { it.delete() }
                    f
                }.getOrNull()
            }
            if (downloaded != null && forId == id) open(downloaded)
        } finally {
            // Android keeps an open descriptor usable after unlink.
            temp?.delete()
        }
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
        offsets = opened.second
        index = ScrubIndex(opened.first.coerceAtLeast(1) * 1000L, offsets.size - 1, opened.third)
    }

    private fun close() {
        job?.cancel()
        offsets = LongArray(0)
        index = ScrubIndex(10_000, 0, null)
        unavailable.clear()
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
