package com.device.server

import android.graphics.Bitmap
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.view.Display
import android.view.Surface
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer

/**
 * Захват основного дисплея без диалога MediaProjection: зеркальный виртуальный дисплей через закрытый
 * `DisplayManager.createVirtualDisplay(имя, ширина, высота, номерДисплея, поверхность)` (как у scrcpy).
 * Кадр забирается из `ImageReader`, пакуется в JPEG и уходит в `onFrame`. При повороте экрана
 * дисплей и читатель пересоздаются, `onGeometry` сообщает новые размеры потока.
 */
class Capture(
    private val screen: ScreenInfo,
    private val onFrame: (token: Any, jpeg: ByteArray, ptsUs: Long) -> Unit,
    private val onGeometry: (Any) -> Unit,
    private val onUnavailable: (Any, String) -> Unit,
) {
    private val tag = "PcDockServer"

    private val thread = HandlerThread("capture").apply { start() }
    private val handler = Handler(thread.looper)

    /** Параметры потока от ПК; 0 — по умолчанию. */
    @Volatile
    private var maxLongSide = 0

    internal data class Geometry(val display: DisplayState, val width: Int, val height: Int)

    @Volatile
    internal var geometry: Geometry? = null
        private set

    @Volatile
    var jpegQuality = 0

    @Volatile
    var maxFps = 0

    private var manager: DisplayManager? = null
    private var reader: ImageReader? = null
    private var display: VirtualDisplay? = null
    private var running = false
    private var lastFrameAt = 0L
    private var lastJpeg: ByteArray? = null
    private var lastPts = 0L
    private var listenerRegistered = false
    private var bitmap: Bitmap? = null
    private val pixels = PackedPixels()
    private val jpegBuffer = ByteArrayOutputStream()
    private val listener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
        override fun onDisplayChanged(displayId: Int) {
            if (displayId == Display.DEFAULT_DISPLAY) {
                screen.invalidate()
                refreshGeometry()
            }
        }
    }

    /**
     * Размер потока для дисплея `d`. По умолчанию оригинальный (решение 34); масштаб только по явному
     * запросу `max_width`/`max_height` в SET_STREAM. Размеры чётные.
     */
    fun streamSize(d: DisplayState): Pair<Int, Int> {
        val limit = maxLongSide
        val long = maxOf(d.width, d.height).toFloat()
        val k = if (limit > 0 && long > limit) limit / long else 1f
        val w = ((d.width * k).toInt() and 1.inv()).coerceAtLeast(2)
        val h = ((d.height * k).toInt() and 1.inv()).coerceAtLeast(2)
        return Pair(w, h)
    }

    fun setSizeLimit(limit: Int, report: Boolean) {
        maxLongSide = limit
        if (report) handler.post { refreshGeometry(report = true) }
    }

    private var request: Any? = null

    fun start(token: Any) {
        handler.post {
            if (running) return@post
            request = token
            running = true
            try {
                create()
                onGeometry(token)
                listenerRegistered = runCatching {
                    manager!!.registerDisplayListener(listener, handler)
                }.isSuccess
                if (!listenerRegistered) {
                    Log.w(tag, "DisplayListener недоступен, проверяю геометрию по таймеру")
                    handler.postDelayed(watch, WATCH_MS)
                }
            } catch (e: Throwable) {
                captureFailed(e)
            }
        }
    }

    fun stop() {
        handler.post { stopCapture() }
    }

    private fun stopCapture() {
        request = null
        running = false
        handler.removeCallbacks(watch)
        try {
            if (listenerRegistered) manager?.unregisterDisplayListener(listener)
        } finally {
            listenerRegistered = false
            release()
        }
    }

    private fun captureFailed(error: Throwable) {
        Log.e(tag, "Сбой захвата", error)
        val token = request
        try {
            stopCapture()
        } finally {
            if (token != null) onUnavailable(token, error.toString())
        }
    }

    /** Повторно отдать последний кадр (ПК мог пропустить его). */
    fun resend() {
        handler.post {
            val token = request ?: return@post
            val jpeg = lastJpeg ?: return@post
            onFrame(token, jpeg, lastPts)
        }
    }

    fun shutdown() {
        stop()
        thread.quitSafely()
    }

    private val watch = object : Runnable {
        override fun run() {
            if (!running) return
            refreshGeometry()
            if (running) handler.postDelayed(this, WATCH_MS)
        }
    }

    private fun refreshGeometry(report: Boolean = false) {
        if (!running) return
        try {
            val now = screen.current()
            val (width, height) = streamSize(now)
            val changed = geometry != Geometry(now, width, height)
            if (changed) {
                Log.i(tag, "Пересоздаю захват для ${width}x${height}")
                release()
                create()
            }
            if (changed || report) request?.let(onGeometry)
        } catch (e: Throwable) {
            captureFailed(e)
        }
    }

    private fun create() {
        val d = screen.current()
        val (w, h) = streamSize(d)
        val dm = manager ?: Hidden.displayManager(Hidden.context()).also { manager = it }
        val r = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 2)
        r.setOnImageAvailableListener({ onImage(it, w, h) }, handler)
        reader = r
        display = mirrorDisplay(dm, d, w, h, r.surface)
        geometry = Geometry(d, w, h)
        Log.i(tag, "Захват: ${d.width}x${d.height} rot=${d.rotation} -> поток ${w}x$h")
    }

    private fun mirrorDisplay(dm: DisplayManager, d: DisplayState, w: Int, h: Int, surface: Surface): VirtualDisplay {
        val modern = runCatching {
            val create = DisplayManager::class.java.getDeclaredMethod(
                "createVirtualDisplay", String::class.java, Int::class.javaPrimitiveType, Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType, Surface::class.java,
            )
            create.invoke(dm, "pcdock", w, h, 0, surface) as VirtualDisplay
        }
        modern.getOrNull()?.let { return it }
        Log.i(tag, "Зеркалирование по номеру дисплея недоступно, пробую публичный API", modern.exceptionOrNull())
        try {
            return dm.createVirtualDisplay("pcdock", w, h, d.dpi, surface, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR)
                ?: error("DisplayManager вернул пустой виртуальный дисплей")
        } catch (e: Throwable) {
            modern.exceptionOrNull()?.let(e::addSuppressed)
            throw IllegalStateException("захват через DisplayManager недоступен на Android API ${android.os.Build.VERSION.SDK_INT}", e)
        }
    }

    private fun release() {
        try {
            display?.release()
        } catch (_: Throwable) {
        }
        display = null
        try {
            reader?.setOnImageAvailableListener(null, null)
            reader?.close()
        } catch (_: Throwable) {
        }
        reader = null
        bitmap?.recycle()
        bitmap = null
        pixels.clear()
        lastJpeg = null
        geometry = null
    }

    private fun onImage(r: ImageReader, w: Int, h: Int) {
        val token = request ?: return
        if (r !== reader) return
        val image = try {
            r.acquireLatestImage()
        } catch (_: Throwable) {
            null
        } ?: return
        try {
            val now = SystemClock.elapsedRealtime()
            val fps = maxFps
            if (fps > 0 && now - lastFrameAt < 1000L / fps) return
            lastFrameAt = now
            val plane = image.planes[0]
            val frame = bitmap ?: Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888).also { bitmap = it }
            frame.copyPixelsFromBuffer(pixels.pack(plane.buffer, w * plane.pixelStride, h, plane.rowStride))
            jpegBuffer.reset()
            frame.compress(Bitmap.CompressFormat.JPEG, if (jpegQuality > 0) jpegQuality else DEFAULT_QUALITY, jpegBuffer)
            val jpeg = jpegBuffer.toByteArray()
            lastJpeg = jpeg
            lastPts = now * 1000
            onFrame(token, jpeg, lastPts)
        } catch (e: Exception) {
            Log.e(tag, "Не удалось обработать кадр", e)
        } finally {
            image.close()
        }
    }

    companion object {
        const val DEFAULT_QUALITY = 70
        private const val WATCH_MS = 500L
    }
}

internal class PackedPixels {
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
