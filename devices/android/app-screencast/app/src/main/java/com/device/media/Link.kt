package com.device.media

import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException

/**
 * Канал к ПК поверх USB-аксессуара: отдельные потоки чтения и записи.
 *
 * Запись в USB блокируется, пока ПК не читает (наблюдалось до 109 с), поэтому она идёт в своём потоке:
 * управляющие пакеты уходят в порядке очереди, а видео держится как «последний кадр» — старые отбрасываются.
 */
class Link(
    private val pfd: ParcelFileDescriptor,
    private val listener: HostLink.Listener,
) : HostLink {

    private val tag = "DeviceMedia"
    private val input = FileInputStream(pfd.fileDescriptor)
    private val output = FileOutputStream(pfd.fileDescriptor)
    private val outbox = LinkOutbox()

    @Volatile
    override var bytesWritten = 0L; private set

    @Volatile
    override var packetsWritten = 0L; private set

    override val videoDropped: Long get() = outbox.videoDropped
    override val audioDropped: Long get() = outbox.audioDropped

    @Volatile
    override var maxWriteMs = 0L; private set

    @Volatile
    override var bytesRead = 0L; private set

    private val reader = Thread({ readLoop() }, "usb-reader")
    private val writer = Thread({ writeLoop() }, "usb-writer")

    override fun start() {
        reader.start()
        writer.start()
    }

    override val isClosed: Boolean get() = outbox.closed

    override fun sendControl(bytes: ByteArray) {
        if (!outbox.offerControl(bytes)) close("переполнена очередь управляющих пакетов")
    }

    override fun offerVideo(bytes: ByteArray) = outbox.offerVideo(bytes)
    override fun discardAudio() = outbox.discardAudio()
    override fun discardVideo() = outbox.discardVideo()
    override fun offerAudio(bytes: ByteArray) = outbox.offerAudio(bytes)

    override fun close(reason: String) {
        if (!outbox.close()) return
        Log.w(tag, "Канал USB закрыт: $reason")
        try {
            input.close()
        } catch (_: IOException) {
        }
        try {
            output.close()
        } catch (_: IOException) {
        }
        try {
            pfd.close()
        } catch (_: IOException) {
        }
        listener.onClosed(this, reason)
    }

    private fun readLoop() {
        val packets = PacketReader()
        val buf = ByteArray(16 * 1024)
        try {
            while (!isClosed) {
                val n = input.read(buf)
                if (n < 0) {
                    close("конец потока чтения")
                    return
                }
                bytesRead += n
                packets.push(buf, n)
                while (true) {
                    val p = packets.next() ?: break
                    listener.onPacket(this, p)
                }
            }
        } catch (e: IOException) {
            close("ошибка чтения: ${e.message}")
        } catch (e: Exception) {
            Log.e(tag, "Сбой потока чтения", e)
            close("сбой чтения: $e")
        }
    }

    private fun writeLoop() {
        try {
            while (true) {
                val item = outbox.take() ?: return
                val t0 = System.nanoTime()
                output.write(item)
                output.flush()
                val ms = (System.nanoTime() - t0) / 1_000_000
                if (ms > maxWriteMs) maxWriteMs = ms
                bytesWritten += item.size
                packetsWritten++
            }
        } catch (e: IOException) {
            close("ошибка записи: ${e.message}")
        } catch (e: InterruptedException) {
            close("поток записи прерван")
        }
    }
}
