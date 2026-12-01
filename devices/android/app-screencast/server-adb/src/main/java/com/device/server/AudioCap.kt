package com.device.server

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioRecord
import android.os.Build
import android.os.Looper
import android.os.Parcel
import android.os.SystemClock
import android.util.Log
import java.lang.ref.WeakReference

/**
 * Звук телефона без приложения и без диалога: `AudioRecord` с источником REMOTE_SUBMIX (то, что играет
 * телефон). Из процесса shell штатный конструктор не работает, поэтому объект собирается вручную через
 * закрытый `native_setup`, как у scrcpy; сигнатура зависит от версии Android, аргументы собираются по
 * списку параметров метода. PCM 16 бит, 48 кГц, стерео.
 */
class AudioCap(
    private val onConfig: (rate: Int, channels: Int) -> Unit,
    private val onAudio: (pcm: ByteArray, ptsUs: Long) -> Unit,
    private val onUnavailable: (why: String) -> Unit,
) {
    private val tag = "PcDockServer"

    private var thread: Thread? = null
    private var stopping = false

    @Synchronized
    fun start(): Boolean {
        if (thread != null) return !stopping
        stopping = false
        val worker = Thread({ loop() }, "audio")
        thread = worker
        try {
            worker.start()
        } catch (e: Throwable) {
            thread = null
            throw e
        }
        return true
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

    private fun loop() {
        var record: AudioRecord? = null
        var failure: String? = null
        val worker = Thread.currentThread()
        try {
            check(Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) { "захват звука требует Android 11+" }
            record = create()
            if (worker.isInterrupted) return
            record.startRecording()
            check(record.recordingState == AudioRecord.RECORDSTATE_RECORDING) { "AudioRecord не начал запись" }
            if (worker.isInterrupted) return
            synchronized(this) { if (!stopping) onConfig(RATE, CHANNELS) }
            val chunk = ByteArray(RATE / 50 * CHANNELS * 2)
            var offset = 0
            while (!worker.isInterrupted) {
                val n = record.read(chunk, offset, chunk.size - offset, AudioRecord.READ_NON_BLOCKING)
                check(n >= 0) { "чтение звука: $n" }
                if (n == 0) {
                    Thread.sleep(5)
                    continue
                }
                offset += n
                if (offset == chunk.size && !worker.isInterrupted) {
                    synchronized(this) {
                        if (!stopping) onAudio(chunk.copyOf(), SystemClock.elapsedRealtimeNanos() / 1000)
                    }
                    offset = 0
                }
            }
        } catch (_: InterruptedException) {
            // Остановка записи.
        } catch (e: Exception) {
            if (!worker.isInterrupted) {
                Log.e(tag, "Звук недоступен", e)
                failure = e.message ?: e.javaClass.simpleName
            }
        } finally {
            try {
                record?.let {
                    try {
                        it.stop()
                    } finally {
                        it.release()
                    }
                }
            } catch (e: Exception) {
                Log.w(tag, "Очистка AudioRecord", e)
            } finally {
                synchronized(this) {
                    try {
                        if (!stopping) failure?.let(onUnavailable)
                    } finally {
                        thread = null
                    }
                }
            }
        }
    }

    private fun field(name: String) = AudioRecord::class.java.getDeclaredField(name).apply { isAccessible = true }

    private fun create(): AudioRecord {
        val ctor = AudioRecord::class.java.getDeclaredConstructor(Long::class.javaPrimitiveType).apply { isAccessible = true }
        val stateField = field("mState")
        val scopes = ArrayList<AutoCloseable>()
        val record = ctor.newInstance(0L)
        var initialized = false
        try {
            field("mRecordingState").setInt(record, AudioRecord.RECORDSTATE_STOPPED)
            field("mInitializationLooper").set(record, Looper.myLooper() ?: Looper.getMainLooper())
            val attrs = AudioAttributes.Builder().apply {
                AudioAttributes.Builder::class.java.getMethod("setInternalCapturePreset", Int::class.javaPrimitiveType)
                    .invoke(this, SOURCE_REMOTE_SUBMIX)
            }.build()
            field("mAudioAttributes").set(record, attrs)
            AudioRecord::class.java.getDeclaredMethod(
                "audioParamCheck", Int::class.javaPrimitiveType, Int::class.javaPrimitiveType, Int::class.javaPrimitiveType,
            ).apply { isAccessible = true }.invoke(record, SOURCE_REMOTE_SUBMIX, RATE, ENCODING)
            field("mChannelCount").setInt(record, CHANNELS)
            field("mChannelMask").setInt(record, CHANNEL_MASK)
            val minSize = AudioRecord.getMinBufferSize(RATE, CHANNEL_MASK, ENCODING)
            check(minSize > 0) { "AudioRecord.getMinBufferSize вернул $minSize" }
            val bufSize = minSize * 8
            AudioRecord::class.java.getDeclaredMethod("audioBuffSizeCheck", Int::class.javaPrimitiveType)
                .apply { isAccessible = true }.invoke(record, bufSize)

            val session = intArrayOf(0) // AUDIO_SESSION_ID_GENERATE
            val setup = AudioRecord::class.java.declaredMethods.first { it.name == "native_setup" }.apply { isAccessible = true }
            val format = AudioFormat.Builder().setEncoding(ENCODING).setSampleRate(RATE).setChannelMask(CHANNEL_MASK).build()
            val args = ArrayList<Any?>()
            val ints = arrayListOf(CHANNEL_MASK, 0, format.encoding, bufSize)
            var arrays = 0
            for (t in setup.parameterTypes) {
                args += when {
                    t == Any::class.java && args.isEmpty() -> WeakReference(record)
                    t == Any::class.java -> attrs
                    t == IntArray::class.java -> if (arrays++ == 0) intArrayOf(RATE) else session
                    t == String::class.java -> Hidden.PACKAGE
                    t == Parcel::class.java -> {
                        val scope = attributionScope()
                        scopes += scope
                        scope.javaClass.getMethod("getParcel").invoke(scope) as Parcel
                    }
                    t == Long::class.javaPrimitiveType -> 0L
                    t == Int::class.javaPrimitiveType -> if (ints.isNotEmpty()) ints.removeAt(0) else 0
                    else -> throw IllegalStateException("native_setup: неизвестный параметр $t")
                }
            }
            val result = setup.invoke(record, *args.toTypedArray()) as Int
            if (result != AudioRecord.SUCCESS) throw IllegalStateException("native_setup вернул $result")
            stateField.setInt(record, AudioRecord.STATE_INITIALIZED)
            field("mSampleRate").setInt(record, RATE)
            field("mSessionId").setInt(record, session[0])
            initialized = true
            return record
        } finally {
            try {
                for (scope in scopes.asReversed()) {
                    try {
                        scope.close()
                    } catch (e: Exception) {
                        Log.w(tag, "Очистка AttributionSource", e)
                    }
                }
            } finally {
                if (!initialized) record.release()
            }
        }
    }

    /** Владелец Parcel для `AttributionSource` shell (Android 12+). */
    private fun attributionScope(): AutoCloseable {
        val cls = Class.forName("android.content.AttributionSource")
        val b = Class.forName("android.content.AttributionSource\$Builder")
            .getConstructor(Int::class.javaPrimitiveType).newInstance(SHELL_UID)
        b.javaClass.getMethod("setPackageName", String::class.java).invoke(b, Hidden.PACKAGE)
        val source = b.javaClass.getMethod("build").invoke(b)
        return cls.getMethod("asScopedParcelState").invoke(source) as AutoCloseable
    }

    companion object {
        const val RATE = 48000
        const val CHANNELS = 2
        private const val SOURCE_REMOTE_SUBMIX = 8
        private const val ENCODING = AudioFormat.ENCODING_PCM_16BIT
        private const val CHANNEL_MASK = AudioFormat.CHANNEL_IN_STEREO
        private const val SHELL_UID = 2000
    }
}
