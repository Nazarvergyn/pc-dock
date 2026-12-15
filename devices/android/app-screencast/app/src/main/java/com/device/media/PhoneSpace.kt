package com.device.media

import android.content.ContentUris
import android.content.Context
import android.content.pm.LauncherApps
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import android.provider.MediaStore
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * Добавка pynelo (без ADB, чистый USB): пространства телефона — пользователи Android («второе пространство»,
 * клонирование приложений). PROTOCOL.md §9. Те же команды демон выполняет по ADB (`am switch-user`,
 * `content --user`); здесь — то, что обычному приложению доступно без ADB.
 *
 * Компаньон работает в пользователе, который сейчас на экране (USB-аксессуар соединяется с его приложением), поэтому
 * «свой» пользователь — видимое пространство. В другого полного пользователя обычное приложение не может ни
 * переключить телефон, ни положить файл — такие команды отвечают `needs_adb: …` с причиной.
 */
object PhoneSpace {
    /** Сколько всего ждать галерею: срок ответа компаньона — 15 с (PROTOCOL.md §9). */
    private const val MEDIA_WAIT_MS = 12_000L
    private const val POLL_MS = 500L

    /** Пользователь Android этого приложения (`uid / 100000`, как `UserHandle.getUserId`). */
    fun ownUser(): Int = Process.myUid() / 100_000

    /** Номер пользователя у `UserHandle` (его `hashCode` — тот же номер; так же в `PhoneSetup.profiles`). */
    private fun idOf(h: UserHandle): Int = h.hashCode()

    private fun needsAdb(what: String, user: Int): Nothing =
        throw IllegalStateException("needs_adb: $what без ADB нельзя — компаньон работает в пространстве ${ownUser()}; включите отладку по USB или переключите телефон в пространство $user")

    /** `{current_user, foreground_user, foreground_package, users: [{id, full, running}]}` */
    fun state(ctx: Context): JSONObject {
        val own = ownUser()
        val fg = PhoneCommands.run(ctx, JSONObject().put("op", "ForegroundApp").toString())
        val pkg = if (fg.ok) JSONObject(fg.body).optString("package").ifEmpty { null } else null
        val users = JSONArray().put(JSONObject().put("id", own).put("full", true).put("running", true))
        val um = ctx.getSystemService(Context.USER_SERVICE) as UserManager
        val la = ctx.getSystemService(Context.LAUNCHER_APPS_SERVICE) as LauncherApps
        for (h in la.profiles) {
            val id = idOf(h)
            if (id == own) continue
            val running = try {
                um.isUserRunning(h)
            } catch (e: Exception) {
                false
            }
            users.put(JSONObject().put("id", id).put("full", false).put("running", running))
        }
        return JSONObject().put("current_user", own).put("foreground_user", own)
            .put("foreground_package", pkg ?: JSONObject.NULL).put("users", users)
    }

    /** Свой пользователь — ответ сразу; переключить телефон без ADB нельзя. */
    fun switchUser(user: Int): JSONObject {
        if (user != ownUser()) needsAdb("переключить пространство телефона на $user", user)
        return JSONObject().put("current_user", user)
    }

    /** Свой пользователь — как `LaunchApp`; профиль, видимый этому пользователю, — через `LauncherApps`. */
    fun launch(ctx: Context, pkg: String, user: Int): JSONObject {
        if (user == ownUser()) {
            val r = PhoneCommands.run(ctx, JSONObject().put("op", "LaunchApp").put("package", pkg).toString())
            if (!r.ok) throw IllegalStateException(r.body)
            return JSONObject(r.body)
        }
        val la = ctx.getSystemService(Context.LAUNCHER_APPS_SERVICE) as LauncherApps
        val h = la.profiles.firstOrNull { idOf(it) == user } ?: needsAdb("открыть приложение в пространстве $user", user)
        val activity = la.getActivityList(pkg, h).firstOrNull()
            ?: throw IllegalArgumentException("not_found: $pkg не стоит в пространстве телефона $user")
        // Из фона Android может не пустить запуск (как у LaunchApp); ошибку отдаём как есть
        la.startMainActivity(activity.componentName, h, null, null)
        return JSONObject().put("package", pkg)
    }

