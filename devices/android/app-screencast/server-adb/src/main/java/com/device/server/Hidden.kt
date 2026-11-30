package com.device.server

import android.content.Context
import android.content.ContextWrapper
import android.hardware.display.DisplayManager

/**
 * Контекст и `DisplayManager` для процесса без приложения (uid shell). Подход как у scrcpy:
 * создаём `ActivityThread` вручную, берём системный контекст и подставляем пакет `com.android.shell`,
 * иначе служба дисплеев не знает, от чьего имени создаётся виртуальный дисплей.
 */
object Hidden {
    const val PACKAGE = "com.android.shell"

    private val shellContext: Context by lazy {
        val atClass = Class.forName("android.app.ActivityThread")
        val ctor = atClass.getDeclaredConstructor().apply { isAccessible = true }
        val thread = ctor.newInstance()
        atClass.getDeclaredField("sCurrentActivityThread").apply { isAccessible = true }.set(null, thread)
        atClass.getDeclaredField("mSystemThread").apply { isAccessible = true }.setBoolean(thread, true)
        val system = atClass.getDeclaredMethod("getSystemContext").invoke(thread) as Context
        ShellContext(system)
    }

    /** Системный контекст с именем пакета shell. */
    fun context(): Context = shellContext

    fun displayManager(ctx: Context): DisplayManager {
        val reflective = runCatching {
            val ctor = DisplayManager::class.java.getDeclaredConstructor(Context::class.java).apply { isAccessible = true }
            ctor.newInstance(ctx)
        }
        return reflective.getOrElse { cause ->
            ctx.getSystemService(Context.DISPLAY_SERVICE) as? DisplayManager
                ?: throw IllegalStateException("DisplayManager недоступен", cause)
        }
    }

    private class ShellContext(base: Context) : ContextWrapper(base) {
        override fun getPackageName(): String = PACKAGE
        override fun getOpPackageName(): String = PACKAGE
        override fun getApplicationContext(): Context = this
    }
}
