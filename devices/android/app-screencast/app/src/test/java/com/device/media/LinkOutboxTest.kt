package com.device.media

import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class LinkOutboxTest {
    @Test
    fun controlsAreBoundedByCountAndByBytes() {
        val queue = LinkOutbox()
        repeat(128) { assertTrue(queue.offerControl(byteArrayOf())) }
        assertFalse(queue.offerControl(byteArrayOf()))
        queue.take()
        assertTrue(queue.offerControl(byteArrayOf()))

        val bytes = LinkOutbox()
        assertTrue(bytes.offerControl(ByteArray(1024 * 1024)))
        assertFalse(bytes.offerControl(byteArrayOf(1)))
        assertEquals(1024 * 1024, bytes.take()?.size)
        assertTrue(bytes.offerControl(byteArrayOf(1)))
    }

    @Test
    fun closeDiscardsQueuedPacketsAndLateOffers() {
        val queue = LinkOutbox()
        queue.offerControl(byteArrayOf(1))
        queue.offerVideo(byteArrayOf(2))
        queue.offerAudio(byteArrayOf(3))
        assertTrue(queue.close())
        queue.offerControl(byteArrayOf(4))
        queue.offerVideo(byteArrayOf(5))
        queue.offerAudio(byteArrayOf(6))
        assertNull(queue.take())
        assertEquals(0L, queue.videoDropped)
        assertEquals(0L, queue.audioDropped)
        assertFalse(queue.close())
    }

    @Test
    fun prioritizesControlThenAudioAndKeepsNewestVideo() {
        val queue = LinkOutbox()
        queue.offerVideo(byteArrayOf(1))
        queue.offerVideo(byteArrayOf(2))
        queue.offerAudio(byteArrayOf(3))
        queue.offerControl(byteArrayOf(4))
        assertContentEquals(byteArrayOf(4), queue.take())
        assertContentEquals(byteArrayOf(3), queue.take())
        assertContentEquals(byteArrayOf(2), queue.take())
        assertEquals(1L, queue.videoDropped)
    }
}
