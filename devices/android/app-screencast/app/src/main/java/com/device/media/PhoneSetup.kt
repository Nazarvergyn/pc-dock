package com.device.media

import android.app.AppOpsManager
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.LauncherApps
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Process
import android.provider.Settings
import org.json.JSONArray
import org.json.JSONObject

/**
 * Добавка pynelo (без ADB, чистый USB): настройка телефона без отладки — что из «одного раза» уже сделано
 * (`SelfState`), открыть нужный экран на самом телефоне (`OpenScreen`) и в каких профилях Android стоит приложение
 * (`AppProfiles`: «второе пространство», Dual Messenger, клонирование приложений — другой пользователь Android).
 * PROTOCOL.md §9. Запуск экрана из фона Android может молча не пустить — тогда та же ссылка уведомлением: человек
 * нажимает его на телефоне.
 */
object PhoneSetup {
    private const val CHANNEL = "pynelo_setup"
    private const val NOTE_ID = 7301

    /** `{version_code, version_name, sdk, accessibility, accessibility_running, overlay, usage, notifications}` */
    fun state(ctx: Context): JSONObject {
        val pi = ctx.packageManager.getPackageInfo(ctx.packageName, 0)
        val code = if (Build.VERSION.SDK_INT >= 28) pi.longVersionCode else @Suppress("DEPRECATION") pi.versionCode.toLong()
        val me = ComponentName(ctx, ScreenTreeService::class.java)
        val enabled = (Settings.Secure.getString(ctx.contentResolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES) ?: "")
            .split(':').mapNotNull { ComponentName.unflattenFromString(it) }.any { it == me }
        val ops = ctx.getSystemService(Context.APP_OPS_SERVICE) as AppOpsManager
        @Suppress("DEPRECATION")
        val usage = ops.checkOpNoThrow(AppOpsManager.OPSTR_GET_USAGE_STATS, Process.myUid(), ctx.packageName) == AppOpsManager.MODE_ALLOWED
        val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        return JSONObject()
            .put("version_code", code).put("version_name", pi.versionName).put("sdk", Build.VERSION.SDK_INT)
            .put("accessibility", enabled).put("accessibility_running", ScreenTreeService.instance != null)
            .put("overlay", Settings.canDrawOverlays(ctx)).put("usage", usage)
            .put("notifications", nm.areNotificationsEnabled())
    }

    /** `screen`: accessibility | overlay | usage | url (`url` — https-ссылка) → `{started, notified}` */
    fun open(ctx: Context, screen: String, url: String?): JSONObject {
        val me = ComponentName(ctx, ScreenTreeService::class.java).flattenToString()
        val intents: List<Intent> = when (screen) {
            // Сразу служба pynelo (Android 11+, где система пускает), иначе — список служб с подсветкой нашей
            "accessibility" -> listOf(
                Intent("android.settings.ACCESSIBILITY_DETAILS_SETTINGS").putExtra(Intent.EXTRA_COMPONENT_NAME, me),
                Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).putExtra(":settings:fragment_args_key", me),
            )
            "overlay" -> listOf(
                Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION, Uri.parse("package:${ctx.packageName}")),
                Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION),
            )
            "usage" -> listOf(Intent(Settings.ACTION_USAGE_ACCESS_SETTINGS))
            "url" -> {
                val u = url ?: throw IllegalArgumentException("нет url")
                require(u.startsWith("https://")) { "только https-ссылки" }
                listOf(Intent(Intent.ACTION_VIEW, Uri.parse(u)))
            }
            else -> throw IllegalArgumentException("неизвестный экран $screen")
        }
        var started: Intent? = null
        for (i in intents) {
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            if (i.resolveActivity(ctx.packageManager) == null) continue
            try {
                ctx.startActivity(i)
                started = i
                break
            } catch (e: Exception) {
                // следующий вариант
            }
        }
        val target = started ?: intents.firstOrNull { it.resolveActivity(ctx.packageManager) != null }
            ?: throw IllegalStateException("на телефоне нет экрана $screen")
        return JSONObject().put("started", started != null).put("notified", notify(ctx, target, screen))
    }

    private fun notify(ctx: Context, target: Intent, screen: String): Boolean = try {
        val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (Build.VERSION.SDK_INT >= 26) nm.createNotificationChannel(NotificationChannel(CHANNEL, "pynelo", NotificationManager.IMPORTANCE_HIGH))
        val pi = PendingIntent.getActivity(ctx, screen.hashCode(), target, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val text = when (screen) {
            "accessibility" -> "Нажмите: включить службу pynelo Mobile / Tap to turn on the pynelo Mobile service"
            "overlay" -> "Нажмите: разрешить «Поверх других окон» / Tap to allow «Display over other apps»"
            "usage" -> "Нажмите: «Доступ к истории использования» / Tap for «Usage access»"
            else -> "Нажмите, чтобы открыть ссылку / Tap to open the link"
        }
        val b = if (Build.VERSION.SDK_INT >= 26) android.app.Notification.Builder(ctx, CHANNEL) else @Suppress("DEPRECATION") android.app.Notification.Builder(ctx)
        nm.notify(NOTE_ID, b.setSmallIcon(android.R.drawable.ic_dialog_info).setContentTitle("pynelo")
            .setContentText(text).setStyle(android.app.Notification.BigTextStyle().bigText(text))
            .setContentIntent(pi).setAutoCancel(true).build())
        nm.areNotificationsEnabled()
    } catch (e: Exception) {
        false
    }

    /**
     * В каких пользователях Android (профилях, которые видит этот пользователь) у пакета есть значок запуска:
     * `{users: [0, 999…]}` — 0 — основной; другие — «второе пространство»/клонирование приложений. Отдельный
     * пользователь (Xiaomi «Второе пространство» на части прошивок) отсюда не виден — тогда только `[0]` или `[]`.
     */
    fun profiles(ctx: Context, pkg: String): JSONObject {
        val la = ctx.getSystemService(Context.LAUNCHER_APPS_SERVICE) as LauncherApps
        val users = JSONArray()
        for (h in la.profiles) {
            val has = try {
                la.getActivityList(pkg, h).isNotEmpty()
            } catch (e: Exception) {
                false
            }
            if (has) users.put(h.hashCode())
        }
        val here = try {
            ctx.packageManager.getPackageInfo(pkg, 0)
            true
        } catch (e: PackageManager.NameNotFoundException) {
            false
        }
        return JSONObject().put("package", pkg).put("users", users).put("installed_here", here)
    }
}
