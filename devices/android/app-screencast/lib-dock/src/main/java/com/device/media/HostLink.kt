package com.device.media

import android.net.LocalSocket
import android.util.Log
import java.io.DataOutputStream
import java.io.IOException
import java.net.Socket

/**
 * Канал к ПК: USB-аксессуар ([Link]) или TCP-сокет через ADB-проброс ([TcpLink]).
 * Сервис держит один активный канал: режимы взаимоисключающие на одном кабеле.
 */
interface HostLink {
    interface Listener {
        /** Вызывается из потока чтения. */
        fun onPacket(source: HostLink, packet: Packet)

        /** Вызывается один раз при закрытии канала, из любого потока. */
        fun onClosed(source: HostLink, reason: String)

        /** HID-команда из ADB-канала (по USB её глотает ядро, сюда не приходит). */
        fun onHid(source: HostLink, cmd: HidCommand) {}
    }

    val isClosed: Boolean
    val bytesWritten: Long
    val packetsWritten: Long
    val videoDropped: Long
    val audioDropped: Long
    val maxWriteMs: Long
    val bytesRead: Long

    fun start()
    fun sendControl(bytes: ByteArray)
    fun offerVideo(bytes: ByteArray)
    fun discardVideo()
    fun discardAudio()
    fun offerAudio(bytes: ByteArray)
    fun close(reason: String)
}

/**
 * HID-команда из ADB-канала: control-пакет демона (шапка 0xC0).
 * `request` 57 = событие HID, `hidId` 1 тач / 2 клавиатура / 3 мышь.
 */
data class HidCommand(val request: Int, val hidId: Int, val payload: ByteArray)

/**
 * Канал к ПК через ADB-проброс: ServerSocket на localhost, дальше те же пакеты v2.
 * HID идёт control-пакетами с шапкой 0xC0 (по USB их глотает ядро, здесь их видит приложение
 * и переводит во ввод через accessibility-мост).
 */
class TcpLink private constructor(
    inputStream: java.io.InputStream,
    outputStream: java.io.OutputStream,
    private val closeable: java.io.Closeable,
    private val listener: HostLink.Listener,
    readTimeout: (Int) -> Unit,
) : HostLink {
    constructor(socket: Socket, listener: HostLink.Listener) :
        this(socket.getInputStream(), socket.getOutputStream(), socket, listener, { socket.soTimeout = it })

    constructor(socket: LocalSocket, listener: HostLink.Listener) :
        this(socket.inputStream, socket.outputStream, socket, listener, { socket.soTimeout = it })

    private val tag = "DeviceMedia"

    private val input = SocketPacketReader(inputStream, readTimeout)
    private val output = DataOutputStream(outputStream)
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

    private val reader = Thread({ readLoop() }, "tcp-reader")
    private val writer = Thread({ writeLoop() }, "tcp-writer")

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
        Log.w(tag, "Канал TCP закрыт: $reason")
        try {
            closeable.close()
        } catch (_: IOException) {
        }
        listener.onClosed(this, reason)
    }

    private fun readLoop() {
        try {
            while (!isClosed) {
                val message = input.next()
                if (message == null) {
                    close("конец потока чтения")
                    return
                }
                bytesRead += message.size
                when (message) {
                    is SocketPacketReader.Message.Data -> listener.onPacket(this, message.packet)
                    is SocketPacketReader.Message.Hid -> listener.onHid(this, message.command)
                }
            }
        } catch (e: IOException) {
            close("ошибка чтения: ${e.message}")
        } catch (e: Exception) {
            Log.e(tag, "Сбой потока чтения TCP", e)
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
