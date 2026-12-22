package app.mediacore.common

import org.json.JSONObject
import java.io.File

internal fun usableVideo(file: File, expected: Long): Boolean {
    if (!file.isFile || !file.canRead()) return false
    val bytes = file.length()
    return bytes > 0 && (expected <= 0 || bytes == expected)
}

class MissingDownload : Exception()

data class PreparedQueue<T>(val entries: List<JSONObject>, val items: List<T>, val localIds: Set<String>)

internal fun <T> prepareQueue(
    entries: List<JSONObject>,
    lookup: (String) -> File?,
    build: (JSONObject, File?) -> T,
): PreparedQueue<T> {
    val localIds = mutableSetOf<String>()
    val items = entries.map { entry ->
        val id = entry.getString("id")
        val file = lookup(id)
        // Download shelf entries carry DownloadManager metadata, even after restoration.
        if (file == null && entry.has("_dl")) throw MissingDownload()
        if (file != null) localIds += id
        build(entry, file)
    }
    return PreparedQueue(entries, items, localIds)
}
