package app.mediacore.common

import org.junit.Assert.assertEquals
import org.junit.Test

class AccentTest {
    @Test fun savedChoicesRoundTrip() {
        Accent.entries.forEach { assertEquals(it, Accent.fromPreference(it.label)) }
        assertEquals(Accent.Neutral, Accent.fromPreference(null))
        assertEquals(Accent.Neutral, Accent.fromPreference("unknown"))
    }

    @Test fun migratePreviousTvColours() {
        assertEquals(Accent.Neutral, Accent.fromPreference("White"))
        assertEquals(Accent.Denim, Accent.fromPreference("Blue"))
        assertEquals(Accent.Sand, Accent.fromPreference("Ember"))
        assertEquals(Accent.DustyRose, Accent.fromPreference("Red"))
    }
}
