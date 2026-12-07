package com.device.server

import android.graphics.Rect
import android.os.Build
import android.os.IBinder
import android.view.Surface

/**
 * ВРЕМЕННО (pynelo, 07.12.2026): захват на Android 13 и старше через `SurfaceControl.createDisplay`, как scrcpy
 * (`ScreenCapture`). Скрытый `DisplayManager.createVirtualDisplay(имя, w, h, номерДисплея, поверхность)` есть только с
 * Android 14, а публичный с `AUTO_MIRROR` shell не может (нет `CAPTURE_VIDEO_OUTPUT`) — убрать, когда автор сделает
 * своё; см. docs/pcdock-requests/server-adb-capture-api33.md (pynelo).
 */
internal class LegacyDisplay private constructor(private val token: IBinder) {
    fun release() {
        runCatching { surfaceControl.getMethod("destroyDisplay", IBinder::class.java).invoke(null, token) }
    }

    companion object {
        private val surfaceControl: Class<*> by lazy { Class.forName("android.view.SurfaceControl") }

        val secure: Boolean
            get() = secureDisplay(Build.VERSION.SDK_INT, Build.VERSION.CODENAME)

        /**
         * Зеркало слоя `layerStack` основного дисплея размером `d` (уже в текущей ориентации) в `surface` размером
         * `w`×`h`. Поворот — ориентация 0: при повороте экрана Capture пересоздаёт дисплей под новый размер.
         */
        fun create(d: DisplayState, layerStack: Int, w: Int, h: Int, surface: Surface): LegacyDisplay {
            val sc = surfaceControl
            val token = sc.getMethod("createDisplay", String::class.java, Boolean::class.javaPrimitiveType)
                .invoke(null, "pcdock", secure) as IBinder
            try {
                sc.getMethod("openTransaction").invoke(null)
                try {
                    sc.getMethod("setDisplaySurface", IBinder::class.java, Surface::class.java).invoke(null, token, surface)
                    sc.getMethod(
                        "setDisplayProjection", IBinder::class.java, Int::class.javaPrimitiveType,
                        Rect::class.java, Rect::class.java,
                    ).invoke(null, token, 0, Rect(0, 0, d.width, d.height), Rect(0, 0, w, h))
                    sc.getMethod("setDisplayLayerStack", IBinder::class.java, Int::class.javaPrimitiveType)
                        .invoke(null, token, layerStack)
                } finally {
                    sc.getMethod("closeTransaction").invoke(null)
                }
            } catch (e: Throwable) {
                runCatching { sc.getMethod("destroyDisplay", IBinder::class.java).invoke(null, token) }
                    .exceptionOrNull()?.let(e::addSuppressed)
                throw e
            }
            return LegacyDisplay(token)
        }

        /** Слой основного дисплея (`DisplayInfo.layerStack`); не прочитался — 0, как у основного дисплея. */
        fun layerStack(): Int = runCatching {
            val cls = Class.forName("android.hardware.display.DisplayManagerGlobal")
            val global = cls.getDeclaredMethod("getInstance").invoke(null)
            val info = cls.getMethod("getDisplayInfo", Int::class.javaPrimitiveType).invoke(global, 0)!!
            info.javaClass.getField("layerStack").getInt(info)
        }.getOrDefault(0)
    }
}

/** С Android 12 shell не может создать защищённый дисплей (как у scrcpy; превью Android 12 — API 30 с кодом «S»). */
internal fun secureDisplay(sdk: Int, codename: String?): Boolean = sdk < 30 || (sdk == 30 && codename != "S")
