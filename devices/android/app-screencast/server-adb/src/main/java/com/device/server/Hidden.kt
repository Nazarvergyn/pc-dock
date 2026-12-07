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
        val current = atClass.getDeclaredField("sCurrentActivityThread").apply { isAccessible = true }
        val getContext = atClass.getDeclaredMethod("getSystemContext")
        atClass.getDeclaredField("mSystemThread").apply { isAccessible = true }.setBoolean(thread, true)
        fillConfigurationController(atClass, thread)
        val previous = current.get(null)
        current.set(null, thread)
        try {
            ShellContext(getContext.invoke(thread) as Context)
        } catch (e: Throwable) {
            runCatching { current.set(null, previous) }.exceptionOrNull()?.let(e::addSuppressed)
            throw e
        }
    }

    /**
     * ВРЕМЕННО (pynelo, 07.12.2026): на Android 16 у созданного вручную `ActivityThread` пусто `mConfigurationController`,
     * и `getSystemContext()` падает с NullPointerException (`ConfigurationController.getConfiguration()`). Заполняем
     * его, как scrcpy (`Workarounds.fillConfigurationController`) — убрать, когда автор сделает своё; см.
     * docs/pcdock-requests/server-adb-android16-context.md (pynelo). Поля нет (старый Android) — ничего не делаем.
     */
    private fun fillConfigurationController(atClass: Class<*>, thread: Any) {
        val field = runCatching { atClass.getDeclaredField("mConfigurationController") }.getOrNull() ?: return
        field.isAccessible = true
        if (field.get(thread) != null) return
        val controller = Class.forName("android.app.ConfigurationController")
        val internal = Class.forName("android.app.ActivityThreadInternal")
        val ctor = controller.getDeclaredConstructor(internal).apply { isAccessible = true }
        field.set(thread, ctor.newInstance(thread))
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
