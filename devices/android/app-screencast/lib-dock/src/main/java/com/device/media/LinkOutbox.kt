package com.device.media

import java.util.ArrayDeque

/** FIFO для команд и звука, один последний кадр видео. Закрытие освобождает очередь и будит запись. */
class LinkOutbox {
    private val lock = Object()
    private val control = ArrayDeque<ByteArray>()
    private val audio = ArrayDeque<ByteArray>()
    private var video: ByteArray? = null
    private var controlBytes = 0
    private var audioBytes = 0
    private var preferVideo = false

    @Volatile var closed = false
        private set
    @Volatile var videoDropped = 0L
        private set
    @Volatile var audioDropped = 0L
        private set

    fun offerControl(bytes: ByteArray): Boolean = synchronized(lock) {
        if (closed) return true
        if (control.size >= 128 || bytes.size > 1024 * 1024 - controlBytes) return false
        control.addLast(bytes)
        controlBytes += bytes.size
        lock.notifyAll()
        true
    }

    fun offerVideo(bytes: ByteArray) = synchronized(lock) {
        if (closed) return
        if (video != null) videoDropped++
        video = bytes
        lock.notifyAll()
    }

    fun discardVideo() = synchronized(lock) {
        video = null
    }

    fun discardAudio() = synchronized(lock) {
        audio.clear()
        audioBytes = 0
    }

    fun offerAudio(bytes: ByteArray) = synchronized(lock) {
        if (closed) return
        if (bytes.size > 64 * 1024) {
            audioDropped++
            return
        }
        while (audio.size >= 128 || bytes.size > 64 * 1024 - audioBytes) {
            audioBytes -= audio.removeFirst().size
            audioDropped++
        }
        audio.addLast(bytes)
        audioBytes += bytes.size
        lock.notifyAll()
    }

    fun take(): ByteArray? = synchronized(lock) {
        while (!closed && control.isEmpty() && audio.isEmpty() && video == null) lock.wait()
        if (closed) return null
        if (control.isNotEmpty()) return control.removeFirst().also { controlBytes -= it.size }
        if (audio.isNotEmpty() && (video == null || !preferVideo)) {
            preferVideo = true
            return audio.removeFirst().also { audioBytes -= it.size }
        }
        preferVideo = false
        video.also { video = null }
    }

    fun close(): Boolean = synchronized(lock) {
        if (closed) return false
        closed = true
        control.clear()
        audio.clear()
        video = null
        controlBytes = 0
        audioBytes = 0
        lock.notifyAll()
        true
    }
}
