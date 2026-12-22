package app.mediacore.common

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.nio.file.Files

class OfflineCopyTest {
    @Test fun missingOrTruncatedDownloadNeverBuildsAStream() {
        val file = Files.createTempFile("episode", ".video").toFile()
        try {
            val entry = JSONObject().put("id", "episode").put("_dl", 3).put("_done", true)
            fun resolve() = prepareQueue(listOf(entry), { file.takeIf { usableVideo(it, 8) } }) { _, copy ->
                requireNotNull(copy)
            }
            assertFalse(usableVideo(file, 0))
            file.writeBytes(ByteArray(8))
            assertEquals(file, resolve().items.single())
            file.writeBytes(ByteArray(4))
            assertThrows(MissingDownload::class.java) { resolve() }
            file.delete()
            assertThrows(MissingDownload::class.java) { resolve() }
        } finally {
            file.delete()
        }
    }

    @Test fun oneLookupPerEntrySuppliesBothPlaybackAndProgress() {
        val entries = List(800) { JSONObject().put("id", it.toString()) }
        var calls = 0
        val result = prepareQueue(entries, {
            calls++
            if (it == "100") java.io.File("100.video") else null
        }) { _, copy -> copy?.name ?: "stream" }
        assertEquals(800, calls)
        assertEquals(setOf("100"), result.localIds)
        assertEquals("100.video", result.items[100])
        assertEquals("stream", result.items[101])
    }
}
