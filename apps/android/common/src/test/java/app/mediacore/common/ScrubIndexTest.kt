package app.mediacore.common

import org.junit.Assert.*
import org.junit.Test

class ScrubIndexTest {
    @Test fun partialStripStopsAtHolesAndAtItsEnd() {
        val index = ScrubIndex(10_000, 3, longArrayOf(0, 10_340_001, 39_900_000))
        assertNull(index.slot(-1))
        assertEquals(1, index.slot(19_999))
        assertEquals(10_341L, index.landingMs(index.slot(19_999)!!))
        assertNull(index.slot(20_000))
        assertNull(index.slot(30_000))
        assertEquals(2, index.slot(40_000))
        assertNull(index.slot(50_000))
    }

    @Test fun roughPicturesStandInWithoutPretendingToCover() {
        // A picture every two minutes, and all of them around the first minute.
        val times = longArrayOf(0, 10_000_000, 20_000_000, 120_000_000, 240_000_000)
        val index = ScrubIndex(10_000, 5, times, whole = false)
        assertTrue(index.covers(12_000))
        assertFalse(index.covers(120_000)) // it is there, but nothing around it
        assertEquals(3, index.near(150_000))
        assertEquals(4, index.near(200_000))
        assertNull(index.near(320_000))
        assertEquals(120_000_000L, index.key(3))
        assertTrue(ScrubIndex(10_000, 5, times).covers(120_000))
    }

    @Test fun legacyStripDoesNotSnapOrRepeatItsLastFrame() {
        val index = ScrubIndex(10_000, 2, null)
        assertEquals(1, index.slot(19_999))
        assertNull(index.landingMs(1))
        assertNull(index.slot(20_000))
        assertNull(ScrubIndex(10_000, 0, null).slot(0))
    }

    @Test fun blackFadesAreDistinctFromDarkScenesWithVisibleDetail() {
        assertTrue(blankPreview(intArrayOf(0xff030303.toInt(), 0xff000000.toInt())))
        for (detail in intArrayOf(0x100000, 0x001000, 0x000010)) {
            assertFalse(blankPreview(intArrayOf(0, detail)))
        }
    }
}
