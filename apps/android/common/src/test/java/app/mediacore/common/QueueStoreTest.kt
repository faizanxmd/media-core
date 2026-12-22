package app.mediacore.common

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.nio.file.Files

class QueueStoreTest {
    @Test fun independentLaunchesRestoreRepeatedlyAcrossStoreInstances() {
        val dir = Files.createTempDirectory("queues").toFile()
        try {
            val show = JSONArray(List(800) {
                JSONObject().put("id", "e$it").put("title", "a".repeat(300)).put("_dl", it)
            }).toString()
            assertTrue(show.length > 200_000)
            val first = QueueStore(dir).save(show)
            val second = QueueStore(dir).save("""[{"id":"movie"}]""")
            repeat(2) {
                val restored = QueueStore(dir).read(null, first)
                assertEquals(800, restored.size)
                assertEquals("e594", restored[594].getString("id"))
                assertEquals(594, restored[594].getInt("_dl"))
            }
            QueueStore(dir).remove(first)
            assertTrue(runCatching { QueueStore(dir).read(null, first) }.isFailure)
            assertEquals("movie", QueueStore(dir).read(null, second).single().getString("id"))
            assertEquals(800, QueueStore(dir).read(show, null).size)
        } finally {
            dir.deleteRecursively()
        }
    }

    @Test fun damagedOrExpiredQueueCannotOpenAnotherLaunch() {
        val dir = Files.createTempDirectory("queues").toFile()
        try {
            val store = QueueStore(dir)
            val first = store.save("""[{"id":"first"}]""")
            val snapshot = dir.resolve("$first.json")
            snapshot.writeText("[")
            assertTrue(runCatching { store.read(null, first) }.isFailure)
            assertTrue(snapshot.setLastModified(1L))
            val second = store.save("""[{"id":"second"}]""")
            assertFalse(snapshot.exists())
            assertTrue(runCatching { store.read(null, first) }.isFailure)
            assertTrue(runCatching { store.read(null, null) }.isFailure)
            assertTrue(runCatching { store.read("[]", second) }.isFailure)
            assertEquals("second", store.read(null, second).single().getString("id"))
        } finally {
            dir.deleteRecursively()
        }
    }
}
