package com.device.server

import android.annotation.SuppressLint
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import org.json.JSONObject
import android.os.Build
import android.os.Looper
import android.os.SystemClock
import android.telephony.SubscriptionManager
import android.telephony.TelephonyManager

/** Команда app_process для чтения и изменения состояния конкретной подписки. */
object MobileData {
    @JvmStatic
    @Suppress("DEPRECATION")
    @SuppressLint("MissingPermission") // Запускается с полномочиями ADB shell.
    fun main(args: Array<String>) {
        try {
            Looper.prepareMainLooper()
            if (args.size in 2..3 && args[0] == "network") {
                val subscription = args[1].toInt()
                require(subscription >= 0 && subscription != Int.MAX_VALUE)
                println("pcdock-mobile-network ${network(Hidden.context(), subscription, args.getOrNull(2))}")
                return
            }
            val requested = when {
                args.size == 1 && args[0] == "get" -> null
                args.size == 3 && args[0] == "set" && args[2] in setOf("0", "1") -> args[2] == "1"
                else -> error("usage: MobileData get | set <subscription> <0|1>")
            }
            val id = if (requested == null) SubscriptionManager.getDefaultDataSubscriptionId() else args[1].toInt()
            require(id >= 0 && id != Int.MAX_VALUE) { "invalid subscription" }
            val context = Hidden.context()
            val subscriptions = context.getSystemService(SubscriptionManager::class.java)
            check(subscriptions?.getActiveSubscriptionInfo(id) != null) { "subscription $id is inactive" }
            val telephony = checkNotNull(context.getSystemService(TelephonyManager::class.java))
                .createForSubscriptionId(id)
            if (requested != null) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    telephony.setDataEnabledForReason(TelephonyManager.DATA_ENABLED_REASON_USER, requested)
                } else {
                    telephony.setDataEnabled(requested)
                }
                val end = SystemClock.elapsedRealtime() + 2000
                while (telephony.isDataEnabled != requested && SystemClock.elapsedRealtime() < end) {
                    SystemClock.sleep(50)
                }
                check(telephony.isDataEnabled == requested) { "could not change mobile data for subscription $id" }
            }
            println("pcdock-mobile-data $id ${if (telephony.isDataEnabled) 1 else 0}")
        } catch (error: Exception) {
            System.err.println(error.message ?: error.javaClass.simpleName)
            kotlin.system.exitProcess(1)
        }
    }

    @Suppress("DEPRECATION")
    @SuppressLint("MissingPermission")
    private fun network(context: Context, subscription: Int, url: String?): JSONObject {
        val connectivity = checkNotNull(context.getSystemService(ConnectivityManager::class.java))
        val cellular = connectivity.allNetworks.filter { network ->
            val caps = connectivity.getNetworkCapabilities(network) ?: return@filter false
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) &&
                (Build.VERSION.SDK_INT < Build.VERSION_CODES.S || subscription in caps.subscriptionIds)
        }.singleOrNull() ?: return JSONObject().put("online", false)
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S &&
            SubscriptionManager.getDefaultDataSubscriptionId() != subscription
        ) return JSONObject().put("online", false)
        val properties = connectivity.getLinkProperties(cellular)
        val addresses = properties?.linkAddresses.orEmpty().map { it.address }
        val address = addresses.firstOrNull { it is java.net.Inet4Address }
            ?: addresses.firstOrNull { !it.isLinkLocalAddress }
        val result = JSONObject().put("online", true)
            .put("local_ip", address?.hostAddress).put("interface", properties?.interfaceName)
        if (url != null) {
            val connection = cellular.openConnection(java.net.URL(url)) as java.net.HttpURLConnection
            try {
                connection.connectTimeout = 5000
                connection.readTimeout = 5000
                val ip = connection.inputStream.bufferedReader().use {
                    val data = CharArray(129)
                    var size = 0
                    while (size < data.size) {
                        val count = it.read(data, size, data.size - size)
                        if (count < 0) break
                        size += count
                    }
                    require(size <= 128) { "слишком длинный ответ сервиса IP" }
                    String(data, 0, size).trim()
                }
                result.put("public_ip", ip)
            } finally {
                connection.disconnect()
            }
        }
        return result
    }

}
