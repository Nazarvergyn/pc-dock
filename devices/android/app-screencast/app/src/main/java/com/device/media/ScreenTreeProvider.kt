package com.device.media

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri
import android.os.Binder
import android.os.Bundle
import android.os.Process
import android.util.Base64

/** Интерфейс к кэшу для ADB shell. Другие приложения не могут читать дерево. */
class ScreenTreeProvider : ContentProvider() {
    override fun onCreate() = true

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        val uid = Binder.getCallingUid()
        if (uid != 2000 && uid != 0 && uid != Process.myUid()) throw SecurityException("только ADB shell")
        require(method == "read") { "неизвестный метод" }
        val args = arg.orEmpty().split(',', limit = 2)
        val snapshot = ScreenTreeCache.read(args[0].toLongOrNull() ?: -1, args.getOrNull(1)?.toLongOrNull() ?: 0)
        return Bundle().apply {
            putBoolean("pcdock_active", snapshot.active)
            putLong("pcdock_capture_us", snapshot.capturedUs)
            putLong("pcdock_revision", snapshot.revision)
            if (snapshot.revision != args[0].toLongOrNull()) {
                snapshot.xml?.let { putString("pcdock_tree", Base64.encodeToString(it.toByteArray(), Base64.NO_WRAP)) }
            }
        }
    }

    override fun query(uri: Uri, projection: Array<out String>?, selection: String?, args: Array<out String>?, order: String?): Cursor? = null
    override fun getType(uri: Uri): String? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, args: Array<out String>?) = 0
    override fun update(uri: Uri, values: ContentValues?, selection: String?, args: Array<out String>?) = 0
}
