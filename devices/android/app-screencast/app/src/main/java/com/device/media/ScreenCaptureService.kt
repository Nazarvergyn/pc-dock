package com.device.media

import android.app.Activity
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.Bitmap
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.hardware.usb.UsbManager
import android.media.AudioManager
import android.media.Image
import android.os.PowerManager
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.SystemClock
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.WindowManager
import android.os.Looper
import java.util.concurrent.CountDownLatch
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.Semaphore
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

/**
 * Живёт постоянно: держит MediaProjection (диалог захвата нужен один раз), сам подхватывает USB-аксессуар
 * и говорит с ПК по протоколу v2 (PROTOCOL.md). Без HELLO от ПК сессия не поднимается: один протокол,
 * запасного режима нет.
 *
 * Всё состояние меняется только в потоке [handler]; потоки чтения и записи USB живут в [Link].
 */
class ScreenCaptureService : Service(), HostLink.Listener {
    companion object {
        @Volatile
        var isRunning = false

        @Volatile
        private var projectionAlive = false

        /** Проекция мертва (токен одноразовый): нужен новый диалог записи экрана. */
        fun needsProjection() = isRunning && !projectionAlive
        private const val ACTION_USB_PERMISSION = "com.device.media.USB_PERMISSION"
        const val ACTION_AUDIO_PERMISSION_GRANTED = "com.device.media.AUDIO_PERMISSION_GRANTED"
        private const val ACTION_STOP = "com.device.media.STOP"
        private const val CHANNEL_ID = "dock_channel"
        private const val DEFAULT_JPEG_QUALITY = 70
        private const val USB_POLL_MS = 1000L
        private const val HOST_SILENT_MS = 6000L
        private const val IDLE_FRAME_INTERVAL_MS = 1000L
        private const val MAX_COMMAND_PAYLOAD = 16 * 1024 + 4
        private const val NAME = "pcdock-android/1.0"
    }

    private class Layout(
        val streamW: Int,
        val streamH: Int,
        val screenW: Int,
        val screenH: Int,
        val dpi: Int,
        val rotation: Int,
    ) {
        fun sameAs(o: Layout) = streamW == o.streamW && streamH == o.streamH && screenW == o.screenW &&
                screenH == o.screenH && dpi == o.dpi && rotation == o.rotation
    }

    private class StreamConfig(
        var video: Boolean = true,
        var audio: Boolean = false,
        var maxWidth: Int = 0,
        var maxHeight: Int = 0,
        var jpegQuality: Int = DEFAULT_JPEG_QUALITY,
        var maxFps: Int = 0,
    )

    private val TAG = "DeviceMedia"

    @Volatile private var mediaProjection: MediaProjection? = null
    @Volatile private var captureStarting = false
    @Volatile private var destroyed = false
    private val audioLock = Any()
    private var audioRetryPending = false
    private var virtualDisplay: VirtualDisplay? = null
    // Добавка pynelo: идущая запись экрана (ScreenRecord.kt) — VirtualDisplay пишет в неё, она рисует и в imageReader
    private var recorder: ScreenRecorder? = null
    private var imageReader: ImageReader? = null
    private lateinit var usbManager: UsbManager
    private lateinit var displayManager: DisplayManager
    private var captureThread: HandlerThread? = null
    private val packetSlots = Semaphore(64)
    private val commandExecutor = ThreadPoolExecutor(
        1, 1, 0, TimeUnit.MILLISECONDS, ArrayBlockingQueue(16),
    )
    @Volatile private var handler: Handler? = null
    private var receiverRegistered = false
    private var displayListenerRegistered = false
    private var permissionRequested = false

    // Состояние сессии
    @Volatile private var link: HostLink? = null
    private var negotiated = false
    @Volatile private var sessionActive = false
    private var lastHostRx = 0L
    private var stream = StreamConfig()
    private var layout: Layout? = null

    // Кадры
    private val pixels = PackedPixels()
    private var frameBitmap: Bitmap? = null
    private val jpegBuffer = ByteArrayOutputStream()
    private var lastJpeg: ByteArray? = null
    private var lastPtsUs = 0L
    private var lastConvertMs = 0L
    private var pendingImage: Image? = null
    private var trailingScheduled = false

    // Звук захватывается через ту же проекцию без изменения системной громкости.
    @Volatile private var audioCapture: AudioCapture? = null
    private val musicVolume by lazy {
        val manager = getSystemService(Context.AUDIO_SERVICE) as AudioManager
        val prefs = getSharedPreferences("audio_capture", Context.MODE_PRIVATE)
        val key = "previous_music_volume"
        MusicVolume(
            { manager.setStreamVolume(AudioManager.STREAM_MUSIC, it, 0) },
            { prefs.getInt(key, -1).takeIf { it >= 0 } },
            { prefs.edit().remove(key).commit() },
        )
    }
    @Volatile private var audioActive = false
    private var audioFramesSent = 0L

    // Экран не гаснет, пока идёт док-сессия: иначе при блокировке нечего захватывать
    // и PIN-код не ввести. Гасится обратно при отключении USB.
    private var dockWakeLock: PowerManager.WakeLock? = null

