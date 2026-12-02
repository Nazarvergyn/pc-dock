package com.device.server

import android.os.SystemClock
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import java.util.concurrent.atomic.AtomicBoolean

/** Размер, плотность и поворот основного дисплея. */
data class DisplayState(val width: Int, val height: Int, val dpi: Int, val rotation: Int)

/**
 * Состояние основного дисплея через закрытый `DisplayManagerGlobal.getDisplayInfo` (рефлексия,
 * поля и метод кэшируются). Размеры уже в текущей ориентации.
 */
class ScreenInfo {
    private val hidden by lazy {
        runCatching {
            val cls = Class.forName("android.hardware.display.DisplayManagerGlobal")
            val global = cls.getDeclaredMethod("getInstance").invoke(null)!!
            val method = cls.getMethod("getDisplayInfo", Int::class.javaPrimitiveType)
            val info = method.returnType
            HiddenDisplay(
                global, method, info.getField("logicalWidth"), info.getField("logicalHeight"),
                info.getField("logicalDensityDpi"), info.getField("rotation"),
            )
        }
    }
    private val displayManager by lazy { Hidden.displayManager(Hidden.context()) }
    private val fallbackLogged = AtomicBoolean()

    private class HiddenDisplay(
        val global: Any,
        val method: java.lang.reflect.Method,
        val width: java.lang.reflect.Field,
        val height: java.lang.reflect.Field,
        val dpi: java.lang.reflect.Field,
        val rotation: java.lang.reflect.Field,
    )

    private var cached: DisplayState? = null
    private var refreshedAt = 0L

    @Synchronized
    fun current(): DisplayState {
        val now = SystemClock.elapsedRealtime()
        cached?.takeIf { now - refreshedAt < 100 }?.let { return it }
        return displayState(::readHidden) { cause ->
            if (fallbackLogged.compareAndSet(false, true)) {
                Log.w("PcDockServer", "DisplayManagerGlobal недоступен, пробую получить размеры через Display", cause)
            }
            readPublic()
        }.also {
            cached = it
            refreshedAt = SystemClock.elapsedRealtime()
        }
    }

    @Synchronized
    fun invalidate() {
        cached = null
    }

    private fun readHidden(): DisplayState {
        val reader = hidden.getOrThrow()
        val info = reader.method.invoke(reader.global, 0)!!
        return DisplayState(
            reader.width.getInt(info), reader.height.getInt(info),
            reader.dpi.getInt(info), reader.rotation.getInt(info),
        )
    }

    @Suppress("DEPRECATION")
    private fun readPublic(): DisplayState {
        val display = displayManager.getDisplay(Display.DEFAULT_DISPLAY)
            ?: error("основной дисплей недоступен")
        val metrics = DisplayMetrics().also(display::getRealMetrics)
        return DisplayState(metrics.widthPixels, metrics.heightPixels, metrics.densityDpi, display.rotation)
    }
}

internal fun displayState(primary: () -> DisplayState, fallback: (Exception) -> DisplayState): DisplayState {
    try {
        return primary()
    } catch (primaryError: Exception) {
        try {
            return fallback(primaryError)
        } catch (fallbackError: Exception) {
            throw IllegalStateException("не удалось получить размеры основного дисплея", fallbackError)
                .apply { addSuppressed(primaryError) }
        }
    }
}
