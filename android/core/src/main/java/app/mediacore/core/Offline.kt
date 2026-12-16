package app.mediacore.core

import android.app.DownloadManager
import android.content.Context
import android.net.Uri
import android.os.Environment
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.Request
import org.json.JSONObject
import java.io.File

/**
 * Downloads for watching without a connection (plane, travel). The original
 * file is copied as-is by Android's DownloadManager (resumes, survives app
 * exit), into the app's own storage; positions watched offline are sent to
 * the server the next time it's reachable.
 */
object Offline {
    private lateinit var dir: File
    private lateinit var ctx: Context
    private var allowMetered = false

    /** [overMetered]: may a download use mobile data? Films are big, so the phone waits for Wi-Fi. */
    fun init(c: Context, overMetered: Boolean = false) {
        ctx = c.applicationContext
        allowMetered = overMetered
        dir = File(ctx.getExternalFilesDir(Environment.DIRECTORY_MOVIES) ?: ctx.filesDir, "offline").apply { mkdirs() }
    }

    private fun metaFile(id: String) = File(dir, "$id.json")

    /** Guards every write and delete of a download's files: [state] runs from several screens and threads at once. */
    private val metaLock = Any()

    /**
     * Replaces [id]'s meta whole: written beside it, then renamed over it, so a reader sees the old or the new, never
     * half. [onlyIfPresent]: a download removed meanwhile stays removed.
     */
    private fun writeMeta(id: String, text: String, onlyIfPresent: Boolean = false): Boolean {
        synchronized(metaLock) {
            val meta = metaFile(id)
            if (onlyIfPresent && !meta.exists()) return false
            val tmp = File(dir, "$id.json.tmp")
            tmp.writeText(text)
            if (!tmp.renameTo(meta)) {
                meta.writeText(text)
                tmp.delete()
            }
            return true
        }
    }

    private fun videoFile(id: String) = File(dir, "$id.video")
    private fun subFile(id: String, n: Int) = File(dir, "$id.sub$n")

    private val dm get() = ctx.getSystemService(Context.DOWNLOAD_SERVICE) as DownloadManager

    data class State(val done: Boolean, val progress: Float)

    /** null = not downloaded; otherwise finished or how far along. */
    fun state(id: String): State? {
        val meta = metaFile(id).takeIf { it.exists() } ?: return null
        val j = runCatching { JSONObject(meta.readText()) }.getOrNull() ?: return null
        if (j.optBoolean("_done")) {
            val expected = j.optLong("_bytes", j.optLong("size"))
            return if (usableVideo(videoFile(id), expected)) State(true, 1f) else null
        }
        val dl = j.optLong("_dl", -1)
        dm.query(DownloadManager.Query().setFilterById(dl)).use { c ->
            if (!c.moveToFirst()) return null
            val status = c.getInt(c.getColumnIndexOrThrow(DownloadManager.COLUMN_STATUS))
            val got = c.getLong(c.getColumnIndexOrThrow(DownloadManager.COLUMN_BYTES_DOWNLOADED_SO_FAR))
            val total = c.getLong(c.getColumnIndexOrThrow(DownloadManager.COLUMN_TOTAL_SIZE_BYTES))
            if (status == DownloadManager.STATUS_SUCCESSFUL) {
                val expected = if (total > 0) total else if (got > 0) got else j.optLong("size")
                if (!usableVideo(videoFile(id), expected)) return null
                j.put("_done", true).put("_bytes", videoFile(id).length())
                if (!writeMeta(id, j.toString(), onlyIfPresent = true)) return null
                return State(true, 1f)
            }
            if (status == DownloadManager.STATUS_FAILED) return null
            return State(false, if (total > 0) got.toFloat() / total else 0f)
        }
    }

    /** Local file to play instead of streaming, if the download is complete. */
    fun localVideo(id: String): File? = if (state(id)?.done == true) videoFile(id) else null
    fun localSub(id: String, n: Int): File? = subFile(id, n).takeIf { it.exists() }

    suspend fun download(item: Item, owner: Viewer = Api.viewer()) = withContext(Dispatchers.IO) {
        val raw = JSONObject(item.raw.toString())
        raw.remove("_done")
        raw.remove("_bytes")
        positions.detachWatch(owner, raw)
        // subtitles next to the video are tiny: fetch them right away
        raw.optJSONArray("subs").objects().forEachIndexed { n, _ ->
            runCatching {
                Api.http.newCall(Request.Builder().url(Api.sub(item.id, n)).build()).execute().use { r ->
                    if (r.isSuccessful) subFile(item.id, n).writeBytes(r.body!!.bytes())
                }
            }
        }
        val title = if (item.isEpisode) "${item.showTitle} ${item.code}" else item.displayTitle
        val req = DownloadManager.Request(Uri.parse(Api.stream(item.id) + "?dl=1"))
            .setTitle(title)
            .setDescription("Media Core · for offline")
            .setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
            .setDestinationUri(Uri.fromFile(videoFile(item.id)))
            .setAllowedOverMetered(allowMetered)
            .apply { Api.authHeader()?.let { addRequestHeader("Authorization", it) } }
        videoFile(item.id).delete()
        val dl = dm.enqueue(req)
        raw.put("_dl", dl).put("_at", System.currentTimeMillis())
        writeMeta(item.id, raw.toString())
    }

