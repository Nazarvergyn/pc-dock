package com.device.media

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.MediaMuxer
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.FloatBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * Добавка pynelo (временно, pynelo docs/pcdock-requests/screen-record.md): одна запись экрана в mp4 (H.264) через
 * ту же MediaProjection, что даёт кадры для ПК. С Android 14 проекция создаёт только один VirtualDisplay, поэтому на
 * время записи он пишет в [SurfaceTexture], а GL рисует каждый кадр в два места: вход видеокодера и прежний
 * ImageReader службы (кадры JPEG на ПК идут как раньше). Конец записи — VirtualDisplay снова пишет прямо в ImageReader
 * ([ScreenCaptureService.detachRecorder]).
 *
 * GL и SurfaceTexture живут в своём потоке [gl]; выход кодера → MediaMuxer — в потоке [drain].
 */
class ScreenRecorder(
    val id: String,
    val file: File,
    /** Короткая сторона видео (0 — как экран), кратно 16 */
    private val shortSide: Int,
    private val bitrate: Int,
) {
    companion object {
        private const val TAG = "DeviceMedia"
        private const val MIME = MediaFormat.MIMETYPE_VIDEO_AVC
        private const val ALIGN = 16
        private const val EGL_RECORDABLE_ANDROID = 0x3142

        /** Сторона, кратная 16 (ближайшая): аппаратные кодеры H.264 части телефонов не берут другие (OPPO Reno8 T) */
        fun align(x: Int) = maxOf(ALIGN, (x + ALIGN / 2) / ALIGN * ALIGN)

        private const val VS = """
            attribute vec4 aPos;
            attribute vec4 aTex;
            uniform mat4 uTex;
            varying vec2 vTex;
            void main() { gl_Position = aPos; vTex = (uTex * aTex).xy; }
        """
        private const val FS = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vTex;
            uniform samplerExternalOES sTex;
            void main() { gl_FragColor = texture2D(sTex, vTex); }
        """
    }

    /** Ошибка с кодом для ответа хосту (`no_projection`, `busy`, `encoder_failed`) */
    class Failure(val code: String, message: String) : Exception(message)

    var width = 0
        private set
    var height = 0
        private set
    private val startedAt = SystemClock.elapsedRealtime()

    private val gl = HandlerThread("rec-gl").also { it.start() }
    private val glHandler = Handler(gl.looper)
    private var codec: MediaCodec? = null
    private var muxer: MediaMuxer? = null
    private var drain: Thread? = null
    @Volatile private var drawing = false

    private var eglDisplay: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var eglContext: EGLContext = EGL14.EGL_NO_CONTEXT
    private var eglConfig: EGLConfig? = null
    private var encSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var mirrorSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var mirrorW = 0
    private var mirrorH = 0
    private var srcW = 0
    private var srcH = 0
    private var texture = 0
    private var program = 0
    private var surfaceTexture: SurfaceTexture? = null
    private var input: Surface? = null
    private val matrix = FloatArray(16)
    private val quad: FloatBuffer = floatBuffer(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f)
    private val uv: FloatBuffer = floatBuffer(0f, 0f, 1f, 0f, 0f, 1f, 1f, 1f)

    // Выход кодера (поток drain)
    @Volatile private var muxerStarted = false
    @Volatile private var frames = 0
    @Volatile private var firstPtsUs = -1L
    @Volatile private var lastPtsUs = 0L
    @Volatile private var drainError: String? = null

    private fun floatBuffer(vararg v: Float): FloatBuffer =
        ByteBuffer.allocateDirect(v.size * 4).order(ByteOrder.nativeOrder()).asFloatBuffer().put(v).also { it.position(0) }

    /** Размер видео по экрану `screenW×screenH` (в текущей ориентации): короткая сторона — [shortSide], обе кратны 16 */
    private fun videoSize(screenW: Int, screenH: Int): Pair<Int, Int> {
        val sShort = minOf(screenW, screenH)
        val sLong = maxOf(screenW, screenH)
        val short = if (shortSide <= 0) sShort else minOf(shortSide, sShort)
        val long = Math.round(short.toDouble() * sLong / sShort).toInt()
        val (a, b) = align(short) to align(long)
        return if (screenW <= screenH) a to b else b to a
    }

    /**
     * Размер VirtualDisplay на время записи: не меньше видео (иначе кодер растягивает мелкие кадры) и не меньше кадров
     * для ПК (`streamW×streamH`), не больше экрана; пропорции экрана.
     */
    fun sourceSize(screenW: Int, screenH: Int, streamW: Int, streamH: Int): Pair<Int, Int> {
        val need = maxOf(minOf(width, height), minOf(streamW, streamH))
        val sShort = minOf(screenW, screenH)
        if (need >= sShort) return (screenW and 1.inv()) to (screenH and 1.inv())
        if (minOf(streamW, streamH) >= need) return streamW to streamH
        val scale = need.toDouble() / sShort
        return ((screenW * scale).toInt() and 1.inv()) to ((screenH * scale).toInt() and 1.inv())
    }

    private fun <T> onGl(block: () -> T): T {
        val latch = CountDownLatch(1)
        var result: Result<T>? = null
        if (!glHandler.post { result = runCatching(block); latch.countDown() }) throw Failure("encoder_failed", "поток записи остановлен")
        if (!latch.await(10, TimeUnit.SECONDS)) throw Failure("encoder_failed", "поток записи не ответил за 10 с")
        return result!!.getOrThrow()
    }

    /** Подготовить кодер и GL под экран `screenW×screenH`; видео — размер по [videoSize]. Вызывать до [begin] */
    fun prepare(screenW: Int, screenH: Int) {
        var (w, h) = videoSize(screenW, screenH)
        val caps = try {
            MediaCodec.createEncoderByType(MIME).also { codec = it }.codecInfo.getCapabilitiesForType(MIME).videoCapabilities
        } catch (e: Exception) {
            throw Failure("encoder_failed", "нет кодера H.264: ${e.message}")
        }
        // Кодер не берёт размер — меньше по шагам (обычные размеры поддерживает любой кодер H.264)
        for (s in intArrayOf(1080, 720, 540, 480, 360)) {
            if (caps.isSizeSupported(w, h)) break
            val (a, b) = Pair(minOf(w, h), maxOf(w, h))
            if (a <= s) continue
            val nb = align(Math.round(s.toDouble() * b / a).toInt())
            if (w <= h) { w = align(s); h = nb } else { w = nb; h = align(s) }
        }
        width = w
        height = h
    }

    /**
     * Запустить запись: VirtualDisplay будет писать в возвращённую поверхность размером `srcW×srcH`; кадры для ПК —
     * [mirror] после того, как VirtualDisplay отпустит ImageReader. Ошибка — [Failure] с кодом.
     */
    fun begin(srcW: Int, srcH: Int): Surface = onGl {
        val c = codec ?: throw Failure("encoder_failed", "кодер не подготовлен")
        try {
            val f = MediaFormat.createVideoFormat(MIME, width, height)
            f.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            f.setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
            f.setInteger(MediaFormat.KEY_FRAME_RATE, 30)
            f.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            // Неподвижный экран кадров не даёт: кодер повторяет последний, иначе видео «короче» прогона
            f.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 200_000)
            c.configure(f, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            val encInput = c.createInputSurface()
            setupEgl(encInput)
            muxer = MediaMuxer(file.absolutePath, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4)
            c.start()
        } catch (e: Failure) {
            throw e
        } catch (e: Exception) {
            throw Failure("encoder_failed", "${width}x$height ${bitrate / 1000} кбит/с: ${e.message ?: e.javaClass.simpleName}")
        }
        drain = Thread({ drainLoop() }, "rec-drain").also { it.start() }
        val st = SurfaceTexture(texture)
        st.setDefaultBufferSize(srcW, srcH)
        this.srcW = srcW
        this.srcH = srcH
        st.setOnFrameAvailableListener({ onFrame() }, glHandler)
        surfaceTexture = st
        drawing = true
        Surface(st).also { input = it }
    }

    /** Кадры для ПК — ещё и в `mirror` (ImageReader службы; VirtualDisplay к нему уже не подключён) */
    fun mirror(mirror: Surface, mirrorW: Int, mirrorH: Int) = onGl { setMirror(mirror, mirrorW, mirrorH) }

    /** Отпустить ImageReader кадров для ПК (до того, как VirtualDisplay снова подключится к нему) */
    fun dropMirror() = onGl {
        pendingMirror = null
        if (mirrorSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(eglDisplay, encSurface, encSurface, eglContext)
            EGL14.eglDestroySurface(eglDisplay, mirrorSurface)
            mirrorSurface = EGL14.EGL_NO_SURFACE
        }
    }

    /** Экран повернулся или изменился поток для ПК: новый ImageReader и размер VirtualDisplay */
    fun retarget(mirror: Surface, mirrorW: Int, mirrorH: Int, srcW: Int, srcH: Int) = onGl {
        surfaceTexture?.setDefaultBufferSize(srcW, srcH)
        this.srcW = srcW
        this.srcH = srcH
        setMirror(mirror, mirrorW, mirrorH)
    }

    private fun setupEgl(encInput: Surface) {
        eglDisplay = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        val ver = IntArray(2)
        check(EGL14.eglInitialize(eglDisplay, ver, 0, ver, 1)) { "eglInitialize" }
        val attrs = intArrayOf(
            EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8, EGL14.EGL_ALPHA_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT, EGL_RECORDABLE_ANDROID, 1,
            EGL14.EGL_SURFACE_TYPE, EGL14.EGL_WINDOW_BIT, EGL14.EGL_NONE,
        )
        val configs = arrayOfNulls<EGLConfig>(1)
        val n = IntArray(1)
        check(EGL14.eglChooseConfig(eglDisplay, attrs, 0, configs, 0, 1, n, 0) && n[0] > 0) { "eglChooseConfig" }
        eglConfig = configs[0]
        eglContext = EGL14.eglCreateContext(
            eglDisplay, eglConfig, EGL14.EGL_NO_CONTEXT, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0,
        )
        check(eglContext != EGL14.EGL_NO_CONTEXT) { "eglCreateContext" }
        encSurface = EGL14.eglCreateWindowSurface(eglDisplay, eglConfig, encInput, intArrayOf(EGL14.EGL_NONE), 0)
        check(encSurface != EGL14.EGL_NO_SURFACE) { "eglCreateWindowSurface (кодер)" }
        check(EGL14.eglMakeCurrent(eglDisplay, encSurface, encSurface, eglContext)) { "eglMakeCurrent" }
        program = buildProgram()
        val tex = IntArray(1)
        GLES20.glGenTextures(1, tex, 0)
        texture = tex[0]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texture)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
    }

    /** Поверхность кадров для ПК (ImageReader службы); старую — освободить до закрытия её ImageReader */
    private fun setMirror(mirror: Surface, w: Int, h: Int) {
        if (mirrorSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(eglDisplay, encSurface, encSurface, eglContext)
            EGL14.eglDestroySurface(eglDisplay, mirrorSurface)
            mirrorSurface = EGL14.EGL_NO_SURFACE
        }
        pendingMirror = mirror
        mirrorW = w
        mirrorH = h
        mirrorTries = 0
        connectMirror()
    }

    // ImageReader, к которому GL ещё не подключился: VirtualDisplay отпускает прежнюю поверхность не сразу (SurfaceFlinger,
    // со следующей композиции; Galaxy S22 14.12.2026 — «already connected»), поэтому подключаемся с повтором на кадрах
    private var pendingMirror: Surface? = null
    private var mirrorTries = 0
    private var mirrorNextMs = 0L

    private fun connectMirror() {
        val mirror = pendingMirror ?: return
        val now = SystemClock.uptimeMillis()
        if (now < mirrorNextMs) return
        val s = EGL14.eglCreateWindowSurface(eglDisplay, eglConfig, mirror, intArrayOf(EGL14.EGL_NONE), 0)
        if (s == EGL14.EGL_NO_SURFACE) {
            val err = EGL14.eglGetError()
            mirrorTries++
            mirrorNextMs = now + 100
            if (mirrorTries == 50) {
                Log.w(TAG, "Запись: нет поверхности кадров для ПК 5 с (0x${Integer.toHexString(err)}) — пробую дальше, кадры на ПК стоят")
            }
            return
        }
        pendingMirror = null
        if (mirrorTries > 0) Log.d(TAG, "Запись: кадры для ПК идут (попыток подключения $mirrorTries)")
        mirrorSurface = s
        EGL14.eglMakeCurrent(eglDisplay, mirrorSurface, mirrorSurface, eglContext)
        // Не ждать ImageReader: кадр для ПК можно пропустить, запись — нет
        EGL14.eglSwapInterval(eglDisplay, 0)
        EGL14.eglMakeCurrent(eglDisplay, encSurface, encSurface, eglContext)
    }

    private fun buildProgram(): Int {
        fun shader(type: Int, src: String): Int {
            val s = GLES20.glCreateShader(type)
            GLES20.glShaderSource(s, src)
            GLES20.glCompileShader(s)
            val ok = IntArray(1)
            GLES20.glGetShaderiv(s, GLES20.GL_COMPILE_STATUS, ok, 0)
            check(ok[0] != 0) { "шейдер: ${GLES20.glGetShaderInfoLog(s)}" }
            return s
        }
        val p = GLES20.glCreateProgram()
        GLES20.glAttachShader(p, shader(GLES20.GL_VERTEX_SHADER, VS))
        GLES20.glAttachShader(p, shader(GLES20.GL_FRAGMENT_SHADER, FS))
        GLES20.glLinkProgram(p)
        val ok = IntArray(1)
        GLES20.glGetProgramiv(p, GLES20.GL_LINK_STATUS, ok, 0)
        check(ok[0] != 0) { "программа GL: ${GLES20.glGetProgramInfoLog(p)}" }
        return p
    }

    /** Кадр в область `x,y,w,h` текущей поверхности (остальное — чёрное) */
    private fun draw(surfW: Int, surfH: Int, fit: Boolean) {
        var vx = 0
        var vy = 0
        var vw = surfW
        var vh = surfH
        if (fit && srcW > 0 && srcH > 0) {
            // Экран повернули во время записи: картинка целиком, с полями, без растяжения
            val s = minOf(surfW.toDouble() / srcW, surfH.toDouble() / srcH)
            vw = (srcW * s).toInt()
            vh = (srcH * s).toInt()
            vx = (surfW - vw) / 2
            vy = (surfH - vh) / 2
        }
        GLES20.glViewport(0, 0, surfW, surfH)
        GLES20.glClearColor(0f, 0f, 0f, 1f)
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
        GLES20.glViewport(vx, vy, vw, vh)
        GLES20.glUseProgram(program)
        val pos = GLES20.glGetAttribLocation(program, "aPos")
        val tex = GLES20.glGetAttribLocation(program, "aTex")
        GLES20.glEnableVertexAttribArray(pos)
        GLES20.glVertexAttribPointer(pos, 2, GLES20.GL_FLOAT, false, 8, quad)
        GLES20.glEnableVertexAttribArray(tex)
        GLES20.glVertexAttribPointer(tex, 2, GLES20.GL_FLOAT, false, 8, uv)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "uTex"), 1, false, matrix, 0)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texture)
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "sTex"), 0)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
    }

    private var drawn = 0

    private fun onFrame() {
        val st = surfaceTexture ?: return
        if (!drawing) {
            runCatching { st.updateTexImage() }
            return
        }
        try {
            if (drawn++ == 0) Log.d(TAG, "Запись $id: первый кадр экрана")
            EGL14.eglMakeCurrent(eglDisplay, encSurface, encSurface, eglContext)
            st.updateTexImage()
            st.getTransformMatrix(matrix)
            draw(width, height, true)
            EGLExt.eglPresentationTimeANDROID(eglDisplay, encSurface, st.timestamp)
            EGL14.eglSwapBuffers(eglDisplay, encSurface)
            if (mirrorSurface == EGL14.EGL_NO_SURFACE) connectMirror()
            if (mirrorSurface != EGL14.EGL_NO_SURFACE) {
                EGL14.eglMakeCurrent(eglDisplay, mirrorSurface, mirrorSurface, eglContext)
                draw(mirrorW, mirrorH, false)
                EGL14.eglSwapBuffers(eglDisplay, mirrorSurface)
            }
        } catch (e: Throwable) {
            Log.e(TAG, "Запись: сбой кадра", e)
        }
    }

    private fun drainLoop() {
        val c = codec ?: return
        val info = MediaCodec.BufferInfo()
        var track = -1
        try {
            while (true) {
                val i = c.dequeueOutputBuffer(info, 100_000)
                when {
                    i == MediaCodec.INFO_TRY_AGAIN_LATER -> continue
                    i == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                        val m = muxer ?: return
                        track = m.addTrack(c.outputFormat)
                        m.start()
                        muxerStarted = true
                    }
                    i >= 0 -> {
                        val buf = c.getOutputBuffer(i)
                        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) info.size = 0
                        if (info.size > 0 && muxerStarted && buf != null) {
                            if (firstPtsUs < 0) firstPtsUs = info.presentationTimeUs
                            // Время от начала записи, строго растёт (иначе MediaMuxer бросает)
                            var pts = info.presentationTimeUs - firstPtsUs
                            if (frames > 0 && pts <= lastPtsUs) pts = lastPtsUs + 1
                            info.presentationTimeUs = pts
                            buf.position(info.offset)
                            buf.limit(info.offset + info.size)
                            muxer?.writeSampleData(track, buf, info)
                            lastPtsUs = pts
                            frames++
                        }
                        c.releaseOutputBuffer(i, false)
                        if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) return
                    }
                }
            }
        } catch (e: Throwable) {
            drainError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "Запись: сбой кодера", e)
        }
    }

    /** VirtualDisplay уже не пишет в [input]: дописать файл и освободить всё. Итог — ответ хосту */
    fun finish(): JSONObject {
        val wall = SystemClock.elapsedRealtime() - startedAt
        runCatching {
            onGl {
                drawing = false
                if (muxer != null) codec?.signalEndOfInputStream()
            }
        }.onFailure { Log.w(TAG, "Запись: конец потока не отправлен: $it") }
        drain?.join(5000)
        Log.d(TAG, "Запись $id: кадров экрана $drawn, в файле $frames")
        release()
        val bytes = if (file.exists()) file.length() else 0L
        val err = drainError
        return when {
            muxerStarted && frames > 0 && bytes > 0 -> JSONObject().put("ok", true).put("id", id)
                .put("path", file.absolutePath).put("bytes", bytes)
                .put("duration_ms", maxOf(lastPtsUs / 1000, 1)).put("wall_ms", wall)
                .put("frames", frames).put("width", width).put("height", height)
                .apply { if (err != null) put("warning", err) }
            else -> {
                file.delete()
                JSONObject().put("ok", false).put("id", id)
                    .put("error", if (err != null) "encoder_failed" else "no_frames")
                    .put("message", err ?: "экран не прислал ни одного кадра за ${wall / 1000} с")
            }
        }
    }

    /** Освободить кодер, файл, GL и поток (VirtualDisplay в [input] уже не пишет) */
    fun release() {
        drawing = false
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        codec = null
        if (muxerStarted) runCatching { muxer?.stop() }.onFailure { Log.w(TAG, "Запись: mp4 не дописан: $it") }
        runCatching { muxer?.release() }
        muxer = null
        val cleanup = Runnable {
            runCatching { surfaceTexture?.setOnFrameAvailableListener(null) }
            runCatching { surfaceTexture?.release() }
            surfaceTexture = null
            runCatching { input?.release() }
            input = null
            if (eglDisplay != EGL14.EGL_NO_DISPLAY) {
                EGL14.eglMakeCurrent(eglDisplay, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
                if (mirrorSurface != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(eglDisplay, mirrorSurface)
                if (encSurface != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(eglDisplay, encSurface)
                if (eglContext != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(eglDisplay, eglContext)
                EGL14.eglReleaseThread()
                EGL14.eglTerminate(eglDisplay)
            }
            mirrorSurface = EGL14.EGL_NO_SURFACE
            encSurface = EGL14.EGL_NO_SURFACE
            eglContext = EGL14.EGL_NO_CONTEXT
            eglDisplay = EGL14.EGL_NO_DISPLAY
            gl.quitSafely()
        }
        if (!glHandler.post(cleanup)) cleanup.run()
    }
}
