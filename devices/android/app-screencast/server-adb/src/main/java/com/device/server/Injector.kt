package com.device.server

import android.os.SystemClock
import android.util.Log
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyEvent
import android.view.MotionEvent
import com.device.media.HidReports

/**
 * Ввод через `InputManager.injectInputEvent` (закрытый API, доступен uid shell; Accessibility не нужен).
 * Мультитач, давление и площадь пятна уходят в `MotionEvent`. HID-репорты те же, что строит Rust-ядро.
 *
 * Метод InputManager вызывается через рефлексию; `Method` ищется один раз при создании.
 * Не потокобезопасен: вызывать из одного потока.
 */
class Injector(private val screen: ScreenInfo) {
    private val tag = "PcDockServer"

    private val manager: Any
    private val inject: java.lang.reflect.Method
    private var waitForResult = false

    init {
        // Основной путь — сама служба ввода (`IInputManager`): её интерфейс стабилен с давних версий,
        // а `InputManager.getInstance()` на Android 15 в процессе без приложения возвращает null.
        var m: Any? = null
        var f: java.lang.reflect.Method? = null
        try {
            val binder = Class.forName("android.os.ServiceManager")
                .getMethod("getService", String::class.java).invoke(null, "input") as android.os.IBinder
            m = Class.forName("android.hardware.input.IInputManager\$Stub")
                .getMethod("asInterface", android.os.IBinder::class.java).invoke(null, binder)
            f = m!!.javaClass.getMethod("injectInputEvent", InputEvent::class.java, Int::class.javaPrimitiveType)
        } catch (e: Throwable) {
            Log.w(tag, "IInputManager недоступен ($e), пробую InputManager.getInstance()")
        }
        if (m == null || f == null) {
            val cls = Class.forName("android.hardware.input.InputManager")
            m = cls.getDeclaredMethod("getInstance").invoke(null)!!
            f = cls.getMethod("injectInputEvent", InputEvent::class.java, Int::class.javaPrimitiveType)
        }
        manager = m!!
        inject = f!!
    }

    private class Contact(val id: Int, var x: Float, var y: Float, var pressure: Float, var w: Float, var h: Float)

    /** Активные пальцы в порядке касания: индекс в списке = индекс указателя в MotionEvent. */
    private val contacts = ArrayList<Contact>()
    private var touchDownTime = 0L

    private var mouseX = -1f
    private var mouseY = -1f
    private var mouseScreen: DisplayState? = null
    private var mouseButtons = 0
    private var mouseDownTime = 0L

    private var keyboardPressed = emptySet<Int>()
    private var keyboardModifiers = 0

    /** Возвращает текст ошибки, если Android отклонил отчёт. */
    fun handle(hidId: Int, payload: ByteArray, confirmed: Boolean = false): String? =
        withConfirmation(confirmed) {
            try {
                when (hidId) {
                    1 -> touch(payload)
                    2 -> keyboard(payload)
                    3 -> mouse(payload)
                    else -> "hid id $hidId"
                }
            } catch (e: Throwable) {
                Log.e(tag, "Сбой инъекции", e)
                "injection failed: $e"
            }
        }

    private inline fun <T> withConfirmation(confirmed: Boolean, action: () -> T): T {
        val previous = waitForResult
        waitForResult = confirmed
        return try {
            action()
        } finally {
            waitForResult = previous
        }
    }

    // ----- тач -----

