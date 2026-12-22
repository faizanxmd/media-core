package app.mediacore.common

import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject

/** Home includes watch history. Check ownership both on disk and after requests complete. */
class HomeSnapshot private constructor(val home: Home, val text: String, val owner: Viewer) {
    companion object {
        suspend fun restore(cache: File): HomeSnapshot? = withContext(Dispatchers.IO) {
            val owner = Api.viewer()
            runCatching {
                val text = cache.readText()
                val data = JSONObject(text)
                if (owner.ownsHome(data)) HomeSnapshot(Home.parse(data), text, owner) else null
            }.getOrNull()
        }

        suspend fun refresh(cache: File, previous: String?): HomeSnapshot? {
            Api.settled()
            if (Api.base.isEmpty()) Api.discover() ?: throw java.io.IOException(Api.unreachable)
            val owner = Api.viewer()
            Offline.sync(owner)
            if (owner != Api.viewer()) return null
            val data = Api.get("/api/v1/home", owner)
            return withContext(Dispatchers.IO) {
                val text = owner.stampHome(data).toString()
                if (text == previous || owner != Api.viewer()) return@withContext null
                val result = HomeSnapshot(Home.parse(data), text, owner)
                runCatching { cache.writeText(text) }
                result
            }
        }
    }
}
