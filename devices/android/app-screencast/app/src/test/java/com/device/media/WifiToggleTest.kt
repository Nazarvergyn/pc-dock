package com.device.media

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class WifiToggleTest {
    @Test
    fun prefersIconButtonInsideLargeTile() {
        // Galaxy S22, One UI 8: вся плитка [60,327][528,531] открывает окно Wi-Fi, значок [99,366][243,492] переключает
        val tile = intArrayOf(60, 327, 528, 531)
        val icon = intArrayOf(99, 366, 243, 492)
        assertTrue(WifiToggle.inside(icon, tile))
        assertFalse(WifiToggle.inside(tile, icon))
        assertFalse(WifiToggle.inside(tile, tile.copyOf()), "тот же узел — не вложенный")
        assertFalse(WifiToggle.inside(icon, null))
    }

    @Test
    fun scoresTileLabels() {
        assertEquals(3, WifiToggle.score(WifiToggle.norm("WiFi, Farm")))
        assertEquals(3, WifiToggle.score(WifiToggle.norm("Wi‑Fi")))
        assertEquals(1, WifiToggle.score(WifiToggle.norm("Internet")))
        assertEquals(0, WifiToggle.score(WifiToggle.norm("Switch to vibrate")))
    }
}
