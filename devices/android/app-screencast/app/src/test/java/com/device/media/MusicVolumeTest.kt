package com.device.media

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertNull

class MusicVolumeTest {
    @Test
    fun restoresVolumeAfterTheServiceInstanceIsRecreated() {
        var volume = 7
        var saved: Int? = null
        fun newService() = MusicVolume({ volume }, { volume = it }, { saved }, { saved = it; true })
        newService().mute()
        assertEquals(0, volume)
        assertEquals(7, saved)
        newService().restore()
        assertEquals(7, volume)
        assertNull(saved)
    }

    @Test
    fun storageFailurePreventsMuting() {
        var volume = 7
        val music = MusicVolume({ volume }, { volume = it }, { null }, { false })
        assertFailsWith<IllegalStateException> { music.mute() }
        assertEquals(7, volume)
    }
}