    /** Deletes a download and its files. Touches the disk: call it off the UI thread. */
    fun remove(id: String) {
        synchronized(metaLock) {
            val j = runCatching { JSONObject(metaFile(id).readText()) }.getOrNull()
            j?.optLong("_dl", -1)?.takeIf { it >= 0 }?.let { runCatching { dm.remove(it) } }
            dir.listFiles { f -> f.name.startsWith("$id.") }?.forEach { it.delete() }
        }
    }

    /** Everything downloaded or downloading, newest first. */
    fun items(owner: Viewer = Api.viewer()): List<Item> =
        (dir.listFiles { f -> f.name.endsWith(".json") } ?: emptyArray())
            .mapNotNull { f -> runCatching { positions.forViewer(owner, JSONObject(f.readText())) }.getOrNull() }
            .sortedByDescending { it.optLong("_at") }
            .map(Item::parse)

    private val progressPrefs by lazy { ctx.getSharedPreferences("offline-progress", Context.MODE_PRIVATE) }

    private val positions by lazy {
        val prefs = progressPrefs
        ProgressStore(
            read = { prefs.getString(it, null) },
            write = { key, raw -> prefs.edit().putString(key, raw).apply() },
            snapshot = { prefs.all },
        )
    }

    /**
     * Sends a position. A downloaded title's is kept first (it may be watched with no connection); a streamed one's is
     * kept only when sending fails (Wi-Fi drop, timeout, the final one as the player closes), and goes on the next
     * [sync]. The server orders a player's reports (session, seq), so a late replay never undoes a newer one.
     */
    fun report(owner: Viewer, body: JSONObject, local: Boolean) {
        val pending = if (local) positions.save(owner, body) else null
        Api.progress(owner, body, failed = { if (pending == null) saveIfNewer(owner, body) }) { response ->
            if (pending != null) positions.acknowledge(pending, response)
            else clearSuperseded(owner, body)
        }
    }

    /** Keeps a failed streaming report only when no newer report from the same session is already queued. */
    private fun saveIfNewer(owner: Viewer, body: JSONObject) {
        synchronized(positions) {
            val id = body.optString("id")
            val key = owner.prefix + id
            val existing = progressPrefs.getString(key, null)?.let { runCatching { JSONObject(it) }.getOrNull() }
            if (existing != null && !existing.optBoolean("sent")) {
                val session = body.optString("session")
                if (session.isNotEmpty() && existing.optString("session") == session && existing.optLong("seq") >= body.optLong("seq")) return
            }
            positions.save(owner, body)
        }
    }

    /** A newer report from the same streaming session got through: drop any older failed one queued earlier. */
    private fun clearSuperseded(owner: Viewer, body: JSONObject) {
        synchronized(positions) {
            val id = body.optString("id")
            val key = owner.prefix + id
            val existing = progressPrefs.getString(key, null)?.let { runCatching { JSONObject(it) }.getOrNull() } ?: return
            if (existing.optBoolean("sent")) return
            val session = body.optString("session")
            if (session.isNotEmpty() && existing.optString("session") == session && existing.optLong("seq") <= body.optLong("seq")) {
                progressPrefs.edit().remove(key).apply()
            }
        }
    }

    /** A streamed title's replayed position, now on the server: nothing left to keep for it. */
    private fun forgetSent(key: String) {
        synchronized(positions) {
            val raw = progressPrefs.getString(key, null) ?: return
            if (runCatching { JSONObject(raw).optBoolean("sent") }.getOrDefault(false)) progressPrefs.edit().remove(key).apply()
        }
    }

    /** Only replay this viewer's records. Keep the original owner on rediscovery and retry. */
    suspend fun sync(owner: Viewer = Api.viewer()) = withContext(Dispatchers.IO) {
        for (upload in positions.pending(owner)) {
            if (Api.viewer() != owner) break
            try {
                val state = Api.post("/api/v1/progress", JSONObject(upload.raw), owner)
                positions.acknowledge(upload, state)
                if (!metaFile(upload.id).exists()) forgetSent(upload.owner.prefix + upload.id)
            } catch (_: Api.ServerError) {
                // Unknown title or deleted profile. Never redirect this record to Default.
            } catch (_: java.io.IOException) {
                break
            }
        }
    }
}
