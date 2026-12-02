package com.device.server

import com.device.media.PackedPixels

import android.view.KeyEvent
import java.nio.ByteBuffer
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertSame
import kotlin.test.assertTrue

class InjectorTest {
    @Test
    fun shiftIsPartOfTheMetaStateOfEachKey() {
        assertEquals(KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON, keyboardMetaState(0x02))
        assertEquals(KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_RIGHT_ON, keyboardMetaState(0x20))
        assertEquals(0, keyboardMetaState(0))
    }

    @Test
    fun geometryChangeIncludesRotationWithTheSameDimensions() {
        val portrait = DisplayState(720, 1280, 320, 0)
        assertTrue(geometryChanged(portrait, portrait.copy(rotation = 2)))
        assertTrue(geometryChanged(portrait, portrait.copy(width = 600)))
        assertFalse(geometryChanged(portrait, portrait.copy(dpi = 360)))
    }

    @Test
    fun displayGeometryFallsBackToPublicApiAndKeepsBothErrors() {
        val primary = NoSuchMethodException("getDisplayInfo")
        val state = DisplayState(720, 1280, 320, 0)
        assertEquals(state, displayState({ throw primary }) { state })
        val fallback = IllegalArgumentException("no default display")
        val reported = assertFailsWith<IllegalStateException> {
            displayState({ throw primary }) { throw fallback }
        }
        assertSame(fallback, reported.cause)
        assertSame(primary, reported.suppressed.single())
    }

    @Test
    fun paddedRowsUseTheSamePackedBufferAcrossFrames() {
        val pixels = PackedPixels()
        val source = ByteBuffer.wrap(byteArrayOf(1, 2, 0, 3, 4))
        val a = pixels.pack(source, 2, 2, 3)
        assertEquals(listOf<Byte>(1, 2, 3, 4), List(4) { a.get(it) })
        assertSame(a, pixels.pack(source, 2, 2, 3))
    }
}
