package app.mediacore.common

import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.nio.file.Files

class CrashReportsTest {
    @Test fun theFirstCauseIsNamed() {
        val e = RuntimeException("outer", IllegalStateException("no surface\nmore"))
        assertEquals("java.lang.IllegalStateException: no surface", CrashText.line(e))
        assertEquals("java.lang.RuntimeException: alone", CrashText.line(RuntimeException("alone")))
    }

    @Test fun aFreezeKeepsTheMainThreadAndWhoHoldsItsLock() {
        val trace = """
            Subject: Input dispatching timed out

            ----- pid 42 at 2026-12-30 -----
            Cmd line: app.mediacore

            "main" prio=5 tid=1 Blocked
              at app.mediacore.Player.stop(Player.kt:10)
              - waiting to lock <0x01> (a java.lang.Object) held by thread 12

            "idle" prio=5 tid=2 Waiting
              at java.lang.Object.wait(Native method)

            "worker" prio=5 tid=12 Runnable
              at app.mediacore.Player.load(Player.kt:20)
        """.trimIndent()
        val kept = CrashText.frozen(trace)
        assertTrue(kept, kept.startsWith("Subject: Input dispatching timed out\n\n\"main\""))
        assertTrue(kept, "Player.load" in kept && "\"idle\"" !in kept)
        assertEquals("something else", CrashText.frozen("something else"))
    }

    private class Message {
        val out = ByteArrayOutputStream()
        private fun varint(v: Long) {
            var left = v
            while (left and 0x7f.inv().toLong() != 0L) {
                out.write((left and 0x7f or 0x80).toInt())
                left = left ushr 7
            }
            out.write(left.toInt())
        }
        fun number(field: Int, v: Long) = apply { varint(field.toLong() shl 3); varint(v) }
        fun bytes(field: Int, b: ByteArray) = apply { varint((field.toLong() shl 3) or 2); varint(b.size.toLong()); out.write(b) }
        fun text(field: Int, s: String) = bytes(field, s.toByteArray())
        fun part(field: Int, m: Message) = bytes(field, m.out.toByteArray())
    }

    @Test fun aTombstoneTellsTheSignalAndTheStackThatGotIt() {
        val frame = Message().number(1, 0x1234).number(2, 0xffff_ffff_1234uL.toLong())
            .text(4, "decode").number(5, 8).text(6, "/data/app/lib/arm/libcoreplayer.so").text(8, "abc")
        fun thread(id: Long, name: String) = Message().number(1, id).part(2, Message().number(1, id).text(2, name).part(4, frame))
        val tombstone = Message().number(5, 40).number(6, 42)
            .part(10, Message().number(1, 11).text(2, "SIGSEGV").text(4, "SEGV_MAPERR").number(8, 1).number(9, 16))
            .text(14, "it broke").part(16, thread(41, "main")).part(16, thread(42, "core-video"))
        val read = CrashText.tombstone(tombstone.out.toByteArray())!!
        assertEquals("SIGSEGV (SEGV_MAPERR) at 0x10: it broke", read.message)
        assertEquals("Thread core-video\n#00 pc 00001234 libcoreplayer.so (decode+8) (BuildId: abc)", read.detail)
        assertNull(CrashText.tombstone("not a tombstone".toByteArray()))
        assertNull(CrashText.tombstone(ByteArray(0)))
    }

    @Test fun reportsWaitOldestFirstAndOnlyTheLastFewStay() {
        val dir = Files.createTempDirectory("crashes").toFile()
        try {
            val store = CrashStore(dir)
            assertTrue(store.waiting().isEmpty())
            for (i in 0 until CrashStore.MOST + 3) store.keep(1_700_000_000_000L + i, "tv-${1_700_000_000_000L + i}-$i", "$i")
            assertEquals(List(CrashStore.MOST) { "${it + 3}" }, store.waiting().map { it.readText() })
            assertTrue(store.hasCrash(pid = 5, at = 1_700_000_001_000L))
            assertFalse("another run", store.hasCrash(pid = 6, at = 1_700_000_900_000L))
            assertFalse("another process", store.hasCrash(pid = 99, at = 1_700_000_001_000L))
        } finally {
            dir.deleteRecursively()
        }
    }

    @Test fun onlyAnAnswerThatSettlesItForgetsAReport() {
        for (status in listOf(200, 400, 413)) assertTrue(CrashStore.isOver(status))
        // not paired yet, a server too old to take it, one in trouble
        for (status in listOf(401, 403, 404, 429, 503)) assertFalse(CrashStore.isOver(status))
    }
}
