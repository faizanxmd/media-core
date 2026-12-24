package app.mediacore.common

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class ProgressTest {
    private val river = Viewer("one", "river")
    private val sky = Viewer("one", "sky")
    private val other = Viewer("two", "river")
    private val disk = mutableMapOf<String, String>()
    private val store = ProgressStore(disk::get, { k, v -> disk[k] = v }, { disk.toMap() })
    private val player = PlaybackReports(river)
    private fun tick(pos: Long) = player.next("film", pos, 100000, false)
    private fun film() = JSONObject().put("id", "film")
    private fun state(pos: Long, watched: Boolean = false) =
        JSONObject().put("pos", pos).put("dur", 100000).put("watched", watched)
    private fun watch(owner: Viewer) = store.forViewer(owner, film()).optJSONObject("watch")

    @Test fun homeCacheRequiresBothThePairingAndTheProfile() {
        assertNull(river.openHome("{}"))
        val saved = river.sealHome(Api.Answer("{\"a\":\n1}", "\"tag\""))
        assertEquals("{\"a\":\n1}", river.openHome(saved)?.text)
        assertEquals("\"tag\"", river.openHome(saved)?.tag)
        assertNull(sky.openHome(saved))
        assertNull(other.openHome(saved))
    }

    @Test fun downloadedWatchIsPrivateAndDoesNotOverwritePendingProgress() {
        val metadata = film().put("watch", state(30000))
        store.detachWatch(river, metadata)
        assertFalse(metadata.has("watch"))
        assertNull(watch(sky))
        assertNull(watch(other))
        assertEquals(30000, watch(river)!!.getInt("pos"))
        assertTrue(store.pending(river).isEmpty())
        store.save(river, tick(60000))
        store.detachWatch(river, film().put("watch", state(20000)))
        assertEquals(60000, watch(river)!!.getInt("pos"))
    }

    @Test fun legacyProgressAndEmbeddedWatchAreNeverAssignedByGuessing() {
        disk["film"] = state(30000).toString()
        for (owner in listOf(river, sky, other)) {
            assertFalse(store.forViewer(owner, film().put("watch", state(40000))).has("watch"))
            assertTrue(store.pending(owner).isEmpty())
        }
        assertTrue(disk.containsKey("film"))
    }

    @Test fun sameItemOnTwoServersAndTwoProfilesStaysSeparate() {
        for ((i, owner) in listOf(river, sky, other).withIndex()) {
            store.save(owner, PlaybackReports(owner).next("film", 30000L + i, 100000, false))
        }
        val a = store.pending(river).single()
        store.acknowledge(a, state(0, true))
        assertTrue(store.pending(river).isEmpty())
        assertTrue(watch(river)!!.getBoolean("watched"))
        assertEquals(30001, watch(sky)!!.getInt("pos"))
        assertEquals(30002, watch(other)!!.getInt("pos"))
        assertEquals(sky, store.pending(sky).single().owner)
        assertEquals(other, store.pending(other).single().owner)
    }

    @Test fun lateAcknowledgementCannotReplaceANewerRewind() {
        val first = store.save(river, tick(60000))
        val latest = store.save(river, tick(30000))
        store.acknowledge(first, state(60000))
        assertEquals(latest, store.pending(river).single())
        assertEquals(30000, watch(river)!!.getInt("pos"))
        store.acknowledge(latest, state(0, true))
        assertTrue(watch(river)!!.getBoolean("watched"))
        assertTrue(store.pending(river).isEmpty())
    }

    @Test fun timeoutKeepsPlaybackTimeAndCannotReplaceANewerSession() {
        val old = tick(60000)
        assertTrue(old.getDouble("at") > 0)
        old.put("at", 100.25)
        store.saveFailed(river, old)
        assertEquals(100.25, JSONObject(store.pending(river).single().raw).getDouble("at"), 0.0)
        val rewind = PlaybackReports(river).next("film", 25000, 100000, false).put("at", 101.0)
        store.saveFailed(river, rewind)
        store.saveFailed(river, old)
        assertEquals(25000, watch(river)!!.getInt("pos"))
    }

    @Test fun sequenceSurvivesRetryAndEqualPositionsHaveDistinctVersions() {
        val first = store.save(river, tick(40000))
        val latest = store.save(river, tick(40000))
        store.acknowledge(first, state(0, true))
        store.acknowledge(latest, JSONObject())
        val retry = JSONObject(store.pending(river).single().raw)
        assertEquals(2, retry.getInt("seq"))
        assertEquals(JSONObject(first.raw).getString("session"), retry.getString("session"))
        assertNotEquals(PlaybackReports(river).next("film", 0, 0, true).getString("session"), retry.getString("session"))
    }

    @Test fun offlineFinishRetriedAfterRestartCannotUndoANewSessionRewind() {
        val finish = store.save(river, player.next("film", 100000, 100000, true))
        val reopened = ProgressStore(disk::get, { k, v -> disk[k] = v }, { disk.toMap() })
        val retry = reopened.pending(river).single()
        assertEquals(finish, retry)
        assertTrue(reopened.pending(sky).isEmpty())
        assertTrue(reopened.pending(other).isEmpty())
        val resumed = PlaybackReports(river).next("film", 25000, 100000, false)
        val rewind = reopened.save(river, resumed)
        // The first report from each activity has sequence 1, but different sessions.
        assertEquals(JSONObject(finish.raw).getInt("seq"), resumed.getInt("seq"))
        reopened.acknowledge(retry, state(0, true))
        assertEquals(rewind, reopened.pending(river).single())
        assertEquals(25000, watch(river)!!.getInt("pos"))
        reopened.acknowledge(rewind, state(25000))
        assertTrue(store.pending(river).isEmpty())
        assertFalse(watch(river)!!.getBoolean("watched"))
    }
}
