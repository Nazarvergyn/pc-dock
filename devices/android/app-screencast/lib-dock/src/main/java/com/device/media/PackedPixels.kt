package com.device.media

import java.nio.ByteBuffer

class PackedPixels {
    private var storage: ByteBuffer? = null

    fun pack(source: ByteBuffer, rowBytes: Int, height: Int, stride: Int): ByteBuffer {
        if (rowBytes == stride) return source
        val size = rowBytes * height
        val packed = storage?.takeIf { it.capacity() == size }
            ?: ByteBuffer.allocateDirect(size).also { storage = it }
        val input = source.duplicate()
        val start = input.position()
        val end = input.limit()
        packed.clear()
        for (row in 0 until height) {
            val offset = start + row * stride
            input.limit(end)
            input.position(offset)
            input.limit(offset + rowBytes)
            packed.put(input)
        }
        packed.flip()
        return packed
    }

    fun clear() {
        storage = null
    }
}
