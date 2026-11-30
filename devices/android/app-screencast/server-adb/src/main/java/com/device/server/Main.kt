package com.device.server

import android.net.LocalServerSocket
import android.net.LocalSocket
import android.os.Looper
import android.os.Process
import android.util.Log
import com.device.media.HidCommand
import com.device.media.HostLink
import com.device.media.Messages
import com.device.media.Packet
import com.device.media.Proto
import com.device.media.TcpLink
import java.util.concurrent.LinkedBlockingQueue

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
        // ПК держит поток этого процесса открытым: закрылся (выход, обрыв) — завершаемся, чтобы сервер не висел.
        Thread({
            try {
                while (System.`in`.read() >= 0) {
                    // игнорируем содержимое
                }
            } catch (_: Exception) {
            }
            Log.i(TAG, "stdin закрыт, завершаюсь")
            System.exit(0)
        }, "stdin-watch").apply { isDaemon = true }.start()
        Looper.prepareMainLooper()
        val server = Server()
        Thread({ server.listen(socketName) }, "accept").start()
        Looper.loop()
    }

    class Server : HostLink.Listener {
        private val screen = ScreenInfo()
        private val injector = Injector(screen)
        private val capture = Capture(
            screen,
            onFrame = { jpeg, pts -> link?.offerVideo(Messages.videoFrame(jpeg, pts).encode()) },
            onGeometry = { events.add { sendDisplayInfo() } },
            onUnavailable = { why -> link?.sendControl(Messages.status(0, why).encode()) },
        )
        private var videoOn = false
        private var audioOn = false
        private val audio = AudioCap(
            onConfig = { rate, ch -> link?.sendControl(Messages.audioConfig(rate, ch).encode()) },
            onAudio = { pcm, pts -> link?.offerAudio(Messages.audioFrame(pcm, pts).encode()) },
            onUnavailable = { why ->
                val source = link
                events.add {
                    if (link === source) {
                        source?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "audio unavailable: $why").encode())
                        audioOn = false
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
                while (true) {
                    try {
                        events.take()()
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
            val attached = java.util.concurrent.CountDownLatch(1)
            events.add {
                try {
                    link?.let { previous ->
                        previous.close("новое соединение")
                        resetSession(previous, "новое соединение")
                    }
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
                when (packet.type) {
                    Proto.T_HELLO -> onHello()
                    Proto.T_PING -> source.sendControl(Messages.pong(packet.payload).encode())
                    Proto.T_SET_STREAM -> Messages.parseSetStream(packet.payload)?.let { onSetStream(it) }
                    Proto.T_REQUEST_FRAME -> capture.resend()
                    Proto.T_WAKE -> injector.wake()
                    else -> {}
                }
            }
        }

        override fun onHid(source: HostLink, cmd: HidCommand) {
            if (cmd.request != 57) return
            postInput(source, cmd.payload.size, 1024) {
                val unsupported = injector.handle(cmd.hidId, cmd.payload)
                if (unsupported != null) {
                    Log.w(TAG, "Ввод не поддержан: $unsupported")
                    source.sendControl(
                        Messages.status(Proto.STATUS_INPUT_UNSUPPORTED, "input unsupported: $unsupported").encode(),
                    )
                }
            }
        }

        override fun onClosed(source: HostLink, reason: String) {
            events.add { resetSession(source, reason) }
        }

        private fun resetSession(source: HostLink, reason: String) {
            if (link !== source) return
            Log.i(TAG, "Канал закрыт: $reason")
            link = null
            audioOn = false
            videoOn = false
            capture.stop()
            audio.stop()
            injector.releaseAll()
        }

        private fun onSetStream(st: com.device.media.SetStream) {
            capture.maxLongSide = maxOf(st.maxWidth, st.maxHeight)
            capture.jpegQuality = st.jpegQuality
            capture.maxFps = st.maxFps
            if (st.audio && !audioOn) {
                audioOn = true
                if (!audio.start()) {
                    audioOn = false
                    link?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "audio is stopping").encode())
                }
            } else if (!st.audio && audioOn) {
                audioOn = false
                audio.stop()
            }
            if (st.video && !videoOn) {
                videoOn = true
                capture.start()
            } else if (!st.video && videoOn) {
                videoOn = false
                capture.stop()
            }
            sendDisplayInfo()
        }

        private fun onHello() {
            val l = link ?: return
            l.sendControl(Messages.hello(Proto.CAP_VIDEO_JPEG or Proto.CAP_ROTATION or Proto.CAP_AUDIO_PCM, NAME).encode())
            sendDisplayInfo()
        }

        private fun sendDisplayInfo() {
            val l = link ?: return
            val d = screen.current()
            val (w, h) = capture.streamSize(d)
            l.sendControl(Messages.displayInfo(w, h, d.width, d.height, d.dpi, d.rotation).encode())
        }
    }
}
