package com.uulite.remote

import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.provider.Settings
import android.util.Log

/**
 * Lightweight local logcat logger & Android VPN/proxy detection utility.
 */
object DebugLog {
    fun log(tag: String, msg: String) {
        Log.d("UULite-$tag", msg)
    }

    /** Returns `true` when Android currently routes traffic through an active VPN / TUN proxy (e.g. Clash/Mihomo). */
    fun isVpnActive(ctx: Context): Boolean {
        return try {
            val cm = ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                ?: return false
            val active = cm.activeNetwork
            if (active != null) {
                val caps = cm.getNetworkCapabilities(active)
                if (caps?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true) return true
            }
            @Suppress("DEPRECATION")
            for (n in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(n)
                if (caps?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true) return true
            }
            false
        } catch (_: Throwable) {
            false
        }
    }

    fun openVpnSettings(ctx: Context): Boolean {
        return try {
            val intent = Intent(Settings.ACTION_VPN_SETTINGS).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            ctx.startActivity(intent)
            true
        } catch (_: Throwable) {
            try {
                val fallback = Intent(Settings.ACTION_WIRELESS_SETTINGS).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                ctx.startActivity(fallback)
                true
            } catch (_: Throwable) {
                false
            }
        }
    }
}
