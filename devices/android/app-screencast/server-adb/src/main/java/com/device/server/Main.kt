package com.device.server

import android.net.LocalServerSocket
import android.net.LocalSocket
import android.os.Build
import android.os.SystemClock
import android.os.Looper
import android.os.Process
import android.util.Log
import com.device.media.HidCommand
import com.device.media.HostLink
import com.device.media.Messages
import com.device.media.Packet
import com.device.media.Proto
import com.device.media.TcpLink
import java.nio.ByteBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

/**
 * Сервер экрана и ввода для ADB-режима (решение 32). Запуск с ПК:
 * `adb shell CLASSPATH=/data/local/tmp/pcdock-server.apk app_process / com.device.server.Main [имя-сокета]`.
 *
 * Слушает abstract unix-сокет (по умолчанию `pcdock`); ПК пробрасывает его через
 * `adb forward tcp:N localabstract:pcdock`. Абстрактный сокет открыт всем приложениям, поэтому
 * владельца соединения проверяем по uid (shell или свой), чужие соединения закрываем.
 */
object Main {
    private const val TAG = "PcDockServer"
    private const val NAME = "pcdock-server/1.0"
    private const val SHELL_UID = 2000

    @JvmStatic
    fun main(args: Array<String>) {
        val socketName = args.firstOrNull() ?: "pcdock"
        Looper.prepareMainLooper()
        val server = Server()
        // ПК держит поток этого процесса открытым: закрылся (выход, обрыв) — завершаемся, чтобы сервер не висел.
        Thread({
            try {
                while (System.`in`.read() >= 0) {
                    // игнорируем содержимое
                }
            } catch (_: Exception) {
            }
            Log.i(TAG, "stdin закрыт, завершаюсь")
            server.releaseAtExit()
            System.exit(0)
        }, "stdin-watch").apply { isDaemon = true }.start()
        Thread({ server.listen(socketName) }, "accept").start()
        Looper.loop()
    }

    /** Пауза перед n-й повторной попыткой захвата: 2, 4, 8, 16, 32, 60, 60… с (pynelo, временно). */
    internal fun captureRetryMs(n: Int): Long = minOf(60_000L, 2000L shl (n - 1).coerceIn(0, 5))