    private fun touch(r: ByteArray): String? {
        val t = HidReports.touch(r) ?: return "короткий тач-репорт"
        val s = screen.current()
        val (px, py) = HidReports.bodyToDisplay(t.x, t.y, s.rotation)
        // Пятно поворачивается вместе с телефоном: на 90° и 270° ширина и высота меняются местами.
        val (fw, fh) = if (s.rotation % 2 == 1) Pair(t.height, t.width) else Pair(t.width, t.height)
        val x = px * (s.width - 1)
        val y = py * (s.height - 1)
        val known = contacts.indexOfFirst { it.id == t.id }
        if (t.tip) {
            if (known < 0) {
                val c = Contact(t.id, x, y, t.pressure, fw * s.width, fh * s.height)
                contacts.add(c)
                val now = SystemClock.uptimeMillis()
                if (contacts.size == 1) touchDownTime = now
                val action = if (contacts.size == 1) MotionEvent.ACTION_DOWN
                else MotionEvent.ACTION_POINTER_DOWN or ((contacts.size - 1) shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
                try {
                    send(action, now, s)
                } catch (error: Throwable) {
                    contacts.removeAt(contacts.lastIndex)
                    throw error
                }
            } else {
                contacts[known].apply {
                    this.x = x
                    this.y = y
                    pressure = t.pressure
                    w = fw * s.width
                    h = fh * s.height
                }
                send(MotionEvent.ACTION_MOVE, SystemClock.uptimeMillis(), s)
            }
        } else if (known >= 0) {
            contacts[known].apply {
                this.x = x
                this.y = y
            }
            val action = if (contacts.size == 1) MotionEvent.ACTION_UP
            else MotionEvent.ACTION_POINTER_UP or (known shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
            // ВРЕМЕННО (pynelo, 15.12.2026): палец отпущен и тогда, когда Android не принял отпускание (жест он уже
            // отменил) — иначе палец «висит» в списке, а ACTION_CANCEL уборки тоже отклоняется; см.
            // docs/pcdock-requests/input-rejected.md (pynelo)
            try {
                send(action, SystemClock.uptimeMillis(), s)
            } finally {
                contacts.removeAt(known)
            }
        }
        return null
    }

    private fun send(action: Int, now: Long, geometry: DisplayState) {
        val side = maxOf(geometry.width, geometry.height).toFloat()
        val n = contacts.size
        val props = Array(n) { MotionEvent.PointerProperties() }
        val coords = Array(n) { MotionEvent.PointerCoords() }
        contacts.forEachIndexed { i, c ->
            props[i].id = c.id
            props[i].toolType = MotionEvent.TOOL_TYPE_FINGER
            coords[i].x = c.x
            coords[i].y = c.y
            coords[i].pressure = c.pressure
            coords[i].size = (maxOf(c.w, c.h) / side)
                .coerceIn(0f, 1f)
            coords[i].touchMajor = maxOf(c.w, c.h)
            coords[i].touchMinor = minOf(c.w, c.h)
        }
        val e = MotionEvent.obtain(
            touchDownTime, now, action, n, props, coords, 0, 0, 1f, 1f, 0, 0,
            InputDevice.SOURCE_TOUCHSCREEN, 0,
        )
        try {
            injectAccepted(e, touchActionName(action), debugRejects(action))
        } finally {
            e.recycle()
        }
    }

    // ВРЕМЕННО (pynelo, 15.12.2026): отладка отказов Android без «капризного» телефона. Есть файл
    // /data/local/tmp/pcdock-reject-up — движение, отпускание и ACTION_CANCEL пальца применяются как обычно, но
    // отвечают «Android отклонил событие ввода» (жест на телефоне не залипает); в файле `once` — один раз, затем файл
    // удаляется. Создать может только shell (adb). Убрать вместе с латкой; см. docs/pcdock-requests/input-rejected.md
    // (pynelo)
    private var debugRejectCheckedAt = 0L
    private var debugRejectMode: String? = null

    private fun debugRejects(action: Int): Boolean {
        val masked = action and MotionEvent.ACTION_MASK
        if (masked == MotionEvent.ACTION_DOWN || masked == MotionEvent.ACTION_POINTER_DOWN) return false
        val now = SystemClock.uptimeMillis()
        if (now - debugRejectCheckedAt >= 1000) {
            debugRejectCheckedAt = now
            debugRejectMode = try {
                java.io.File(DEBUG_REJECT_FILE).takeIf { it.exists() }?.readText()?.trim()
            } catch (_: Throwable) {
                null
            }
        }
        val mode = debugRejectMode ?: return false
        if (mode == "once") {
            debugRejectMode = null
            try {
                java.io.File(DEBUG_REJECT_FILE).delete()
            } catch (_: Throwable) {
            }
        }
        return true
    }

    // ----- мышь -----

    private fun mouse(r: ByteArray): String? {
        val m = HidReports.mouse(r) ?: return "короткий mouse-репорт"
        val s = screen.current()
        if (mouseX < 0 || geometryChanged(mouseScreen, s)) {
            mouseX = s.width / 2f
            mouseY = s.height / 2f
        }
        mouseScreen = s
        mouseX = (mouseX + m.dx).coerceIn(0f, (s.width - 1).toFloat())
        mouseY = (mouseY + m.dy).coerceIn(0f, (s.height - 1).toFloat())
        val now = SystemClock.uptimeMillis()
        val pressed = m.buttons
        val changed = pressed xor mouseButtons
        if (changed != 0 && pressed != 0 && mouseButtons == 0) mouseDownTime = now
        val action = when {
            mouseButtons == 0 && pressed != 0 -> MotionEvent.ACTION_DOWN
            mouseButtons != 0 && pressed == 0 -> MotionEvent.ACTION_UP
            pressed != 0 -> MotionEvent.ACTION_MOVE
            else -> MotionEvent.ACTION_HOVER_MOVE
        }
        mouseEvent(action, now, buttonState(pressed), 0f, 0f)
        mouseButtons = pressed
        if (m.wheelV != 0 || m.wheelH != 0) {
            mouseEvent(MotionEvent.ACTION_SCROLL, now, buttonState(pressed), m.wheelH.toFloat(), m.wheelV.toFloat())
        }
        return null
    }

    private fun buttonState(bits: Int): Int {
        var b = 0
        if (bits and 1 != 0) b = b or MotionEvent.BUTTON_PRIMARY
        if (bits and 2 != 0) b = b or MotionEvent.BUTTON_SECONDARY
        if (bits and 4 != 0) b = b or MotionEvent.BUTTON_TERTIARY
        return b
    }

    private fun mouseEvent(action: Int, now: Long, buttons: Int, hscroll: Float, vscroll: Float) {
        val props = arrayOf(MotionEvent.PointerProperties().apply {
            id = 0
            toolType = MotionEvent.TOOL_TYPE_MOUSE
        })
        val coords = arrayOf(MotionEvent.PointerCoords().apply {
            x = mouseX
            y = mouseY
            pressure = if (buttons != 0) 1f else 0f
            size = 1f
            setAxisValue(MotionEvent.AXIS_HSCROLL, hscroll)
            // Колесо вверх (положительное значение ядра) — прокрутка вверх, у Android это положительный VSCROLL.
            setAxisValue(MotionEvent.AXIS_VSCROLL, vscroll)
        })
        val e = MotionEvent.obtain(
            if (mouseDownTime != 0L) mouseDownTime else now, now, action, 1, props, coords, 0, buttons, 1f, 1f, 0, 0,
            InputDevice.SOURCE_MOUSE, 0,
        )
        try {
            injectAccepted(e, "mouse ${MotionEvent.actionToString(action)}")
        } finally {
            e.recycle()
        }
    }

    // ----- клавиатура -----

    private fun keyboard(r: ByteArray): String? {
        val k = HidReports.keyboard(r) ?: return "короткий keyboard-репорт"
        val now = SystemClock.uptimeMillis()
        val modifiers = modifierUsages(k.modifiers)
        val previousModifiers = modifierUsages(keyboardModifiers)
        val pressed = k.keys.toSet()
        val meta = keyboardMetaState(k.modifiers)
        val previousMeta = keyboardMetaState(keyboardModifiers)
        var unsupported: String? = null
        for (u in keyboardPressed - pressed) {
            if (key(KeyEvent.ACTION_UP, u, now, previousMeta)) keyboardPressed -= u
        }
        for (u in previousModifiers - modifiers) {
            if (key(KeyEvent.ACTION_UP, u, now, meta)) {
                keyboardModifiers = keyboardModifiers and (1 shl (u - 0xE0)).inv()
            }
        }
        for (u in modifiers - previousModifiers) {
            if (key(KeyEvent.ACTION_DOWN, u, now, meta)) {
                keyboardModifiers = keyboardModifiers or (1 shl (u - 0xE0))
            }
        }
        for (u in pressed - keyboardPressed) {
            if (key(KeyEvent.ACTION_DOWN, u, now, meta)) keyboardPressed += u
            else unsupported = "клавиша $u"
        }
        return unsupported
    }

    /** Биты модификаторов HID → usage-коды клавиш (0xE0..0xE7). */
    private fun modifierUsages(mods: Int) = (0..7).filter { mods and (1 shl it) != 0 }.map { 0xE0 + it }.toSet()

    private val keyDownTimes = mutableMapOf<Int, Long>()

    private fun key(action: Int, usage: Int, now: Long, meta: Int): Boolean {
        val code = Keymap.androidKey(usage)
        if (code == 0) return false
        val e = KeyEvent(keyDownTimes[usage] ?: now, now, action, code, 0, meta, 0, 0, 0, InputDevice.SOURCE_KEYBOARD)
        injectAccepted(e, if (action == KeyEvent.ACTION_DOWN) "key down" else "key up")
        if (action == KeyEvent.ACTION_DOWN) keyDownTimes[usage] = now else keyDownTimes.remove(usage)
        return true
    }

    private fun injectAccepted(event: InputEvent, what: String, debugReject: Boolean = false) {
        // InputManager.INJECT_INPUT_EVENT_MODE_WAIT_FOR_RESULT = 1.
        val mode = if (waitForResult) 1 else 0
        // ВРЕМЕННО (pynelo, 07.12.2026): причина отказа — из InvocationTargetException наружу (MIUI без «Отладка по USB
        // (настройки безопасности)» — SecurityException «…requires INJECT_EVENTS permission»), иначе ПК видит только
        // «InvocationTargetException» — убрать, когда автор сделает своё; см. docs/pcdock-requests/input-rejected.md (pynelo)
        val accepted = try {
            inject.invoke(manager, event, mode)
        } catch (e: java.lang.reflect.InvocationTargetException) {
            throw e.cause ?: e
        }
        // ВРЕМЕННО (pynelo, 15.12.2026): в тексте и в журнале — какое действие отклонено (down/move/up/cancel); см.
        // docs/pcdock-requests/input-rejected.md (pynelo)
        if (accepted != true || debugReject) {
            Log.w(tag, "Android отклонил $what${if (debugReject) " (отладка: $DEBUG_REJECT_FILE)" else ""}")
            throw InputRejected(what)
        }
    }

    /** Побудка: нажатие и отпускание KEYCODE_WAKEUP. */
    fun wake(): String? = try {
        val now = SystemClock.uptimeMillis()
        for (action in intArrayOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            injectAccepted(KeyEvent(now, now, action, KeyEvent.KEYCODE_WAKEUP, 0, 0, 0, 0, 0, InputDevice.SOURCE_KEYBOARD), "wake")
        }
        null
    } catch (e: Throwable) {
        Log.w(tag, "wake: $e")
        "wake failed: $e"
    }

    /** Отпускает всё удержанное: вызывается при закрытии канала, чтобы не залипли кнопки. */
    fun releaseAll(): String? = withConfirmation(true, ::releaseHeldInput)

    private fun releaseHeldInput(): String? {
        val now = SystemClock.uptimeMillis()
        var failure: String? = null
        fun release(device: String, action: () -> Unit) {
            try {
                action()
            } catch (error: Throwable) {
                val message = "Не удалось отпустить $device"
                if (failure == null) failure = "$message: ${error.message}"
                Log.w(tag, message, error)
            }
        }
        if (contacts.isNotEmpty()) {
            release("touch") {
                // ВРЕМЕННО (pynelo, 15.12.2026): Android не принял ACTION_CANCEL — значит, жест он уже отменил сам:
                // пальцы отпущены, это не сбой; список пальцев очищается в любом случае, иначе каждый следующий
                // ReleaseAll снова шлёт отклоняемый CANCEL; см. docs/pcdock-requests/input-rejected.md (pynelo)
                try {
                    send(MotionEvent.ACTION_CANCEL, now, screen.current())
                } catch (rejected: InputRejected) {
                    Log.i(tag, "ACTION_CANCEL не принят: жест уже отменён Android, пальцы считаем отпущенными")
                } finally {
                    contacts.clear()
                }
            }
        }
        if (mouseButtons != 0) {
            release("mouse") {
                mouseEvent(MotionEvent.ACTION_UP, now, 0, 0f, 0f)
                mouseButtons = 0
            }
        }
        for (usage in keyboardPressed) {
            release("key $usage") {
                if (key(KeyEvent.ACTION_UP, usage, now, keyboardMetaState(keyboardModifiers))) {
                    keyboardPressed -= usage
                }
            }
        }
        for (usage in modifierUsages(keyboardModifiers)) {
            release("modifier $usage") {
                if (key(KeyEvent.ACTION_UP, usage, now, 0)) {
                    keyboardModifiers = keyboardModifiers and (1 shl (usage - 0xE0)).inv()
                }
            }
        }
        mouseScreen = null
        return failure
    }
}

/** ВРЕМЕННО (pynelo, 15.12.2026): файл отладочных отказов ввода, см. `Injector.debugRejects`. */
internal const val DEBUG_REJECT_FILE = "/data/local/tmp/pcdock-reject-up"

/** Android вернул false на injectInputEvent: событие `what` (down/move/up/cancel…) не принято. */
internal class InputRejected(val what: String) : IllegalStateException("Android отклонил событие ввода ($what)")

/** Короткое имя действия касания для журнала и текста отказа: down, pointer_down, move, up, pointer_up, cancel. */
internal fun touchActionName(action: Int): String = when (action and MotionEvent.ACTION_MASK) {
    MotionEvent.ACTION_DOWN -> "down"
    MotionEvent.ACTION_POINTER_DOWN -> "pointer_down"
    MotionEvent.ACTION_MOVE -> "move"
    MotionEvent.ACTION_UP -> "up"
    MotionEvent.ACTION_POINTER_UP -> "pointer_up"
    MotionEvent.ACTION_CANCEL -> "cancel"
    else -> "action $action"
}

internal fun geometryChanged(old: DisplayState?, new: DisplayState): Boolean =
    old == null || old.width != new.width || old.height != new.height || old.rotation != new.rotation

private val keyboardModifierFlags = intArrayOf(
        KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_LEFT_ON,
        KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON,
        KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON,
        KeyEvent.META_META_ON or KeyEvent.META_META_LEFT_ON,
        KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_RIGHT_ON,
        KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_RIGHT_ON,
        KeyEvent.META_ALT_ON or KeyEvent.META_ALT_RIGHT_ON,
        KeyEvent.META_META_ON or KeyEvent.META_META_RIGHT_ON,
)

internal fun keyboardMetaState(modifiers: Int): Int {
    var state = 0
    for (bit in keyboardModifierFlags.indices) {
        if (modifiers and (1 shl bit) != 0) state = state or keyboardModifierFlags[bit]
    }
    return state
}
