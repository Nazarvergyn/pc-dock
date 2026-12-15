package com.device.media

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import org.json.JSONObject

/**
 * Добавка pynelo (без ADB, чистый USB): доступ приложения к фото и видео (PROTOCOL.md §9, `AppPermState`) и экран его
 * настроек (`OpenAppSettings`), чтобы хост через службу спецвозможностей нажал «Разрешения → Фото и видео → Разрешить
 * все». Выдать разрешение другому приложению обычное приложение не может (нужен GRANT_RUNTIME_PERMISSIONS) — только
 * открыть экран. Видно только основному пользователю телефона (второе пространство — другой user, ему нужен ADB).
 */
object MediaAccess {
    private val PERMS = mapOf(
        "images" to "android.permission.READ_MEDIA_IMAGES",
        "video" to "android.permission.READ_MEDIA_VIDEO",
        "selected" to "android.permission.READ_MEDIA_VISUAL_USER_SELECTED",
        "legacy" to "android.permission.READ_EXTERNAL_STORAGE",
    )

    /**
     * `{package, installed, sdk, images, video, selected, legacy}`: true — выдано, false — запрошено и не выдано,
     * null — приложение это разрешение не запрашивает (или его нет в этой версии Android).
     */
    fun state(ctx: Context, pkg: String): JSONObject {
        val pm = ctx.packageManager
        val o = JSONObject().put("package", pkg).put("sdk", Build.VERSION.SDK_INT)
        val requested = try {
            @Suppress("DEPRECATION")
            pm.getPackageInfo(pkg, PackageManager.GET_PERMISSIONS).requestedPermissions?.toSet() ?: emptySet()
        } catch (e: PackageManager.NameNotFoundException) {
            return o.put("installed", false)
        }
        o.put("installed", true)
        for ((key, perm) in PERMS) {
            o.put(key, if (perm in requested) pm.checkPermission(perm, pkg) == PackageManager.PERMISSION_GRANTED else JSONObject.NULL)
        }
        return o
    }

    /** Экран «О приложении» для `pkg` (из фона — как LaunchApp: нужно право «Поверх других окон»). */
    fun openSettings(ctx: Context, pkg: String): JSONObject {
        try {
            ctx.packageManager.getPackageInfo(pkg, 0)
        } catch (e: PackageManager.NameNotFoundException) {
            throw IllegalArgumentException("нет приложения $pkg")
        }
        val i = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$pkg"))
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TASK or Intent.FLAG_ACTIVITY_NO_HISTORY)
        ctx.startActivity(i)
        return JSONObject().put("package", pkg)
    }
}
