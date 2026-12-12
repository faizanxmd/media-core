package app.mediacore.core

import org.json.JSONObject
import java.util.UUID

/** A local pairing identifier survives address changes. It never goes on the wire. */
data class Viewer(val server: String, val profile: String) {
    internal val prefix get() = "v2/$server/$profile/"
}

/** Created once per player, before asynchronous delivery can reorder reports. */
class PlaybackReports(val owner: Viewer) {
    private val session = UUID.randomUUID().toString()
    private var sequence = 0L

    @Synchronized
    fun next(id: String, pos: Long, dur: Long, ended: Boolean): JSONObject =
        JSONObject().put("id", id).put("pos", pos).put("dur", dur).put("ended", ended)
            .put("session", session).put("seq", ++sequence)
}
