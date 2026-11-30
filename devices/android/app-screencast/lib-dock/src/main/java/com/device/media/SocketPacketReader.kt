package com.device.media

import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.net.SocketTimeoutException
import java.nio.ByteBuffer
import java.nio.ByteOrder

internal class SocketPacketReader(
    private val input: InputStream,
    private val readTimeout: (Int) -> Unit,
    private val nanoTime: () -> Long = System::nanoTime,
) {
    sealed interface Message {
        val size: Int

        data class Data(val packet: Packet) : Message {
            override val size get() = Proto.HEADER_LEN + packet.payload.size
        }

        data class Hid(val command: HidCommand) : Message {
            override val size get() = 8 + command.payload.size
        }
    }

    /** Один срок на заголовок и тело. Между пакетами сокет может оставаться бездействующим. */
    fun next(): Message? {
        readTimeout(0)
        val first = input.read()
        if (first < 0) return null
        val deadline = nanoTime() + 5_000_000_000L
        return when (first) {
            Proto.MAGIC_P.toInt() and 0xFF -> {
                val header = readFully(Proto.HEADER_LEN - 1, deadline)
                if (header[0] != Proto.MAGIC_D) throw IOException("плохая сигнатура пакета")
                val size = ByteBuffer.wrap(header, 3, 4).int
                if (size !in 0..Proto.MAX_PAYLOAD) throw IOException("плохая длина пакета: $size")
                val payload = readFully(size, deadline)
                Message.Data(Packet(header[1].toInt() and 0xFF, header[2].toInt() and 0xFF, payload))
            }
            0xC0 -> {
                val header = ByteBuffer.wrap(readFully(7, deadline)).order(ByteOrder.LITTLE_ENDIAN)
                val request = header.get().toInt() and 0xFF
                val value = header.short.toInt() and 0xFFFF
                val size = header.getShort(5).toInt() and 0xFFFF
                Message.Hid(HidCommand(request, value, readFully(size, deadline)))
            }
            else -> throw IOException("неизвестная сигнатура пакета")
        }
    }

    private fun readFully(size: Int, deadline: Long): ByteArray {
        val bytes = ByteArray(size)
        var offset = 0
        while (offset < size) {
            val remaining = deadline - nanoTime()
            if (remaining <= 0) throw SocketTimeoutException("истёк срок чтения пакета")
            readTimeout(((remaining + 999_999) / 1_000_000).toInt())
            val n = input.read(bytes, offset, size - offset)
            if (n < 0) throw EOFException("неполный пакет")
            offset += n
        }
        return bytes
    }
}
