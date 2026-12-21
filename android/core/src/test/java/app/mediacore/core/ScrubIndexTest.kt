package app.mediacore.core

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