    // Статистика для логов
    private var startedAt = 0L
    @Volatile private var running = false
    private var imageCallbacks = 0
    private var framesSent = 0
    private var framesThrottled = 0
    private var connects = 0

    private val usbReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            Log.d(TAG, "USB broadcast: ${intent.action}")
            when (intent.action) {
                ACTION_USB_PERMISSION -> handler?.post { tryConnect() }
                UsbManager.ACTION_USB_ACCESSORY_DETACHED -> handler?.post {
                    link?.close("ACCESSORY_DETACHED")
                    permissionRequested = false
                }
            }
        }
    }

    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
        override fun onDisplayChanged(displayId: Int) {
            if (displayId == Display.DEFAULT_DISPLAY) relayout("onDisplayChanged")
        }
    }

    override fun onCreate() {
        super.onCreate()
        restoreMusicVolume()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        Log.d(
            TAG, "Service onStartCommand: startId=$startId running=$running " +
                    "device=${Build.MANUFACTURER} ${Build.MODEL} sdk=${Build.VERSION.SDK_INT}"
        )
        if (intent?.action == ACTION_STOP) {
            Log.d(TAG, "Получена команда STOP из уведомления")
            stopSelf()
            return START_NOT_STICKY
        }
        if (intent?.action == ACTION_AUDIO_PERMISSION_GRANTED) {
            if (running) {
                handler?.post { if (sessionActive && stream.audio) startAudio() }
            } else {
                stopSelf(startId)
            }
            return START_NOT_STICKY
        }
        createNotificationChannel()
        showRunningNotification()

        // Тип сервиса нужно указывать явно, иначе на Android 14+ getMediaProjection() может упасть
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                1, buildNotification("Экран телефона передаётся на ПК", false),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            )
        } else {
            startForeground(1, buildNotification("Экран телефона передаётся на ПК", false))
        }

        val resultCode = intent?.getIntExtra("resultCode", Activity.RESULT_CANCELED) ?: Activity.RESULT_CANCELED
        val data = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent?.getParcelableExtra("media_data", Intent::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent?.getParcelableExtra("media_data") as? Intent
        }

        if (captureStarting) return START_NOT_STICKY
        if (running) {
            // Сервис жив (например, проекция умерла и ждёт нового разрешения):
            // новый токен — перезапустить захват, без токена — игнорировать.
            if (resultCode == Activity.RESULT_OK && data != null && !projectionAlive) {
                val captureHandler = handler
                if (captureHandler?.post {
                        if (running && !projectionAlive) restartProjection(resultCode, data)
                    } != true
                ) {
                    restartProjection(resultCode, data)
                }
            } else {
                Log.d(TAG, "Сервис уже работает, повторный старт игнорирую")
            }
            return START_NOT_STICKY
        }

        if (resultCode == Activity.RESULT_OK && data != null) {
            startedAt = SystemClock.elapsedRealtime()
            usbManager = getSystemService(Context.USB_SERVICE) as UsbManager
            displayManager = getSystemService(Context.DISPLAY_SERVICE) as DisplayManager
            val projectionManager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            mediaProjection = try {
                checkNotNull(projectionManager.getMediaProjection(resultCode, data))
            } catch (e: RuntimeException) {
                Log.w(TAG, "Требуется новое разрешение на захват экрана", e)
                stopForeground(STOP_FOREGROUND_DETACH)
                showReGrantNotification()
                stopSelf()
                return START_NOT_STICKY
            }
            registerUsbReceiver()
            startCapture()
        } else {
            Log.e(TAG, "Ошибка: resultCode=$resultCode, data=$data")
            stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun registerUsbReceiver() {
        val filter = IntentFilter().apply {
            addAction(ACTION_USB_PERMISSION)
            addAction(UsbManager.ACTION_USB_ACCESSORY_DETACHED)
        }
        ContextCompat.registerReceiver(this, usbReceiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
        receiverRegistered = true
    }

    // ---------- экран и поворот ----------

    private fun computeLayout(): Layout {
        val wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        val m = DisplayMetrics()
        @Suppress("DEPRECATION")
        wm.defaultDisplay.getRealMetrics(m)
        @Suppress("DEPRECATION")
        val rotation = wm.defaultDisplay.rotation
        val cfg = stream
        var w: Int
        var h: Int
        if (cfg.maxWidth == 0 && cfg.maxHeight == 0) {
            // Разрешение по умолчанию всегда оригинальное (решение 34): масштаб задаёт только явный SET_STREAM.
            w = m.widthPixels
            h = m.heightPixels
        } else {
            var scale = 1.0
            if (cfg.maxWidth > 0) scale = minOf(scale, cfg.maxWidth.toDouble() / m.widthPixels)
            if (cfg.maxHeight > 0) scale = minOf(scale, cfg.maxHeight.toDouble() / m.heightPixels)
            w = (m.widthPixels * scale).toInt()
            h = (m.heightPixels * scale).toInt()
        }
        // Чётные размеры (иначе некоторые кодеки капризничают)
        w = (w and 1.inv()).coerceAtLeast(2)
        h = (h and 1.inv()).coerceAtLeast(2)
        return Layout(w, h, m.widthPixels, m.heightPixels, m.densityDpi, rotation)
    }

    private fun newReader(l: Layout): ImageReader {
        val r = ImageReader.newInstance(l.streamW, l.streamH, PixelFormat.RGBA_8888, 2)
        r.setOnImageAvailableListener({ onImage(it) }, handler)
        return r
    }

    private fun startCapture() {
        Log.d(TAG, "startCapture called")
        val projection = mediaProjection ?: return
        val thread = HandlerThread("capture").also { it.start() }
        captureThread = thread
        val h = Handler(thread.looper)
        handler = h

        captureStarting = true
        h.post {
            try {
                if (!destroyed && captureStarting && mediaProjection === projection) startCaptureOnHandler(projection, h)
            } catch (error: Exception) {
                Log.e(TAG, "Не удалось запустить захват", error)
                stopSelf()
            } finally {
                captureStarting = false
            }
        }
    }

    private fun startCaptureOnHandler(projection: MediaProjection, h: Handler) {
        // Android 14+: callback обязателен до createVirtualDisplay
        projection.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() {
                Log.w(TAG, "MediaProjection.onStop (трансляция остановлена системой/пользователем)")
                onProjectionStopped(projection)
            }
        }, h)

        val l = computeLayout()
        layout = l
        Log.d(
            TAG,
            "Экран: ${l.screenW}x${l.screenH} dpi=${l.dpi} rot=${l.rotation} -> захват ${l.streamW}x${l.streamH}"
        )
        val reader = newReader(l)
        imageReader = reader
        val vd = projection.createVirtualDisplay(
            "ScreenCapture",
            l.streamW, l.streamH, l.dpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            reader.surface,
            object : VirtualDisplay.Callback() {
                override fun onPaused() {
                    Log.d(TAG, "VirtualDisplay.onPaused")
                }

                override fun onResumed() {
                    Log.d(TAG, "VirtualDisplay.onResumed")
                }

                override fun onStopped() {
                    Log.w(TAG, "VirtualDisplay.onStopped")
                }
            },
            h
        )
        virtualDisplay = vd
        Log.d(TAG, "createVirtualDisplay -> $vd, state=${vd?.display?.state}")
        if (vd == null) {
            Log.e(TAG, "VirtualDisplay не создан (null), останавливаю сервис")
            stopSelf()
            return
        }
        synchronized(this) {
            if (destroyed) return
            isRunning = true
            running = true
        }

        displayManager.registerDisplayListener(displayListener, h)
        displayListenerRegistered = true
        h.post {
            if (!destroyed && running && mediaProjection === projection) reportProjectionStarted()
        }

        h.post(object : Runnable {
            override fun run() {
                try {
                    if (!running) return
                    tick()
                } catch (e: Throwable) {
                    Log.e(TAG, "Сбой tick, продолжаю опрос", e)
                } finally {
                    if (running) h.postDelayed(this, USB_POLL_MS)
                }
            }
        })
        h.postDelayed(object : Runnable {
            override fun run() {
                try {
                    if (!running) return
                    logHeartbeat()
                } catch (e: Throwable) {
                    Log.e(TAG, "Сбой heartbeat", e)
                } finally {
                    if (running) h.postDelayed(this, 5000)
                }
            }
        }, 5000)
    }

    /** Проекция умерла (система/пользователь): сервис и USB живут, ждём нового разрешения. */
    private fun onProjectionStopped(projection: MediaProjection) {
        if (!running || mediaProjection !== projection) return
        mediaProjection = null
        Log.w(TAG, "Проекция остановлена: чищу захват, сервис жив, жду нового разрешения")
        projectionAlive = false
        stopAudio()
        stopCaptureResources()
        link?.discardVideo()
        link?.sendControl(Messages.status(Proto.STATUS_PROJECTION_STOPPED, "projection stopped").encode())
        showReGrantNotification()
    }

    private fun stopCaptureResources() {
        recorder?.let {
            recorder = null
            ScreenRecord.captureLost(it)
        }
        try {
            if (displayListenerRegistered) displayManager.unregisterDisplayListener(displayListener)
        } catch (_: Exception) {
        }
        displayListenerRegistered = false
        try {
            pendingImage?.close()
        } catch (_: Exception) {
        }
        pendingImage = null
        trailingScheduled = false
        try {
            imageReader?.setOnImageAvailableListener(null, null)
        } catch (_: Exception) {
        }
        try {
            imageReader?.close()
        } catch (_: Exception) {
        }
        imageReader = null
        try {
            virtualDisplay?.release()
        } catch (_: Exception) {
        }
        virtualDisplay = null
        try {
            frameBitmap?.recycle()
        } catch (_: Exception) {
        }
        frameBitmap = null
        pixels.clear()
        lastJpeg = null
    }

    /** Новый токен проекции для живого сервиса (перевыдача после onStop): пересоздаём захват. */
    private fun restartProjection(resultCode: Int, data: Intent) {
        Log.d(TAG, "restartProjection: пересоздаю захват на новом токене")
        val old = mediaProjection
        mediaProjection = null
        runCatching { old?.stop() }.onFailure {
            Log.w(TAG, "Не удалось остановить старую проекцию", it)
        }
        stopCaptureResources()
        stopAudio()
        try {
            val projectionManager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            mediaProjection = projectionManager.getMediaProjection(resultCode, data)
            Log.d(TAG, "getMediaProjection (restart) -> $mediaProjection")
        } catch (e: Exception) {
            Log.e(TAG, "Не удалось получить проекцию", e)
            return
        }
        // Пересоздаём захват на существующем потоке handler (startCapture делает новый поток,
        // здесь поток жив — создаём только дисплей и читалку).
        val projection = mediaProjection ?: return
        val h = handler
        val thread = captureThread
        if (h == null || thread == null || !thread.isAlive) {
            Log.w(TAG, "Поток захвата мёртв, пересоздаю полностью через startCapture")
            link?.let { oldLink ->
                oldLink.close("перезапуск потока захвата")
                clearUsbLink(oldLink, "перезапуск потока захвата")
            }
            startCapture()
            return
        }
        try {
            projection.registerCallback(object : MediaProjection.Callback() {
                override fun onStop() {
                    onProjectionStopped(projection)
                }
            }, h)
            val fresh = computeLayout()
            val reader = newReader(fresh)
            imageReader = reader
            virtualDisplay = checkNotNull(projection.createVirtualDisplay(
                "ScreenCapture",
                fresh.streamW, fresh.streamH, fresh.dpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                reader.surface, null, h,
            ))
            layout = fresh
        } catch (error: Exception) {
            Log.e(TAG, "Не удалось восстановить захват", error)
            onProjectionStopped(projection)
            runCatching { projection.stop() }
            return
        }
        if (!displayListenerRegistered) {
            try {
                displayManager.registerDisplayListener(displayListener, h)
                displayListenerRegistered = true
            } catch (e: Exception) {
                Log.w(TAG, "Не удалось подписаться на поворот после рестарта: $e")
            }
        }
        reportProjectionStarted()
        Log.d(TAG, "Захват перезапущен после нового разрешения")
    }

    private fun reportProjectionStarted() {
        synchronized(this) {
            if (destroyed) return
            projectionAlive = true
        }
        showRunningNotification()
        link?.sendControl(Messages.status(Proto.STATUS_PROJECTION_STARTED, "projection started").encode())
        sendDisplayInfo()
        if (sessionActive && stream.audio) startAudio()
    }

    /** Экран повернулся или изменились параметры потока: меняем размер виртуального экрана. */
    private fun relayout(reason: String) {
        try {
            relayoutUnsafe(reason)
        } catch (e: Throwable) {
            Log.e(TAG, "Сбой relayout($reason)", e)
        }
    }

    private fun relayoutUnsafe(reason: String) {
        val old = layout ?: return
        val fresh = computeLayout()
        if (fresh.sameAs(old)) return
        val vd = virtualDisplay ?: return
        Log.d(
            TAG, "Новая раскладка ($reason): экран ${fresh.screenW}x${fresh.screenH} rot=${fresh.rotation} " +
                    "-> поток ${fresh.streamW}x${fresh.streamH} (было ${old.streamW}x${old.streamH}, rot=${old.rotation})"
        )
        val oldReader = imageReader
        val reader = newReader(fresh)
        val rec = recorder
        try {
            if (rec != null) {
                // Идёт запись: VirtualDisplay пишет в неё, а она — в новый imageReader
                val (w, h) = rec.sourceSize(fresh.screenW, fresh.screenH, fresh.streamW, fresh.streamH)
                vd.resize(w, h, fresh.dpi)
                rec.retarget(reader.surface, fresh.streamW, fresh.streamH, w, h)
            } else {
                vd.resize(fresh.streamW, fresh.streamH, fresh.dpi)
                vd.surface = reader.surface
            }
        } catch (e: Exception) {
            if (rec != null) {
                recorder = null
                runCatching { rec.dropMirror() }
                ScreenRecord.captureLost(rec)
            }
            runCatching { vd.resize(old.streamW, old.streamH, old.dpi) }
                .exceptionOrNull()?.let(e::addSuppressed)
            runCatching { vd.surface = oldReader?.surface }
                .exceptionOrNull()?.let(e::addSuppressed)
            reader.close()
            if (e.suppressed.isNotEmpty()) {
                mediaProjection?.let { projection ->
                    onProjectionStopped(projection)
                    runCatching { projection.stop() }
                }
            }
            throw e
        }
        imageReader = reader
        link?.discardVideo()
        pendingImage?.close()
        pendingImage = null
        oldReader?.setOnImageAvailableListener(null, null)
        oldReader?.close()
        frameBitmap?.recycle()
        frameBitmap = null
        lastJpeg = null // кадр прежнего размера отправлять нельзя
        layout = fresh
        sendDisplayInfo()
    }

    // ---------- запись экрана (добавка pynelo, ScreenRecord.kt) ----------

    private fun <T> onCapture(block: () -> T): T {
        val h = handler ?: throw ScreenRecorder.Failure("no_projection", "захват экрана не запущен")
        if (Looper.myLooper() == h.looper) return block()
        val latch = CountDownLatch(1)
        var result: Result<T>? = null
        if (!h.post { result = runCatching(block); latch.countDown() }) {
            throw ScreenRecorder.Failure("no_projection", "захват экрана остановлен")
        }
        if (!latch.await(15, TimeUnit.SECONDS)) throw ScreenRecorder.Failure("encoder_failed", "захват не ответил за 15 с")
        return result!!.getOrThrow()
    }

    /** Начать запись: VirtualDisplay пишет в неё (а она — и в imageReader для ПК). Ошибка — ScreenRecorder.Failure */
    fun attachRecorder(rec: ScreenRecorder) = onCapture {
        val vd = virtualDisplay
        val reader = imageReader
        val l = layout
        if (!projectionAlive || vd == null || reader == null || l == null) {
            throw ScreenRecorder.Failure("no_projection", "нет разрешения на запись экрана")
        }
        if (recorder != null) throw ScreenRecorder.Failure("busy", "уже идёт запись")
        rec.prepare(l.screenW, l.screenH)
        val (w, h) = rec.sourceSize(l.screenW, l.screenH, l.streamW, l.streamH)
        val input = rec.begin(w, h)
        try {
            vd.surface = input
            if (w != l.streamW || h != l.streamH) vd.resize(w, h, l.dpi)
        } catch (e: Exception) {
            runCatching { vd.resize(l.streamW, l.streamH, l.dpi) }
            runCatching { vd.surface = imageReader?.surface }
            throw ScreenRecorder.Failure("encoder_failed", "экран не переключился на запись: ${e.message}")
        }
        recorder = rec
        // VirtualDisplay отпустил ImageReader — теперь к нему подключается GL записи (кадры для ПК идут дальше)
        rec.mirror(reader.surface, l.streamW, l.streamH)
    }

    /** Конец записи: VirtualDisplay снова пишет прямо в imageReader (файл дописывает ScreenRecord) */
    fun detachRecorder(rec: ScreenRecorder) = onCapture {
        if (recorder !== rec) return@onCapture
        recorder = null
        // GL отпускает ImageReader до того, как к нему снова подключится VirtualDisplay
        runCatching { rec.dropMirror() }
        val vd = virtualDisplay ?: return@onCapture
        val l = layout ?: return@onCapture
        vd.resize(l.streamW, l.streamH, l.dpi)
        vd.surface = imageReader?.surface
    }

    private fun sendDisplayInfo() {
        val l = layout ?: return
        val link = link ?: return
        if (sessionActive) {
            link.sendControl(
                Messages.displayInfo(l.streamW, l.streamH, l.screenW, l.screenH, l.dpi, l.rotation).encode()
            )
        }
    }

    /** Экран по требованию с ПК (кнопка «Разбудить»): включает экран на минуту, чтобы ввести PIN.
     * Если экран уже включён — ничего не делаем (иначе кнопка мешала бы телефону заснуть).
     * Вызывать только из потока handler. */
    private fun acquireTimedWakeLock(timeoutMs: Long = 60_000) {
        releaseDockWakeLock()
        try {
            val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
            if (pm.isInteractive) {
                Log.d(TAG, "Экран уже включён, будить нечего")
                return
            }
            @Suppress("DEPRECATION")
            val wl = pm.newWakeLock(
                PowerManager.SCREEN_BRIGHT_WAKE_LOCK or PowerManager.ACQUIRE_CAUSES_WAKEUP,
                "DeviceMedia:wake"
            )
            wl.acquire(timeoutMs)
            dockWakeLock = wl
            Log.d(TAG, "Экран включён на ${timeoutMs / 1000}с по запросу с ПК")
        } catch (e: Exception) {
            Log.w(TAG, "Не удалось включить экран: $e")
        }
    }

    private fun releaseDockWakeLock() {
        try {
            if (dockWakeLock?.isHeld == true) {
                dockWakeLock?.release()
                Log.d(TAG, "WakeLock отпущен: экран снова гаснет как обычно")
            }
        } catch (e: Exception) {
            Log.w(TAG, "Не удалось отпустить WakeLock: $e")
        }
        dockWakeLock = null
    }

    // ---------- звук ----------

    private fun canDeliverAudio(): Boolean =
        link != null && sessionActive && stream.audio && audioActive

    private fun retryAudio() {
        if (audioRetryPending || destroyed) return
        val h = handler ?: return
        audioRetryPending = h.postDelayed({
            audioRetryPending = false
            if (running && !destroyed && sessionActive && projectionAlive && stream.audio) startAudio()
        }, 2000)
    }

    private fun startAudio() {
        if (audioActive) return
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            link?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "audio requires Android 10+").encode())
            return
        }
        if (ContextCompat.checkSelfPermission(this, android.Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            link?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "RECORD_AUDIO permission required").encode())
            return
        }
        val projection = mediaProjection ?: run {
            link?.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, "no projection").encode())
            return
        }
        val source = link ?: return
        lateinit var cap: AudioCapture
        cap = AudioCapture(projection, object : AudioCapture.Listener {
            override fun onPcm(data: ByteArray, ptsUs: Long) {
                synchronized(audioLock) {
                    if (source.isClosed || audioCapture !== cap || !canDeliverAudio()) return
                    source.offerAudio(Messages.audioFrame(data, ptsUs).encode())
                    audioFramesSent++
                }
            }

            override fun onError(message: String) {
                Log.w(TAG, "Звук: $message")
                handler?.post {
                    if (audioCapture !== cap) return@post
                    source.sendControl(Messages.status(Proto.STATUS_AUDIO_UNAVAILABLE, message).encode())
                    stopAudio()
                    retryAudio()
                }
            }
        })
        audioCapture = cap
        if (!cap.start()) {
            retryAudio()
            return
        }
        if (source.isClosed) {
            stopAudio()
            return
        }
        audioActive = true
        link?.sendControl(Messages.audioConfig(AudioCapture.SAMPLE_RATE, AudioCapture.CHANNELS).encode())
        Log.d(TAG, "Звук включён: PCM ${AudioCapture.SAMPLE_RATE} Гц стерео")
    }

    private fun stopAudio() {
        val old = synchronized(audioLock) {
            val capture = audioCapture
            audioCapture = null
            audioActive = false
            link?.discardAudio()
            capture
        }
        old?.stop()
    }

    private fun restoreMusicVolume() {
        try {
            musicVolume.restore()
        } catch (e: Exception) {
            Log.w(TAG, "Не удалось вернуть громкость музыки: $e")
        }
    }

    // ---------- кадры ----------

    private fun canDeliver(): Boolean =
        link != null && sessionActive && projectionAlive && stream.video

    private fun onImage(reader: ImageReader) {
        try {
            onImageUnsafe(reader)
        } catch (e: Throwable) {
            // Исключение здесь убило бы поток захвата целиком (мёртвый захват при живом USB).
            Log.e(TAG, "Сбой onImage, захват продолжается", e)
        }
    }

    private fun onImageUnsafe(reader: ImageReader) {
        if (reader !== imageReader) return
        imageCallbacks++
        val image = reader.acquireLatestImage() ?: return
        val now = SystemClock.elapsedRealtime()
        val minInterval = when {
            !canDeliver() -> IDLE_FRAME_INTERVAL_MS // без ПК не тратим CPU: обновляем последний кадр раз в секунду
            stream.maxFps > 0 -> 1000L / stream.maxFps
            else -> 0L
        }
        val wait = lastConvertMs + minInterval - now
        if (wait > 0) {
            // Слишком рано: оставляем кадр и обработаем его позже, чтобы последнее состояние экрана не потерялось
            framesThrottled++
            pendingImage?.close()
            pendingImage = image
            if (!trailingScheduled) {
                trailingScheduled = true
                handler?.postDelayed({
                    trailingScheduled = false
                    val img = pendingImage
                    pendingImage = null
                    if (img != null) processImage(img)
                }, wait)
            }
            return
        }
        pendingImage?.close()
        pendingImage = null
        processImage(image)
    }

    private fun processImage(image: Image) {
        try {
            lastConvertMs = SystemClock.elapsedRealtime()
            val width = image.width
            val height = image.height
            val plane = image.planes[0]
            val pixelStride = plane.pixelStride

            var bitmap = frameBitmap
            if (bitmap == null || bitmap.width != width || bitmap.height != height) {
                bitmap?.recycle()
                bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
                frameBitmap = bitmap
            }
            bitmap.copyPixelsFromBuffer(pixels.pack(plane.buffer, pixelStride * width, height, plane.rowStride))
            jpegBuffer.reset()
            bitmap.compress(Bitmap.CompressFormat.JPEG, stream.jpegQuality.coerceIn(1, 100), jpegBuffer)

            val jpeg = jpegBuffer.toByteArray()
            lastJpeg = jpeg
            lastPtsUs = SystemClock.elapsedRealtimeNanos() / 1000
            if (canDeliver()) deliverFrame(jpeg, lastPtsUs)
        } catch (e: Throwable) {
            Log.e(TAG, "Ошибка обработки кадра", e)
        } finally {
            image.close()
        }
    }

    private fun deliverFrame(jpeg: ByteArray, ptsUs: Long) {
        val l = link ?: return
        l.offerVideo(Messages.videoFrame(jpeg, ptsUs).encode())
        framesSent++
    }

    // ---------- USB ----------

    private fun tick() {
        val now = SystemClock.elapsedRealtime()
        val current = link
        if (current?.isClosed == true) clearUsbLink(current, "канал закрыт")
        if (link == null) {
            tryConnect()
            return
        }
        if (sessionActive && now - lastHostRx >= HOST_SILENT_MS) {
            sessionActive = false
            Log.w(TAG, "ПК молчит ${HOST_SILENT_MS}мс: сессия приостановлена, жду HELLO")
        }
    }

    private fun tryConnect() {
        if (destroyed || link != null) return
        val accessory = usbManager.accessoryList?.firstOrNull()
        if (accessory == null) {
            permissionRequested = false
            return
        }
        if (!usbManager.hasPermission(accessory)) {
            if (!permissionRequested) {
                permissionRequested = true
                Log.d(TAG, "Аксессуар ${accessory.manufacturer} ${accessory.model} найден, запрашиваю USB-разрешение")
                val intent = Intent(ACTION_USB_PERMISSION).setPackage(packageName)
                // MUTABLE нужен, чтобы система дописала в интент результат разрешения.
                // На Android 14+ для неявного интента с MUTABLE обязателен ALLOW_UNSAFE_IMPLICIT_INTENT
                val flags = when {
                    Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE ->
                        PendingIntent.FLAG_MUTABLE or PendingIntent.FLAG_ALLOW_UNSAFE_IMPLICIT_INTENT

                    Build.VERSION.SDK_INT >= Build.VERSION_CODES.S -> PendingIntent.FLAG_MUTABLE
                    else -> 0
                }
                usbManager.requestPermission(accessory, PendingIntent.getBroadcast(this, 0, intent, flags))
            }
            return
        }
        val descriptor = try {
            usbManager.openAccessory(accessory)
        } catch (e: Exception) {
            Log.e(TAG, "openAccessory бросил исключение", e)
            null
        }
        if (descriptor == null) {
            Log.w(TAG, "openAccessory вернул null, повторю при следующем опросе")
            return
        }
        connects++
        val l = Link(descriptor, this)
        link = l
        negotiated = false
        sessionActive = false
        stream = StreamConfig()
        Log.d(TAG, "USB подключён (#$connects): ${accessory.manufacturer} ${accessory.model}, жду HELLO от ПК")
        l.start()
    }

    // HostLink.Listener (вызывается из потоков каналов)
    override fun onPacket(source: HostLink, packet: Packet) {
        if (source.isClosed) return
        if (packet.payload.size > MAX_COMMAND_PAYLOAD || !packetSlots.tryAcquire()) {
            source.close("превышен лимит входящих пакетов")
            return
        }
        val posted = handler?.post {
            try {
                if (link === source && !source.isClosed) handlePacket(packet)
            } finally {
                packetSlots.release()
            }
        } ?: false
        if (!posted) {
            packetSlots.release()
            source.close("обработчик пакетов остановлен")
        }
    }

    override fun onClosed(source: HostLink, reason: String) {
        handler?.post { clearUsbLink(source, reason) }
    }

    private fun clearUsbLink(source: HostLink, reason: String) {
        if (link !== source) return
        Log.w(TAG, "USB отключён: $reason (кадров отправлено=$framesSent)")
        link = null
        negotiated = false
        sessionActive = false
        stopAudio()
        releaseDockWakeLock()
    }

    private fun handlePacket(p: Packet) {
        try {
            handlePacketUnsafe(p)
        } catch (e: Throwable) {
            // Исключение здесь убило бы поток захвата целиком (мёртвый захват при живом USB).
            Log.e(TAG, "Сбой handlePacket type=${p.type}, захват продолжается", e)
        }
    }

    /** Любой пакет от живого хоста снимает «паузу по тишине» без сброса настроек (в отличие от HELLO). */
    private fun reactivateIfPaused(reason: String) {
        if (!sessionActive) {
            sessionActive = true
            Log.w(TAG, "Сессия возобновлена по $reason (пауза по тишине снята)")
            lastJpeg?.let { if (canDeliver()) deliverFrame(it, lastPtsUs) }
        }
    }

    private fun handlePacketUnsafe(p: Packet) {
        val l = link ?: return
        if (!negotiated && p.type != Proto.T_HELLO) return
        lastHostRx = SystemClock.elapsedRealtime()
        when (p.type) {
            Proto.T_HELLO -> onHostHello(l, p)
            Proto.T_PING -> {
                reactivateIfPaused("PING")
                l.sendControl(Messages.pong(p.payload).encode())
            }

            Proto.T_SET_STREAM -> {
                val s = Messages.parseSetStream(p.payload) ?: return
                reactivateIfPaused("SET_STREAM")
                Log.d(
                    TAG, "SET_STREAM: видео=${s.video} звук=${s.audio} макс=${s.maxWidth}x${s.maxHeight} " +
                            "качество=${s.jpegQuality} fps=${s.maxFps}"
                )
                stream.video = s.video
                if (!s.video) l.discardVideo()
                stream.audio = s.audio
                stream.maxWidth = s.maxWidth
                stream.maxHeight = s.maxHeight
                stream.jpegQuality = if (s.jpegQuality == 0) DEFAULT_JPEG_QUALITY else s.jpegQuality
                stream.maxFps = s.maxFps
                relayout("SET_STREAM")
                sendDisplayInfo() // телефон обязан сообщить итоговый размер, даже если он не изменился
                if (s.audio) startAudio() else stopAudio()
                lastJpeg?.let { if (canDeliver()) deliverFrame(it, lastPtsUs) }
            }

            Proto.T_REQUEST_FRAME -> {
                reactivateIfPaused("REQUEST_FRAME")
                lastJpeg?.let { if (canDeliver()) deliverFrame(it, lastPtsUs) }
            }

            Proto.T_COMMAND -> {
                reactivateIfPaused("COMMAND")
                val (req, body) = Messages.parseCommand(p.payload) ?: return
                // Команды выполняются вне потока приёма: запуск приложения или список пакетов могут занять время.
                try {
                    commandExecutor.execute {
                        if (!l.isClosed) {
                            val r = PhoneCommands.run(this, body)
                            l.sendControl(Messages.commandResult(req, r.ok, r.body).encode())
                        }
                    }
                } catch (_: RejectedExecutionException) {
                    l.sendControl(Messages.commandResult(req, false, "очередь команд занята").encode())
                }
            }

            Proto.T_WAKE -> {
                reactivateIfPaused("WAKE")
                acquireTimedWakeLock()
            }

            else -> {} // PONG и неизвестные типы пропускаем
        }
    }

    private fun onHostHello(l: HostLink, p: Packet) {
        val hello = Messages.parseHello(p.payload)
        if (hello == null || hello.role != 0) return
        val versionMax = minOf(Proto.VERSION, hello.versionMax)
        val versionMin = maxOf(Proto.VERSION, hello.versionMin)
        if (versionMax < versionMin) {
            Log.w(TAG, "Версия ПК ${hello.versionMin}..${hello.versionMax} несовместима с ${Proto.VERSION}")
            l.sendControl(Messages.error(Proto.ERR_UNSUPPORTED_VERSION, "supported version: ${Proto.VERSION}").encode())
            return
        }
        Log.d(TAG, "HELLO от ПК: ${hello.name}, версия $versionMax, возможности ${hello.capabilities}")
        // Любой HELLO перезапускает сессию: настройки потока сбрасываются
        stopAudio()
        negotiated = true
        sessionActive = true
        stream = StreamConfig()
        relayout("HELLO")
        var caps = Proto.CAP_VIDEO_JPEG or Proto.CAP_ROTATION
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) caps = caps or Proto.CAP_AUDIO_PCM
        l.sendControl(Messages.hello(caps, NAME).encode())
        if (!projectionAlive) {
            l.sendControl(Messages.status(Proto.STATUS_PROJECTION_STOPPED, "projection stopped").encode())
        }
        val lay = layout
        if (lay != null) {
            l.sendControl(
                Messages.displayInfo(
                    lay.streamW,
                    lay.streamH,
                    lay.screenW,
                    lay.screenH,
                    lay.dpi,
                    lay.rotation
                ).encode()
            )
        }
        lastJpeg?.let { deliverFrame(it, lastPtsUs) }
    }

    private fun logHeartbeat() {
        val sec = (SystemClock.elapsedRealtime() - startedAt) / 1000
        val l = link
        val lay = layout
        val frameAge = (SystemClock.elapsedRealtime() - lastConvertMs) / 1000
        val locked = try {
            val km = getSystemService(Context.KEYGUARD_SERVICE) as android.app.KeyguardManager
            if (km.isDeviceLocked) "да" else "нет"
        } catch (_: Exception) {
            "?"
        }
        Log.d(
            TAG, "[hb ${sec}s] usb=${if (l != null) "подключён" else "нет"} сессия=$sessionActive " +
                    "проекция=${if (projectionAlive) "жива" else "МЕРТВА"} кадр_назад=${frameAge}с locked=${locked} " +
                    "подключений=$connects колбэков=$imageCallbacks отправлено=$framesSent придержано=$framesThrottled " +
                    (if (l != null) "записано=${l.packetsWritten}пак/${l.bytesWritten}Б прочитано=${l.bytesRead}Б " +
                            "отброшено_видео=${l.videoDropped} отброшено_звук=${l.audioDropped} макс_запись=${l.maxWriteMs}мс " else "") +
                    "поток=${lay?.streamW}x${lay?.streamH} rot=${lay?.rotation} звук=${if (audioActive) "вкл(${audioFramesSent})" else "выкл"}"
        )
    }

    private fun buildNotification(text: String, reGrant: Boolean): android.app.Notification {
        val stopIntent = PendingIntent.getService(
            this, 1,
            Intent(this, ScreenCaptureService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val b = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Док-станция")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.ic_menu_gallery)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setOngoing(true)
            .addAction(android.R.drawable.ic_menu_close_clear_cancel, "Остановить", stopIntent)
        if (reGrant) {
            val grantIntent = PendingIntent.getActivity(
                this, 2,
                Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
            b.addAction(android.R.drawable.ic_menu_gallery, "Разрешить снова", grantIntent)
            b.setContentIntent(grantIntent)
        }
        return b.build()
    }

    private fun showRunningNotification() {
        try {
            getSystemService(NotificationManager::class.java)
                .notify(1, buildNotification("Экран телефона передаётся на ПК", false))
        } catch (e: Exception) {
            Log.w(TAG, "Не удалось обновить уведомление: $e")
        }
    }

    private fun showReGrantNotification() {
        try {
            getSystemService(NotificationManager::class.java)
                .notify(1, buildNotification("Запись экрана остановлена — нажмите, чтобы разрешить снова", true))
        } catch (e: Exception) {
            Log.w(TAG, "Не удалось обновить уведомление: $e")
        }
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(CHANNEL_ID, "Док-станция", NotificationManager.IMPORTANCE_LOW)
                .apply { description = "Состояние передачи экрана на ПК" }
            getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
        }
    }

    override fun onDestroy() {
        synchronized(this) {
            destroyed = true
            captureStarting = false
            running = false
            isRunning = false
            projectionAlive = false
        }
        commandExecutor.shutdownNow()
        if (receiverRegistered) {
            runCatching { unregisterReceiver(usbReceiver) }
            receiverRegistered = false
        }
        val thread = captureThread
        val cleanup = Runnable {
            link?.close("service destroyed")
            stopAudio()
            releaseDockWakeLock()
            stopCaptureResources()
            val projection = mediaProjection
            mediaProjection = null
            runCatching { projection?.stop() }
            thread?.quitSafely()
        }
        if (handler?.post(cleanup) != true) cleanup.run()
        super.onDestroy()
    }
}
