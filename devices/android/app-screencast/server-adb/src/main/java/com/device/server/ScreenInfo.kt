package com.device.server

import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import java.util.concurrent.atomic.AtomicBoolean

/** Размер, плотность и поворот основного дисплея. */
data class DisplayState(val width: Int, val height: Int, val dpi: Int, val rotation: Int)

/**
 * Состояние основного дисплея через закрытый `DisplayManagerGlobal.getDisplayInfo` (рефлексия,
 * `Method` кэшируется). Размеры уже в текущей ориентации.
 */
class ScreenInfo {
    private val hidden by lazy {
        runCatching {
            val cls = Class.forName("android.hardware.display.DisplayManagerGlobal")
            val global = cls.getDeclaredMethod("getInstance").invoke(null)!!
            global to cls.getMethod("getDisplayInfo", Int::class.javaPrimitiveType)
        }
    }
    private val displayManager by lazy { Hidden.displayManager(Hidden.context()) }
    private val fallbackLogged = AtomicBoolean()

    fun current(): DisplayState = displayState(::readHidden) { cause ->
        if (fallbackLogged.compareAndSet(false, true)) {
            Log.w("PcDockServer", "DisplayManagerGlobal недоступен, пробую получить размеры через Display", cause)
        }
        readPublic()
    }

    private fun readHidden(): DisplayState {
        val (global, getInfo) = hidden.getOrThrow()
        val info = getInfo.invoke(global, 0)!!
        val c = info.javaClass
        return DisplayState(
            width = c.getField("logicalWidth").getInt(info),
            height = c.getField("logicalHeight").getInt(info),
            dpi = c.getField("logicalDensityDpi").getInt(info),
            rotation = c.getField("rotation").getInt(info),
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
