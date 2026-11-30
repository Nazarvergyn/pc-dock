package com.device.media

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertNull

class MusicVolumeTest {
    @Test
    fun restoresVolumeSavedByAnOlderVersion() {
        var volume = 0
        var saved: Int? = 7
        val music = MusicVolume({ volume = it }, { saved }, { saved = null; true })
        music.restore()
        assertEquals(7, volume)
        assertNull(saved)
        volume = 4
        music.restore()
        assertEquals(4, volume)
    }

    @Test
    fun failedCleanupCanBeRetried() {
        val music = MusicVolume({}, { 7 }, { false })
        assertFailsWith<IllegalStateException> { music.restore() }
    }
}
