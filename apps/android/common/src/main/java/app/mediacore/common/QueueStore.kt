package app.mediacore.common

import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.UUID

/** Each large launch owns a private snapshot. Reading it never consumes it. */
internal class QueueStore(private val dir: File) {
    private fun file(key: String) = File(dir, "${UUID.fromString(key)}.json")

    fun save(json: String): String {
        dir.mkdirs()
        // A killed task may never get onDestroy.
        val cutoff = System.currentTimeMillis() - 7L * 24 * 60 * 60 * 1000
        dir.listFiles()?.filter { it.lastModified() < cutoff }?.forEach { it.delete() }
        val key = UUID.randomUUID().toString()
        val tmp = File(dir, "$key.tmp")
        try {
            tmp.writeText(json)
            check(tmp.renameTo(file(key)))
        } finally {
            tmp.delete()
        }
        return key
    }

    fun read(inline: String?, key: String?): List<JSONObject> {
        val array = JSONArray(inline ?: file(requireNotNull(key)).readText())
        require(array.length() > 0)
        return List(array.length()) { array.getJSONObject(it) }
    }

    fun remove(key: String) { file(key).delete() }
}