    class Server : HostLink.Listener {
        private val screen = ScreenInfo()
        private val injector = Injector(screen)
        private var negotiated = false
        @Volatile private var reportedDisplay: DisplayState? = null
        private val mediaLock = Any()
        private val capture: Capture = Capture(
            screen,
            onFrame = { token, jpeg, pts ->
                captureFailures = 0
                synchronized(mediaLock) {
                    if (videoRequest === token) link?.offerVideo(Messages.videoFrame(jpeg, pts).encode())
                }
            },
            onGeometry = { token ->
                val source = link
                if (source != null && videoRequest === token) {
                    source.discardVideo()
                    sendDisplayInfo(source)
                }
            },
            onUnavailable = { token, why ->
                events.add {
                    if (videoRequest === token) {
                        videoRequest = null
                        // ВРЕМЕННО (pynelo, 07.12.2026): свой код статуса и растущая пауза 2 → 4 → … → 60 с вместо
                        // status(0) и повтора каждые 2 с — убрать, когда автор сделает своё; см.
                        // docs/pcdock-requests/server-adb-capture-api33.md (pynelo)
                        captureFailures++
                        val wait = captureRetryMs(captureFailures)
                        link?.sendControl(Messages.status(Proto.STATUS_CAPTURE_UNAVAILABLE,
                            "capture unavailable (attempt $captureFailures, retry in ${wait / 1000} s): $why").encode())
                        scheduleStreamRetry(wait)
                    }
                }
            },
        )
        @Volatile
        private var videoRequest: Any? = null
        /** Сбоев захвата подряд (сбрасывает первый кадр). */
        @Volatile private var captureFailures = 0
        private val supportsAudio = Build.VERSION.SDK_INT >= Build.VERSION_CODES.R
        @Volatile private var audioRequest: Any? = null
        private val audio = AudioCap(
            onConfig = { rate, ch -> link?.sendControl(Messages.audioConfig(rate, ch).encode()) },
            onAudio = { pcm, pts -> link?.offerAudio(Messages.audioFrame(pcm, pts).encode()) },
            onUnavailable = { why ->
                val source = link
                val request = audioRequest
                events.add {
                    if (request != null && audioRequest === request && link === source) {
                        source?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "audio unavailable: $why").encode())
                        audioRequest = null
                        scheduleStreamRetry()
                    }
                }
            },
        )

        // Всё, что трогает ввод и состояние сессии, выполняется одним потоком.
        private val events = LinkedBlockingQueue<() -> Unit>()

        @Volatile
        private var link: HostLink? = null

        init {
            Thread({
                var nextDisplayPoll = 0L
                while (true) {
                    try {
                        val watching = negotiated && videoRequest == null
                        if (watching && SystemClock.elapsedRealtime() >= nextDisplayPoll) {
                            nextDisplayPoll = SystemClock.elapsedRealtime() + 500
                            if (screen.current() != reportedDisplay) sendDisplayInfo()
                        }
                        if (watching) {
                            val delay = (nextDisplayPoll - SystemClock.elapsedRealtime()).coerceAtLeast(0)
                            events.poll(delay, TimeUnit.MILLISECONDS)?.invoke()
                        } else {
                            events.take()()
                        }
                    } catch (e: Throwable) {
                        Log.e(TAG, "Сбой обработчика", e)
                    }
                }
            }, "events").apply { isDaemon = true }.start()
        }

        fun listen(name: String) {
            val server = LocalServerSocket(name)
            Log.i(TAG, "Слушаю localabstract:$name")
            while (true) {
                val socket = server.accept()
                if (!allowed(socket)) {
                    Log.w(TAG, "Чужое соединение отклонено")
                    socket.close()
                    continue
                }
                attach(socket)
            }
        }

        private fun allowed(socket: LocalSocket): Boolean {
            val uid = socket.peerCredentials.uid
            return uid == SHELL_UID || uid == Process.myUid() || uid == 0
        }

        private fun attach(socket: LocalSocket) {
            val attached = CountDownLatch(1)
            events.add {
                try {
                    link?.let { previous ->
                        previous.close("новое соединение")
                        resetSession(previous, "новое соединение")
                    }
                    injector.releaseAll()?.let { error(it) }
                    val l = TcpLink(socket, this)
                    link = l
                    Log.i(TAG, "ПК подключён, жду HELLO")
                    l.start()
                } catch (e: Exception) {
                    socket.close()
                    throw e
                } finally {
                    attached.countDown()
                }
            }
            attached.await()
        }

        private val inputSlots = java.util.concurrent.Semaphore(64)

        private fun postInput(source: HostLink, size: Int, limit: Int, process: () -> Unit) {
            if (source.isClosed) return
            if (size > limit || !inputSlots.tryAcquire()) {
                source.close("превышен лимит входящих пакетов")
                return
            }
            events.add {
                try {
                    if (link === source && !source.isClosed) process()
                } finally {
                    inputSlots.release()
                }
            }
        }

        override fun onPacket(source: HostLink, packet: Packet) {
            postInput(source, packet.payload.size, 16 * 1024 + 4) {
                if (!negotiated && packet.type != Proto.T_HELLO) return@postInput
                when (packet.type) {
                    Proto.T_HELLO -> onHello(source, packet)
                    Proto.T_PING -> source.sendControl(Messages.pong(packet.payload).encode())
                    Proto.T_SET_STREAM -> Messages.parseSetStream(packet.payload)?.let { onSetStream(it) }
                    Proto.T_REQUEST_FRAME -> capture.resend()
                    Proto.T_WAKE -> injector.wake()?.let { inputFailed(source, it) }
                    Proto.T_ADB_INPUT -> onConfirmedInput(source, packet)
                    else -> {}
                }
            }
        }

        // u32 req, затем последовательность {u8 HID id, u16 длина, отчёт}.
        // Флаг 1 отменяет все удерживаемые события независимо от состояния хоста.
        private fun onConfirmedInput(source: HostLink, packet: Packet) {
            val data = ByteBuffer.wrap(packet.payload)
            if (data.remaining() < 4) {
                source.close("неполный пакет ввода")
                return
            }
            val req = data.int
            val error = try {
                when (packet.flags) {
                    0 -> {
                        val reports = ArrayList<Pair<Int, ByteArray>>()
                        while (data.hasRemaining()) {
                            require(data.remaining() >= 3) { "неполный HID-отчёт" }
                            val id = data.get().toInt() and 0xFF
                            val size = data.short.toInt() and 0xFFFF
                            require(id in 1..3 && size in 1..1024 && size <= data.remaining()) { "неверный HID-отчёт" }
                            reports.add(id to ByteArray(size).also { data.get(it) })
                        }
                        var failure: String? = null
                        for ((id, report) in reports) {
                            failure = injector.handle(id, report, confirmed = true)
                            if (failure != null) break
                        }
                        failure
                    }
                    1 -> {
                        require(!data.hasRemaining()) { "лишние данные в ReleaseAll" }
                        injector.releaseAll()
                    }
                    else -> "неизвестный флаг пакета ввода"
                }
            } catch (exception: Exception) {
                exception.message ?: exception.javaClass.simpleName
            }
            source.sendControl(Messages.commandResult(req, error == null, error ?: "").encode())
        }

        fun releaseAtExit() {
            val released = CountDownLatch(1)
            events.add {
                try {
                    link?.close("завершение ADB-сервера")
                    injector.releaseAll()
                } finally {
                    released.countDown()
                }
            }
            released.await(4, TimeUnit.SECONDS)
        }

        override fun onHid(source: HostLink, cmd: HidCommand) {
            if (cmd.request != 57) return
            postInput(source, cmd.payload.size, 1024) {
                if (!negotiated) return@postInput
                injector.handle(cmd.hidId, cmd.payload)?.let { error ->
                    inputFailed(source, error)
                    if (cmd.payload.size == 14 && cmd.payload[0].toInt() == 1 &&
                        cmd.payload[1].toInt() and 1 == 0
                    ) {
                        source.close("не удалось отпустить касание: $error")
                    }
                }
            }
        }

        private fun inputFailed(source: HostLink, error: String) {
            Log.w(TAG, "Сбой ввода: $error")
            source.sendControl(Messages.status(Proto.STATUS_INPUT_UNSUPPORTED, error).encode())
        }

        override fun onClosed(source: HostLink, reason: String) {
            events.add { resetSession(source, reason) }
        }

        private fun resetSession(source: HostLink, reason: String) {
            if (link !== source) return
            Log.i(TAG, "Канал закрыт: $reason")
            link = null
            negotiated = false
            reportedDisplay = null
            requestedStream = null
            audioRequest = null
            videoRequest = null
            capture.stop()
            audio.stop()
            injector.releaseAll()
        }

        private var requestedStream: com.device.media.SetStream? = null
        private var retryPending = false

        private fun scheduleStreamRetry(delayMs: Long = 2000) {
            if (retryPending || requestedStream == null) return
            retryPending = true
            Thread({
                Thread.sleep(delayMs)
                events.add {
                    retryPending = false
                    requestedStream?.let(::onSetStream)
                }
            }, "capture-retry").apply { isDaemon = true }.start()
        }

        private fun onSetStream(st: com.device.media.SetStream) {
            requestedStream = st
            capture.setSizeLimit(st.maxWidth, st.maxHeight, st.video && videoRequest != null)
            capture.jpegQuality = st.jpegQuality
            capture.maxFps = st.maxFps
            if (st.audio && !supportsAudio) {
                link?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "audio requires Android 11+").encode())
            } else if (st.audio && audioRequest == null) {
                audioRequest = Any()
                if (!audio.start()) {
                    audioRequest = null
                    scheduleStreamRetry()
                    link?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "audio is stopping").encode())
                }
            } else if (!st.audio) {
                audioRequest = null
                audio.stop()
                link?.discardAudio()
            }
            if (st.video && videoRequest == null) {
                val token = Any()
                videoRequest = token
                capture.start(token)
            } else if (!st.video) {
                synchronized(mediaLock) {
                    videoRequest = null
                    link?.discardVideo()
                }
                capture.stop()
            }
            if (!st.video) sendDisplayInfo()
        }

        private fun onHello(l: HostLink, packet: Packet) {
            val hello = Messages.parseHello(packet.payload)
            if (hello == null || hello.role != 0 || Proto.VERSION !in hello.versionMin..hello.versionMax) {
                l.sendControl(Messages.error(Proto.ERR_UNSUPPORTED_VERSION, "expected host HELLO for version ${Proto.VERSION}").encode())
                return
            }
            negotiated = true
            var caps = Proto.CAP_VIDEO_JPEG or Proto.CAP_ROTATION or Proto.CAP_ADB_INPUT_ACK
            if (supportsAudio) caps = caps or Proto.CAP_AUDIO_PCM
            l.sendControl(Messages.hello(caps, NAME).encode())
            sendDisplayInfo()
        }

        private fun sendDisplayInfo(source: HostLink? = link) {
            val l = source ?: return
            val actual = capture.geometry.takeIf { videoRequest != null }
            val d = actual?.display ?: screen.current()
            val (w, h) = if (actual == null) capture.streamSize(d) else Pair(actual.width, actual.height)
            reportedDisplay = d
            l.sendControl(Messages.displayInfo(w, h, d.width, d.height, d.dpi, d.rotation).encode())
        }
    }
}
