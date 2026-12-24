package app.mediacore.common

import org.json.JSONObject
import java.util.UUID

/** A local pairing identifier survives address changes. It never goes on the wire. */
data class Viewer(val server: String, val profile: String) {
    internal val prefix get() = "v2/$server/$profile/"
    internal fun sealHome(answer: Api.Answer) = "$prefix\n${answer.tag}\n${answer.text}"

    /** What [sealHome] kept, if it was this viewer's. */
    internal fun openHome(kept: String): Api.Answer? =
        kept.split('\n', limit = 3).takeIf { it.size == 3 && it[0] == prefix }?.let { Api.Answer(it[2], it[1]) }
}

/** Created once per player, before asynchronous delivery can reorder reports. */
class PlaybackReports(val owner: Viewer) {
    private val session = UUID.randomUUID().toString()
    private var sequence = 0L

    @Synchronized
    fun next(id: String, pos: Long, dur: Long, ended: Boolean): JSONObject =
        JSONObject().put("id", id).put("pos", pos).put("dur", dur).put("ended", ended)
            .put("session", session).put("seq", ++sequence)
            // A timeout can arrive after another device has already resumed.
            .put("at", System.currentTimeMillis() / 1000.0)
}

/** Downloaded media can be shared. Its resume point belongs to one viewer.
 * Old unscoped entries stay untouched because we cannot identify their owner. */
internal class ProgressStore(
    private val read: (String) -> String?,
    private val write: (String, String) -> Unit,
    private val snapshot: () -> Map<String, *>,
) {
    data class Pending(val owner: Viewer, val id: String, val raw: String)

    @Synchronized
    fun save(owner: Viewer, report: JSONObject): Pending {
        val id = report.getString("id")
        val raw = report.toString()
        write(owner.prefix + id, raw)
        return Pending(owner, id, raw)
    }

    /** Failed requests can finish out of order, even across player sessions. */
    @Synchronized
    fun saveFailed(owner: Viewer, report: JSONObject) {
        val raw = read(owner.prefix + report.getString("id"))
        val previous = raw?.let { runCatching { JSONObject(it) }.getOrNull() }
        if (previous != null) {
            if (previous.optString("session") == report.getString("session")) {
                if (previous.optLong("seq") >= report.getLong("seq")) return
            } else if (previous.optDouble("at", 0.0) > report.getDouble("at")) return
        }
        save(owner, report)
    }

    /** Only seed the downloader's own position. Never overwrite pending playback. */
    @Synchronized
    fun detachWatch(owner: Viewer, metadata: JSONObject) {
        val watch = metadata.remove("watch") as? JSONObject ?: return
        val key = owner.prefix + metadata.getString("id")
        if (read(key) == null) write(key, watch.put("sent", true).toString())
    }

    fun forViewer(owner: Viewer, metadata: JSONObject): JSONObject {
        metadata.remove("watch")
        val raw = read(owner.prefix + metadata.getString("id")) ?: return metadata
        val entry = runCatching { JSONObject(raw) }.getOrNull() ?: return metadata
        val watched = entry.optBoolean("watched") || entry.optBoolean("ended")
        val watch = JSONObject().put("watched", watched).put("dur", entry.optLong("dur"))
            .put("pos", if (watched) 0L else entry.optLong("pos"))
        return metadata.put("watch", watch)
    }

    fun pending(owner: Viewer): List<Pending> = snapshot().mapNotNull { (key, value) ->
        if (!key.startsWith(owner.prefix) || value !is String) return@mapNotNull null
        val report = runCatching { JSONObject(value) }.getOrNull() ?: return@mapNotNull null
        val id = key.removePrefix(owner.prefix)
        if (report.optBoolean("sent") || report.optString("id") != id) null else Pending(owner, id, value)
    }

    /** Check and replace under the same lock as save. A network round trip holds no lock. */
    @Synchronized
    fun acknowledge(upload: Pending, response: JSONObject) {
        val key = upload.owner.prefix + upload.id
        if (read(key) != upload.raw || !response.has("watched") || !response.has("pos")) return
        write(key, JSONObject(response.toString()).put("sent", true).toString())
    }
}
