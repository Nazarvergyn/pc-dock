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

    // ВРЕМЕННО (pynelo, 07.12.2026): захват SurfaceControl и пауза повторов — убрать вместе с латкой; см.
    // docs/pcdock-requests/server-adb-capture-api33.md (pynelo)
    @Test
    fun legacyDisplayIsSecureOnlyBeforeAndroid12() {
        assertTrue(secureDisplay(29, "REL"))
        assertTrue(secureDisplay(30, "REL"))
        assertFalse(secureDisplay(30, "S"))
        assertFalse(secureDisplay(31, "REL"))
        assertFalse(secureDisplay(33, "REL"))
    }

    @Test
    fun captureRetryPauseGrowsToAMinute() {
        assertEquals(listOf(2L, 4L, 8L, 16L, 32L, 60L, 60L, 60L), listOf(1, 2, 3, 4, 5, 6, 7, 50).map { Main.captureRetryMs(it) / 1000 })
    }

    // ВРЕМЕННО (pynelo, 15.12.2026): отказ Android называет действие — docs/pcdock-requests/input-rejected.md (pynelo)
    @Test
    fun rejectedInputNamesTheTouchAction() {
        assertEquals("up", touchActionName(android.view.MotionEvent.ACTION_UP))
        assertEquals("move", touchActionName(android.view.MotionEvent.ACTION_MOVE))
        assertEquals("cancel", touchActionName(android.view.MotionEvent.ACTION_CANCEL))
        assertEquals("pointer_up", touchActionName(android.view.MotionEvent.ACTION_POINTER_UP or (1 shl 8)))
        val rejected = InputRejected("up")
        assertTrue(rejected.message!!.startsWith("Android отклонил событие ввода"))
        assertTrue(rejected is IllegalStateException)
    }
}
