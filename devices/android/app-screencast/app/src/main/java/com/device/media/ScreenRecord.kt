package com.device.media

import android.content.Context
import android.os.Handler
import android.os.HandlerThread
import android.util.Base64
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.io.RandomAccessFile

/**
 * Добавка pynelo (временно, pynelo docs/pcdock-requests/screen-record.md): команды компаньону для записи экрана
 * видеокодером телефона без ADB (PROTOCOL.md §9). Одна запись за раз; файл — в папке приложения, хост забирает его
 * частями (`ScreenRecordRead`: передачи файлов без ADB в pc-dock нет) и удаляет (`ScreenRecordDelete`).
 *
 * Ответ — JSON как у помощников pynelo: `ok: false` с кодом ошибки (`no_projection`, `busy`, `encoder_failed`,
 * `no_frames`, `not_found`, `bad_request`) — тоже данные, а не сбой команды.
 */
object ScreenRecord {
    private const val TAG = "DeviceMedia"
    private const val DEFAULT_MAX_S = 600
    private const val MAX_S = 3 * 3600
    private const val DEFAULT_READ = 512 * 1024
    private const val MAX_READ = 1024 * 1024
    /** Забытые записи (ПК отключили посреди записи) удаляются при следующей записи через сутки */
    private const val KEEP_MS = 24 * 3600 * 1000L

    private val lock = Any()
    /** Остановки по одной: срок и хост могут прийти разом — итог один */
    private val stopLock = Any()
    private var active: ScreenRecorder? = null
    /** Итоги законченных записей (по сроку или вручную) — для `ScreenRecordStop` после автоостановки */
    private val done = LinkedHashMap<String, JSONObject>()
    private val timer by lazy { Handler(HandlerThread("rec-timer").also { it.start() }.looper) }

    private fun fail(code: String, message: String) = JSONObject().put("ok", false).put("error", code).put("message", message)

    private fun dir(ctx: Context): File =
        File(ctx.getExternalFilesDir(null) ?: ctx.filesDir, "rec").also { it.mkdirs() }

    /** Файл записи по id (только наша папка, без путей от хоста) */
    private fun fileOf(ctx: Context, id: String): File? =
        if (Regex("^rec-[0-9]{6,20}$").matches(id)) File(dir(ctx), "$id.mp4") else null

    fun start(ctx: Context, j: JSONObject): JSONObject {
        val svc = ctx as? ScreenCaptureService ?: return fail("no_projection", "запись экрана — только в службе захвата")
        if (ScreenCaptureService.needsProjection() || !ScreenCaptureService.isRunning) {
            return fail("no_projection", "нет разрешения на запись экрана — откройте pynelo Mobile на телефоне")
        }
        val maxS = j.optInt("max_s", DEFAULT_MAX_S).coerceIn(1, MAX_S)
        val bitrate = j.optInt("bitrate_kbps", 1500).coerceIn(100, 50_000) * 1000
        val size = j.optInt("size", 540).coerceIn(0, 4000)
        val rec: ScreenRecorder
        synchronized(lock) {
            active?.let { return fail("busy", "уже идёт запись ${it.id}").put("id", it.id) }
            val d = dir(ctx)
            val old = System.currentTimeMillis() - KEEP_MS
            d.listFiles()?.filter { it.lastModified() < old }?.forEach { it.delete() }
            val id = "rec-${System.currentTimeMillis()}"
            rec = ScreenRecorder(id, File(d, "$id.mp4"), size, bitrate)
            active = rec
        }
        try {
            svc.attachRecorder(rec)
        } catch (e: Throwable) {
            synchronized(lock) { if (active === rec) active = null }
            runCatching { rec.release() }
            rec.file.delete()
            val code = (e as? ScreenRecorder.Failure)?.code ?: "encoder_failed"
            Log.w(TAG, "Запись не началась: $code ${e.message}")
            return fail(code, e.message ?: e.javaClass.simpleName)
        }
        timer.postAtTime({ stopNow(svc, rec, "max_s") }, rec.id, android.os.SystemClock.uptimeMillis() + maxS * 1000L)
        Log.d(TAG, "Запись ${rec.id}: ${rec.width}x${rec.height}, ${bitrate / 1000} кбит/с, не дольше $maxS с")
        return JSONObject().put("ok", true).put("id", rec.id).put("width", rec.width).put("height", rec.height)
            .put("max_s", maxS)
    }

    fun stop(ctx: Context, id: String): JSONObject {
        val rec = synchronized(lock) {
            done[id]?.let { return it }
            active?.takeIf { it.id == id } ?: return fail("not_found", "нет записи $id")
        }
        return stopNow(ctx as? ScreenCaptureService, rec, "host")
    }

    /** Остановить запись (хост, срок или проекция умерла) — итог один раз, повторный Stop отдаёт его же */
    private fun stopNow(svc: ScreenCaptureService?, rec: ScreenRecorder, why: String): JSONObject {
        synchronized(stopLock) {
            synchronized(lock) {
                done[rec.id]?.let { return it }
                if (active !== rec) return fail("not_found", "нет записи ${rec.id}")
            }
            timer.removeCallbacksAndMessages(rec.id)
            runCatching { svc?.detachRecorder(rec) }.onFailure { Log.w(TAG, "Запись ${rec.id}: экран не вернулся к кадрам: $it") }
            val r = rec.finish().put("stopped_by", why)
            synchronized(lock) {
                if (active === rec) active = null
                done[rec.id] = r
                while (done.size > 32) done.remove(done.keys.first())
            }
            Log.d(TAG, "Запись ${rec.id} остановлена ($why): ${r.optString("error", "ok")} ${r.optLong("bytes")} Б")
            return r
        }
    }

    /** Проекция умерла или служба остановлена: дописать файл в фоне (VirtualDisplay уже освобождён) */
    fun captureLost(rec: ScreenRecorder) {
        Thread({ stopNow(null, rec, "projection") }, "rec-lost").start()
    }

    fun read(ctx: Context, j: JSONObject): JSONObject {
        val id = j.optString("id")
        synchronized(lock) { if (active?.id == id) return fail("busy", "запись $id ещё идёт") }
        val f = fileOf(ctx, id) ?: return fail("bad_request", "неверный id")
        if (!f.isFile) return fail("not_found", "нет файла записи $id")
        val offset = j.optLong("offset", 0).coerceAtLeast(0)
        val max = j.optInt("max", DEFAULT_READ).coerceIn(1, MAX_READ)
        RandomAccessFile(f, "r").use { raf ->
            val size = raf.length()
            val n = minOf(max.toLong(), maxOf(0, size - offset)).toInt()
            val buf = ByteArray(n)
            raf.seek(offset)
            raf.readFully(buf)
            return JSONObject().put("ok", true).put("id", id).put("offset", offset).put("size", size)
                .put("eof", offset + n >= size).put("data", Base64.encodeToString(buf, Base64.NO_WRAP))
        }
    }

    fun delete(ctx: Context, id: String): JSONObject {
        synchronized(lock) {
            if (active?.id == id) return fail("busy", "запись $id ещё идёт")
            done.remove(id)
        }
        val f = fileOf(ctx, id) ?: return fail("bad_request", "неверный id")
        return JSONObject().put("ok", true).put("id", id).put("deleted", f.delete())
    }
}
