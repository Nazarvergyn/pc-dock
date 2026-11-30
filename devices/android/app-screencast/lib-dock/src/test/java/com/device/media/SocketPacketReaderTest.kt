package com.device.media

import java.io.ByteArrayInputStream
import java.io.IOException
import java.net.SocketTimeoutException
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertIs

class SocketPacketReaderTest {
    @Test
    fun readsProtocolAndHidPacketsInOrder() {
        val payload = byteArrayOf(5, 6)
        val data = Packet(Proto.T_PING, 1, payload).encode()
        val hid = byteArrayOf(0xC0.toByte(), 57, 2, 0, 0, 0, 2, 0) + payload
        val reader = SocketPacketReader((data + hid).inputStream(), {})
        val packet = assertIs<SocketPacketReader.Message.Data>(reader.next()).packet
        assertEquals(Proto.T_PING, packet.type)
        assertEquals(1, packet.flags)
        assertContentEquals(payload, packet.payload)
        val command = assertIs<SocketPacketReader.Message.Hid>(reader.next()).command
        assertEquals(57, command.request)
        assertEquals(2, command.hidId)
        assertContentEquals(payload, command.payload)
    }

    @Test
    fun rejectsMalformedSignatureBeforeReadingBody() {
        val bytes = Packet(Proto.T_PING, 0, byteArrayOf(1)).encode()
        bytes[1] = 0
        val input = bytes.inputStream()
        val reader = SocketPacketReader(input, {})
        assertFailsWith<IOException> { reader.next() }
        assertEquals(1, input.available())
    }

    @Test
    fun partialReadsShareOneDeadlineAcrossHeaderAndPayload() {
        var now = 0L
        val bytes = Packet(Proto.T_PING, 0, byteArrayOf(1, 2, 3)).encode()
        val input = object : ByteArrayInputStream(bytes) {
            override fun read(b: ByteArray, off: Int, len: Int): Int {
                now += 600_000_000
                return super.read(b, off, minOf(1, len))
            }
        }
        val timeouts = mutableListOf<Int>()
        val reader = SocketPacketReader(input, { timeouts.add(it) }, { now })
        assertFailsWith<SocketTimeoutException> { reader.next() }
        assertEquals(listOf(0, 5000, 4400, 3800, 3200, 2600, 2000, 1400, 800, 200), timeouts)
        assertEquals(1, input.available())
    }
}
