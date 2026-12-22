package app.mediacore.common

import android.content.Context
import android.graphics.BitmapFactory
import android.os.SystemClock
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
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import okhttp3.Request
import java.io.File
import java.io.RandomAccessFile

/** While pictures are still being made: ask for new ones this often anyway, and at most this often. */
private const val ASK_ANYWAY_MS = 30_000L
private const val ASK_AGAIN_MS = 5_000L

private val NONE = ScrubIndex(10_000, 0, null)

/**
 * The scrub pictures of what's playing (the server makes them: server/src/pictures/making.rs). The whole file is
 * downloaded once and pictures are read out of it locally, so scrubbing never waits on the network.
 * While the server is still making them, it is asked again now and then for what is new.
 *
 * An `MCT2` strip also gives each picture's exact time (a real keyframe): a scrub released on a
 * picture lands on it ([landing]). An `MCT1` strip has a picture every [stepMs].
 */
class ThumbStore(ctx: Context, private val scope: CoroutineScope) {
    private val dir = File(ctx.cacheDir, "thumbs").apply { mkdirs() }
    private val reader = Dispatchers.IO.limitedParallelism(1)
    private val cache = LruCache<Long, ImageBitmap>(32) // by ScrubIndex.key
    private val wanted = LinkedHashSet<Int>() // newest last
    private var decoding = false
    private var version by mutableIntStateOf(0) // a picture arrived
    private var strip by mutableStateOf<Strip?>(null)
    private val index get() = strip?.index ?: NONE
    private val unavailable = mutableSetOf<Long>()

    /** The pictures we have: [file] is read only on [reader]. */
    private class Strip(val file: RandomAccessFile, val offsets: LongArray, val index: ScrubIndex)

    private var id = ""
    private var whole = false // every picture is here
    private var often = false // ask on our own too, not only when scrubbing
    private var askedAt = 0L
    private val asked = Channel<Unit>(Channel.CONFLATED)
    private var job: Job? = null

    val stepMs: Long get() = index.stepMs

    /** Switches to a video. [eager]: fetch its pictures soon; otherwise on the first [ensure]. */
    fun load(id: String, count: Int, eager: Boolean, partial: Boolean = false) {
        if (id == this.id) return // what is new since comes by itself
        this.id = id
        often = eager
        close()
        if (id.isEmpty()) return
        val f = file(count)
        job = scope.launch {
            if (!partial && count > 0 && f.exists()) open(f, whole = true)
            else if (eager) delay(1000) // right after the film starts
            else asked.receive()
            while (!whole) {
                delay(askedAt + ASK_AGAIN_MS - now()) // at once when that is over
                askedAt = now()
                fetch()
                if (whole) break
                if (often) withTimeoutOrNull(ASK_ANYWAY_MS) { asked.receive() } else asked.receive()
            }
        }
    }

    /** Pictures may be wanted in a moment. [scrubbing]: now. */
    fun ensure(scrubbing: Boolean = false) {
        if (scrubbing || strip == null) asked.trySend(Unit)
    }

    // A black frame still has coverage. Fetching that same keyframe live would
    // spend bandwidth to reproduce the fade. Show the time for that slot instead.
    fun covers(ms: Long): Boolean = index.covers(ms)

    fun at(ms: Long): ImageBitmap? = picture(index.slot(ms))

    /** A picture from around there, for a place that has none of its own yet. */
    fun near(ms: Long): ImageBitmap? = picture(index.near(ms))

    private fun picture(slot: Int?): ImageBitmap? {
        version
        val i = slot ?: return null
        cache.get(index.key(i))?.let { return it }
        request(i)
        return null
    }

    fun prefetch(ms: Long) {
        for (d in listOf(-3, 3, -2, 2, -1, 1, 0)) {
            val i = index.slot(ms + d * stepMs) ?: continue
            if (cache.get(index.key(i)) == null) request(i)
        }
    }

    /** Only snap to a picture we can actually show. */
    fun landing(ms: Long): Long? {
        version
        if (!index.covers(ms)) return null
        val i = index.slot(ms) ?: return null
        if (cache.get(index.key(i)) == null) return null
        return index.landingMs(i)
    }

    private fun request(i: Int) {
        if (index.key(i) in unavailable) return
        wanted.remove(i)
        wanted.add(i)
        if (wanted.size > 12) wanted.remove(wanted.first()) // scrubbing outran us: skip the old ones
        if (decoding) return
        decoding = true
        scope.launch {
            while (wanted.isNotEmpty()) {
                val next = wanted.last()
                wanted.remove(next)
                val from = strip ?: break
                val pic = withContext(reader) { runCatching { decode(from, next) }.getOrNull() }
                if (from === strip) {
                    if (pic == null) unavailable.add(from.index.key(next)) else cache.put(from.index.key(next), pic)
                    version++
                }
            }
            decoding = false
        }
    }

    private fun decode(from: Strip, i: Int): ImageBitmap? {
        val (r, offs) = from.file to from.offsets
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

    private fun file(count: Int) = File(dir, "$id-$count.v2.bin")

    private fun now() = SystemClock.elapsedRealtime()

    /** Asks for the pictures there are by now, unless they are the ones we have. */
    private suspend fun fetch() {
        val base = Api.base
        if (base.isEmpty()) return
        val forId = id
        val have = index.count
        var temp: File? = null
        try {
            val all = withContext(Dispatchers.IO) {
                runCatching {
                    val part = File.createTempFile("strip-", ".part", dir).also { temp = it }
                    val call = Api.http.newCall(Request.Builder().url("$base/api/v1/thumbs/$forId?v=2&have=$have").build())
                    coroutineContext[Job]?.invokeOnCompletion { if (it != null) call.cancel() }
                    call.execute().use { r ->
                        if (r.code == 204) return@runCatching null // nothing new
                        if (!r.isSuccessful) error("HTTP ${r.code}")
                        part.outputStream().use { out -> r.body!!.byteStream().copyTo(out) }
                        r.header("X-Thumbs-Partial") != "1"
                    }
                }.getOrNull()
            }
            val got = temp
            if (all == null || got == null || forId != id) return
            open(got, all)
            if (whole) withContext(Dispatchers.IO) {
                // Kept for the next time this film plays.
                got.renameTo(File(dir, "$forId-${index.count}.v2.bin"))
                dir.listFiles { x -> x.name.endsWith(".bin") }?.sortedByDescending { it.lastModified() }?.drop(6)?.forEach { it.delete() }
            }
        } finally {
            // Android keeps an open descriptor usable after unlink.
            temp?.delete()
        }
    }

    private suspend fun open(f: File, whole: Boolean) {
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
                Strip(r!!, offs, ScrubIndex(secs.coerceAtLeast(1) * 1000L, n, times, whole))
            }.onFailure { runCatching { r?.close() } }.getOrNull()
        } ?: return
        if (forId != id) { shut(opened); return }
        wanted.clear() // they were numbered by the pictures before
        strip?.let(::shut)
        strip = opened
        this.whole = whole
    }

    // Not cancellable, so an immediate `scope.cancel()` in Activity.release() never leaks the FD.
    private fun shut(old: Strip) {
        CoroutineScope(reader).launch { runCatching { old.file.close() } }
    }

    private fun close() {
        job?.cancel()
        whole = false
        askedAt = -ASK_AGAIN_MS
        asked.tryReceive()
        strip?.let(::shut)
        strip = null
        unavailable.clear()
        wanted.clear()
        cache.evictAll()
    }

    fun release() {
        id = ""
        close()
    }
}
