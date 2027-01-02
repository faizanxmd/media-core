package app.mediacore.common

import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject

/**
 * Home as the server sent it. It includes watch history, so whose it is is checked both on disk and after requests
 * complete. On disk: whose it is and the server's name for this answer (its ETag), a line each, then the answer.
 */
class HomeSnapshot private constructor(val home: Home, val owner: Viewer, private val answer: Api.Answer) {
    companion object {
        suspend fun restore(cache: File): HomeSnapshot? = withContext(Dispatchers.IO) {
            val owner = Api.viewer()
            runCatching { owner.openHome(cache.readText())?.let { read(it, owner) } }.getOrNull()
        }

        /** The server's Home, or null when it is what [previous] already says. */
        suspend fun refresh(cache: File, previous: HomeSnapshot?): HomeSnapshot? {
            Api.settled()
            if (Api.base.isEmpty()) Api.discover() ?: throw java.io.IOException(Api.unreachable)
            val owner = Api.viewer()
            Offline.sync(owner)
            if (owner != Api.viewer()) return null
            val last = previous?.takeIf { it.owner == owner }?.answer
            val answer = Api.getUnless("/api/v1/home", owner, last?.tag.orEmpty())
            CrashReports.sendSoon()
            if (answer == null || answer.text == last?.text || owner != Api.viewer()) return null
            return withContext(Dispatchers.IO) {
                read(answer, owner).also { runCatching { cache.writeText(owner.sealHome(answer)) } }
            }
        }

        private fun read(answer: Api.Answer, owner: Viewer) =
            HomeSnapshot(Home.parse(JSONObject(answer.text)), owner, answer)
    }
}