    /**
     * Файл `/sdcard/…` — в галерею пользователя `user`. Без ADB — только свой пользователь: файл уже лежит у него
     * (`/sdcard` — его хранилище), галерея пересканирует его; длительность видео — если Android её отдаёт.
     */
    fun mediaToUser(ctx: Context, src: String, user: Int): JSONObject {
        val own = ownUser()
        if (user != own) needsAdb("положить файл в галерею пространства $user", user)
        require(src.startsWith("/sdcard/") && !src.contains("..")) { "недопустимый путь на телефоне: $src" }
        val path = "/storage/emulated/$own/" + src.removePrefix("/sdcard/")
        val start = System.currentTimeMillis()
        val done = CountDownLatch(1)
        var uri: Uri? = null
        MediaScannerConnection.scanFile(ctx, arrayOf(path), null) { _, u ->
            uri = u
            done.countDown()
        }
        done.await(MEDIA_WAIT_MS - 2_000, TimeUnit.MILLISECONDS)
        val found = uri ?: throw IllegalStateException("not_found: галерея не нашла файл $path")
        var duration: Long? = null
        if (isVideo(path)) {
            while (true) {
                duration = videoDuration(ctx, found)
                if (duration != null || System.currentTimeMillis() - start >= MEDIA_WAIT_MS) break
                Thread.sleep(POLL_MS)
            }
        }
        return JSONObject().put("path", path).put("duration_ms", duration ?: JSONObject.NULL)
    }

    /** Убрать из галереи своего пользователя файлы `paths` и/или всё в `DCIM/pynelo/` старше `days` дней. */
    fun userMediaDelete(ctx: Context, user: Int, paths: JSONArray?, days: Int?): JSONObject {
        val own = ownUser()
        if (user != own) needsAdb("убрать файлы из галереи пространства $user", user)
        val files = MediaStore.Files.getContentUri("external")
        var deleted = 0
        try {
            for (i in 0 until (paths?.length() ?: 0)) {
                val p = paths!!.getString(i)
                require(p.startsWith("/storage/emulated/$own/") && !p.contains("..")) { "недопустимый путь на телефоне: $p" }
                deleted += ctx.contentResolver.delete(files, "_data=?", arrayOf(p))
            }
            if (days != null) {
                val before = System.currentTimeMillis() / 1000 - days.toLong() * 86_400
                val where = if (Build.VERSION.SDK_INT >= 29) {
                    "relative_path LIKE 'DCIM/pynelo/%' AND date_added < ?"
                } else {
                    "_data LIKE '%/DCIM/pynelo/%' AND date_added < ?"
                }
                deleted += ctx.contentResolver.delete(files, where, arrayOf(before.toString()))
            }
        } catch (e: SecurityException) {
            throw IllegalStateException("needs_adb: Android не даёт компаньону удалить чужие файлы галереи (${e.message})")
        }
        return JSONObject().put("deleted", deleted)
    }

    private fun isVideo(p: String): Boolean =
        p.substringAfterLast('.', "").lowercase() in setOf("mp4", "mov", "m4v", "3gp", "webm", "mkv")

    /** Длительность видео в галерее, мс; нет права на чтение чужих записей или ещё не посчитана — `null`. */
    private fun videoDuration(ctx: Context, uri: Uri): Long? = try {
        val id = ContentUris.parseId(uri)
        val video = ContentUris.withAppendedId(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, id)
        ctx.contentResolver.query(video, arrayOf(MediaStore.Video.VideoColumns.DURATION), null, null, null)?.use { c ->
            if (c.moveToFirst() && !c.isNull(0)) c.getLong(0).takeIf { it > 0 } else null
        }
    } catch (e: Exception) {
        null
    }
}
