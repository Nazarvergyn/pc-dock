package com.device.media

import android.accessibilityservice.AccessibilityService
import android.graphics.Rect
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.DisplayMetrics
import android.util.Log
import android.util.Xml
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import java.io.StringWriter
import java.util.ArrayDeque

internal object ScreenTreeCache {
    data class Snapshot(val revision: Long, val xml: String?, val active: Boolean, val capturedUs: Long)

    private val monitor = Object()
    private var current = Snapshot(0, null, false, 0)

    fun publish(xml: String?, active: Boolean) = synchronized(monitor) {
        if (current.xml != xml || current.active != active) {
            current = Snapshot(maxOf(current.revision + 1, SystemClock.elapsedRealtimeNanos()), xml, active, System.nanoTime() / 1000)
            monitor.notifyAll()
        }
    }

    fun read(after: Long, waitMs: Long): Snapshot = synchronized(monitor) {
        val end = SystemClock.elapsedRealtime() + waitMs.coerceIn(0, 1500)
        while (current.active && current.revision == after) {
            val left = end - SystemClock.elapsedRealtime()
            if (left <= 0) break
            monitor.wait(left)
        }
        current
    }
}

class ScreenTreeService : AccessibilityService() {
    companion object {
        /** Запущенная служба — для ввода текста и плитки Wi-Fi (TextInput, WifiToggle; добавка pynelo). */
        @Volatile
        var instance: ScreenTreeService? = null
            private set
    }

    private val handler = Handler(Looper.getMainLooper())
    private var scheduled = false
    private val refresh = Runnable {
        scheduled = false
        try {
            ScreenTreeCache.publish(snapshot(), true)
        } catch (e: Exception) {
            Log.w("PcDockScreenTree", "Не удалось обновить дерево экрана", e)
            ScreenTreeCache.publish(null, true)
        }
    }

    override fun onServiceConnected() {
        instance = this
        ScreenTreeCache.publish(null, true)
        schedule()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) = schedule()
    override fun onInterrupt() = Unit

    override fun onDestroy() {
        instance = null
        handler.removeCallbacks(refresh)
        ScreenTreeCache.publish(null, false)
        super.onDestroy()
    }

    private fun schedule() {
        if (!scheduled) {
            scheduled = true
            handler.postDelayed(refresh, 60)
        }
    }

    @Suppress("DEPRECATION")
    private fun snapshot(): String? {
        val root = rootInActiveWindow ?: return null
        val writer = StringWriter()
        val xml = Xml.newSerializer().apply { setOutput(writer) }
        val bounds = Rect()
        val pending = ArrayDeque<AccessibilityNodeInfo>()
        pending.add(root)
        try {
            val display = (getSystemService(WINDOW_SERVICE) as WindowManager).defaultDisplay
            val metrics = DisplayMetrics().also(display::getRealMetrics)
            xml.startTag(null, "hierarchy")
            xml.attribute(null, "rotation", display.rotation.toString())
            xml.attribute(null, "width", metrics.widthPixels.toString())
            xml.attribute(null, "height", metrics.heightPixels.toString())
            var visited = 0
            var truncated = false
            while (pending.isNotEmpty() && visited < 750 && writer.buffer.length < 96 * 1024) {
                val node = pending.removeFirst()
                visited++
                try {
                    for (index in node.childCount - 1 downTo 0) {
                        if (visited + pending.size >= 750) {
                            truncated = true
                            break
                        }
                        node.getChild(index)?.let(pending::addFirst)
                    }
                    if (!node.isVisibleToUser) continue
                    node.getBoundsInScreen(bounds)
                    xml.startTag(null, "node")
                    fun attr(key: String, value: CharSequence?) {
                        val text = value?.toString().orEmpty()
                        var end = minOf(256, text.length)
                        if (end < text.length) {
                            truncated = true
                            if (text[end - 1].isHighSurrogate()) end--
                        }
                        xml.attribute(null, key, text.take(end).filter { it >= ' ' || it in "\n\r\t" })
                    }
                    attr("bounds", "[${bounds.left},${bounds.top}][${bounds.right},${bounds.bottom}]")
                    attr("text", if (node.isPassword) null else node.text)
                    attr("content-desc", if (node.isPassword) null else node.contentDescription)
                    attr("resource-id", node.viewIdResourceName)
                    attr("class", node.className)
                    attr("package", node.packageName)
                    for ((key, value) in listOf(
                        "clickable" to node.isClickable, "enabled" to node.isEnabled, "checked" to node.isChecked,
                        "checkable" to node.isCheckable, "focused" to node.isFocused, "scrollable" to node.isScrollable,
                        "selected" to node.isSelected,
                    )) attr(key, value.toString())
                    xml.endTag(null, "node")
                } finally {
                    node.recycle()
                }
            }
            if (truncated || pending.isNotEmpty()) {
                xml.startTag(null, "truncated")
                xml.endTag(null, "truncated")
            }
        } finally {
            pending.forEach { it.recycle() }
        }
        xml.endTag(null, "hierarchy")
        xml.flush()
        return writer.toString()
    }
}
