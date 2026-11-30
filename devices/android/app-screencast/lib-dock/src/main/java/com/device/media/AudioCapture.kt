package com.device.media

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.projection.MediaProjection
import android.os.Build
import android.os.SystemClock
import android.util.Log
import androidx.annotation.RequiresApi

/**
 * Захват звука приложений через ту же MediaProjection, что и видео (Android 10+).
 * Отдельного диалога не нужно: разрешение на проекцию уже дано.
 *
 * Формат фиксированный: PCM s16le, 48000 Гц, стерео. Кадр ~20мс (3840 байт).
 * Приложения могут запретить захват своего звука — тогда придёт тишина.
 */
@RequiresApi(Build.VERSION_CODES.Q)
class AudioCapture(
    private val projection: MediaProjection,
    private val listener: Listener,
) {
    interface Listener {
        fun onPcm(data: ByteArray, ptsUs: Long)
        fun onError(message: String)
    }

    companion object {
        const val SAMPLE_RATE = 48000
        const val CHANNELS = 2
        private const val FRAME_MS = 20
        private const val FRAME_BYTES = SAMPLE_RATE * CHANNELS * 2 * FRAME_MS / 1000
    }

    private val tag = "DeviceMedia"
    private var thread: Thread? = null
    private var stopping = false

    @Synchronized
    fun start(): Boolean {
        if (thread != null) return !stopping
        stopping = false
        try {
            val capture = AudioPlaybackCaptureConfiguration.Builder(projection)
                .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                .addMatchingUsage(AudioAttributes.USAGE_GAME)
                .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                .build()
            val format = AudioFormat.Builder()
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(SAMPLE_RATE)
                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                .build()
            val minBuf = AudioRecord.getMinBufferSize(
                SAMPLE_RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT
            )
            check(minBuf > 0) { "AudioRecord.getMinBufferSize вернул $minBuf" }
            val rec = AudioRecord.Builder()
                .setAudioPlaybackCaptureConfig(capture)
                .setAudioFormat(format)
                .setBufferSizeInBytes(maxOf(minBuf * 4, FRAME_BYTES * 4))
                .build()
            var handedOff = false
            try {
                check(rec.state == AudioRecord.STATE_INITIALIZED) { "AudioRecord не инициализирован" }
                rec.startRecording()
                check(rec.recordingState == AudioRecord.RECORDSTATE_RECORDING) { "AudioRecord не начал запись" }
                val worker = Thread({ readLoop(rec) }, "audio-capture")
                thread = worker
                worker.start()
                handedOff = true
            } finally {
                if (!handedOff) {
                    thread = null
                    release(rec)
                }
            }
            Log.d(tag, "Захват звука запущен: PCM $SAMPLE_RATE Гц стерео, кадр ${FRAME_BYTES}Б")
            return true
        } catch (e: Exception) {
            listener.onError("не удалось запустить захват звука: $e")
            return false
        }
    }

    private fun readLoop(rec: AudioRecord) {
        var failure: String? = null
        try {
            val buf = ByteArray(FRAME_BYTES)
            val worker = Thread.currentThread()
            var offset = 0
            while (!worker.isInterrupted) {
                val n = rec.read(buf, offset, buf.size - offset, AudioRecord.READ_NON_BLOCKING)
                check(n >= 0) { "AudioRecord.read вернул $n" }
                if (n == 0) {
                    Thread.sleep(5)
                    continue
                }
                offset += n
                if (offset == buf.size && !worker.isInterrupted) {
                    listener.onPcm(buf.copyOf(), SystemClock.elapsedRealtimeNanos() / 1000)
                    offset = 0
                }
            }
        } catch (_: InterruptedException) {
            // Остановка записи.
        } catch (e: Exception) {
            if (!Thread.currentThread().isInterrupted) failure = "сбой чтения звука: $e"
        } finally {
            try {
                release(rec)
            } finally {
                synchronized(this) { thread = null }
            }
        }
        failure?.let(listener::onError)
    }

    private fun release(rec: AudioRecord) {
        try {
            rec.stop()
        } catch (e: Exception) {
            Log.d(tag, "Остановка AudioRecord: $e")
        } finally {
            try {
                rec.release()
            } catch (e: Exception) {
                Log.w(tag, "Освобождение AudioRecord: $e")
            }
        }
    }

    fun stop() {
        val worker = synchronized(this) {
            thread?.also {
                stopping = true
                it.interrupt()
            }
        }
        if (worker != null && worker !== Thread.currentThread()) {
            try {
                worker.join(500)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
    }
}
