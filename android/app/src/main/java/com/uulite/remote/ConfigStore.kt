package com.uulite.remote

import android.content.Context
import android.os.Build
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

data class PeerItem(
    val id: String,
    val code: String,
    val name: String,
    val lanAddr: String,
    val ipv6Addr: String,
    val quicAddr: String,
    val virtualIp: String,
    val online: Boolean,
    val source: String,
    val alias: String = "",
    val macAddr: String = "",
    val osVersion: String = "",
    val cpuCores: Int = 0,
    val resolution: String = "",
    val refreshHz: Int = 0,
    val encoders: String = "",
    val displayCount: Int = 1,
    val rttMs: Int = -1,
    val lanDiscovered: Boolean = false,
    val activeLink: String = ""
) {
    fun displayName(): String = alias.ifBlank { name.ifBlank { id } }

    fun primaryAndFallback(forceRelay: Boolean = false, allowPrivateLan: Boolean = true): Pair<String, String> {
        val overlay = AndroidEtManager.overlayQuicAddr(virtualIp)
        val usableLan = if (lanAddr.isNotEmpty() && (allowPrivateLan || !isPrivateLanHost(lanAddr))) lanAddr else ""
        val raw = if (forceRelay) {
            // Cross-region Relay Safe Mode: skip flaky cross-province IPv6 UDP, keep reachable LAN & EasyTier TCP relay
            listOf(usableLan, overlay, quicAddr)
        } else {
            listOf(usableLan, ipv6Addr, quicAddr, overlay)
        }
        val candidates = raw
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .distinct()
        return when (candidates.size) {
            0 -> "" to ""
            1 -> candidates[0] to ""
            else -> candidates[0] to candidates.drop(1).joinToString(",")
        }
    }

    private fun isPrivateLanHost(addr: String): Boolean {
        val host = addr.substringBefore(':').trim()
        if (host.startsWith("192.168.") || host.startsWith("10.")) return true
        if (host.startsWith("172.")) {
            val second = host.split('.').getOrNull(1)?.toIntOrNull() ?: return false
            return second in 16..31
        }
        return false
    }

    fun toCacheJson(): JSONObject = JSONObject().apply {
        put("id", id)
        put("code", code)
        put("name", name)
        put("lan_addr", lanAddr)
        put("ipv6_addr", ipv6Addr)
        put("quic_addr", quicAddr)
        put("virtual_ip", virtualIp)
        put("source", source)
        put("mac_addr", macAddr)
        put("os_version", osVersion)
        put("cpu_cores", cpuCores)
        put("resolution", resolution)
        put("refresh_hz", refreshHz)
        put("encoders", encoders)
        put("display_count", displayCount)
    }

    companion object {
        fun fromCacheJson(o: JSONObject, alias: String): PeerItem = PeerItem(
            id = o.optString("id"),
            code = o.optString("code"),
            name = o.optString("name").ifEmpty { o.optString("id") },
            lanAddr = o.optString("lan_addr"),
            ipv6Addr = o.optString("ipv6_addr"),
            quicAddr = o.optString("quic_addr"),
            virtualIp = o.optString("virtual_ip"),
            online = false,
            source = o.optString("source"),
            alias = alias,
            macAddr = o.optString("mac_addr"),
            osVersion = o.optString("os_version"),
            cpuCores = o.optInt("cpu_cores", 0),
            resolution = o.optString("resolution"),
            refreshHz = o.optInt("refresh_hz", 0),
            encoders = o.optString("encoders"),
            displayCount = o.optInt("display_count", 1)
        )
    }
}

data class QuickPreset(
    val id: String,
    val title: String,
    val subtitle: String,
    val fps: Int,
    val kbps: Int,
    val viewOnly: Boolean
)

class ConfigStore(context: Context) {
    private val sp = context.getSharedPreferences("uulite_android_cfg", Context.MODE_PRIVATE)

    var serverUrl: String
        get() = sp.getString("server_url", "") ?: ""
        set(v) = sp.edit().putString("server_url", v.trim().trimEnd('/')).apply()

    var room: String
        get() = sp.getString("room", "local") ?: "local"
        set(v) = sp.edit().putString("room", v.trim().ifEmpty { "local" }).apply()

    var secret: String
        get() = sp.getString("secret", "") ?: ""
        set(v) = sp.edit().putString("secret", v.trim()).apply()

    var quicPort: Int
        get() = sp.getInt("quic_port", 48200).coerceIn(1, 65535)
        set(v) = sp.edit().putInt("quic_port", v.coerceIn(1, 65535)).apply()

    var directAddr: String
        get() = sp.getString("direct_addr", "") ?: ""
        set(v) = sp.edit().putString("direct_addr", v.trim()).apply()

    var accessPin: String
        get() = sp.getString("access_pin", "") ?: ""
        set(v) = sp.edit().putString("access_pin", v.trim()).apply()

    var fps: Int
        get() = sp.getInt("fps", 60).coerceIn(30, 144)
        set(v) = sp.edit().putInt("fps", v.coerceIn(30, 144)).apply()

    var kbps: Int
        get() = sp.getInt("kbps", 8000).coerceIn(4000, 40000)
        set(v) = sp.edit().putInt("kbps", v.coerceIn(4000, 40000)).apply()

    var preferHevc: Boolean
        get() = sp.getBoolean("prefer_hevc", true)
        set(v) = sp.edit().putBoolean("prefer_hevc", v).apply()

    var trackpadMode: Boolean
        get() = sp.getBoolean("trackpad_mode", true)
        set(v) = sp.edit().putBoolean("trackpad_mode", v).apply()

    var showMouseButtons: Boolean
        get() = sp.getBoolean("show_mouse_buttons", true)
        set(v) = sp.edit().putBoolean("show_mouse_buttons", v).apply()

    var syncClipboard: Boolean
        get() = sp.getBoolean("sync_clipboard", true)
        set(v) = sp.edit().putBoolean("sync_clipboard", v).apply()

    var lockOnExit: Boolean
        get() = sp.getBoolean("lock_on_exit", false)
        set(v) = sp.edit().putBoolean("lock_on_exit", v).apply()

    var avoidCutout: Boolean
        get() = sp.getBoolean("avoid_cutout", true)
        set(v) = sp.edit().putBoolean("avoid_cutout", v).apply()

    var autoHideSideBar: Boolean
        get() = sp.getBoolean("auto_hide_sidebar", false)
        set(v) = sp.edit().putBoolean("auto_hide_sidebar", v).apply()

    /** Cross-region ISP UDP QoS safe mode: forces EasyTier TCP relay & skips cross-province IPv6 UDP. */
    var forceRelayMode: Boolean
        get() = sp.getBoolean("force_relay_mode", false)
        set(v) = sp.edit().putBoolean("force_relay_mode", v).apply()

    /** Server-advertised relay policy (`false` = pure P2P only, server disallows relay fallback). */
    var serverAllowRelay: Boolean
        get() = sp.getBoolean("server_allow_relay", true)
        set(v) = sp.edit().putBoolean("server_allow_relay", v).apply()

    /** Cached EasyTier bootstrap params so tapping a cached peer on cold launch starts ET immediately. */
    var lastSelfVip: String
        get() = sp.getString("last_self_vip", "") ?: ""
        set(v) = sp.edit().putString("last_self_vip", v.trim()).apply()

    var lastEtServer: String
        get() = sp.getString("last_et_server", "") ?: ""
        set(v) = sp.edit().putString("last_et_server", v.trim()).apply()

    var lastEtNetwork: String
        get() = sp.getString("last_et_network", "") ?: ""
        set(v) = sp.edit().putString("last_et_network", v.trim()).apply()

    var lastEtSecret: String
        get() = sp.getString("last_et_secret", "") ?: ""
        set(v) = sp.edit().putString("last_et_secret", v.trim()).apply()

    /** Display language: `"zh"` (简体中文) or `"en"` (English). */
    var language: String
        get() = sp.getString("app_lang", "zh") ?: "zh"
        set(v) = sp.edit().putString("app_lang", if (v == "en") "en" else "zh").apply()

    fun isEn(): Boolean = language == "en"
    fun t(zh: String, en: String): String = if (language == "en") en else zh

    fun isPeerForceRelay(peerId: String): Boolean {
        if (peerId.isBlank()) return false
        return sp.getBoolean("peer_force_relay_v3_$peerId", false)
    }

    fun setPeerForceRelay(peerId: String, enabled: Boolean) {
        if (peerId.isBlank()) return
        sp.edit().putBoolean("peer_force_relay_v3_$peerId", enabled).apply()
    }

    /** "solid" (UU airy light), "wallpaper" (normal wallpaper), "liquid" (Liquid Glass) */
    var wallpaperStyle: String
        get() = sp.getString("wp_style", "solid") ?: "solid"
        set(v) = sp.edit().putString("wp_style", v).apply()

    var wallpaperPreset: String
        get() = sp.getString("wp_preset", "aurora") ?: "aurora"
        set(v) = sp.edit().putString("wp_preset", v).apply()

    var customWallpaperPath: String
        get() = sp.getString("wp_custom_path", "") ?: ""
        set(v) = sp.edit().putString("wp_custom_path", v).apply()

    var glassAlpha: Int
        get() = sp.getInt("glass_alpha", 205).coerceIn(120, 248)
        set(v) = sp.edit().putInt("glass_alpha", v.coerceIn(120, 248)).apply()

    fun getAlias(peerId: String): String = sp.getString("alias_$peerId", "") ?: ""
    fun setAlias(peerId: String, alias: String) {
        sp.edit().putString("alias_$peerId", alias.trim()).apply()
    }

    fun getHiddenPeerIds(): MutableSet<String> =
        (sp.getStringSet("hidden_peers", emptySet()) ?: emptySet()).toMutableSet()

    fun hidePeer(peerId: String) {
        val set = getHiddenPeerIds()
        set.add(peerId)
        sp.edit().putStringSet("hidden_peers", set).apply()
        val cached = loadCachedPeers().filterNot { it.id == peerId }
        saveCachedPeers(cached)
    }

    fun unhidePeer(peerId: String) {
        val set = getHiddenPeerIds()
        if (set.remove(peerId)) {
            sp.edit().putStringSet("hidden_peers", set).apply()
        }
    }

    fun loadCachedPeers(): List<PeerItem> {
        val raw = sp.getString("cached_peers_v2", "[]") ?: "[]"
        val out = mutableListOf<PeerItem>()
        try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val o = arr.getJSONObject(i)
                val id = o.optString("id")
                if (id.isNotEmpty()) out.add(PeerItem.fromCacheJson(o, getAlias(id)))
            }
        } catch (_: Throwable) {
        }
        return out
    }

    fun saveCachedPeers(list: List<PeerItem>) {
        val arr = JSONArray()
        for (p in list.take(40)) {
            arr.put(p.toCacheJson())
        }
        sp.edit().putString("cached_peers_v2", arr.toString()).apply()
    }

    fun loadQuickPresets(peerId: String): MutableList<QuickPreset> {
        val raw = sp.getString("qlaunch_$peerId", "") ?: ""
        val out = mutableListOf<QuickPreset>()
        if (raw.isBlank()) return out
        try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val o = arr.getJSONObject(i)
                out.add(
                    QuickPreset(
                        id = o.optString("id"),
                        title = o.optString("title"),
                        subtitle = o.optString("subtitle"),
                        fps = o.optInt("fps", 60),
                        kbps = o.optInt("kbps", 12000),
                        viewOnly = o.optBoolean("view_only", false)
                    )
                )
            }
        } catch (_: Throwable) {
        }
        return out
    }

    fun saveQuickPresets(peerId: String, items: List<QuickPreset>) {
        val arr = JSONArray()
        for (it in items) {
            arr.put(JSONObject().apply {
                put("id", it.id)
                put("title", it.title)
                put("subtitle", it.subtitle)
                put("fps", it.fps)
                put("kbps", it.kbps)
                put("view_only", it.viewOnly)
            })
        }
        sp.edit().putString("qlaunch_$peerId", arr.toString()).apply()
    }

    fun loadRecentDirect(): List<String> {
        val raw = sp.getString("recent_direct", "[]") ?: "[]"
        val out = mutableListOf<String>()
        try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val s = arr.optString(i).trim()
                if (s.isNotEmpty()) out.add(s)
            }
        } catch (_: Throwable) {
        }
        return out
    }

    fun recordRecentDirect(addr: String) {
        val clean = addr.trim()
        if (clean.isEmpty()) return
        val next = (listOf(clean) + loadRecentDirect().filterNot { it == clean }).take(6)
        val arr = JSONArray()
        next.forEach { arr.put(it) }
        sp.edit().putString("recent_direct", arr.toString()).apply()
    }

    fun deviceId(): String {
        val existing = sp.getString("device_id", "") ?: ""
        if (existing.isNotEmpty()) return existing
        val fresh = UUID.randomUUID().toString().replace("-", "").take(16)
        sp.edit().putString("device_id", fresh).apply()
        return fresh
    }

    fun deviceName(): String {
        val m = Build.MODEL?.trim().orEmpty()
        return if (m.isNotEmpty()) m else "Android 手机"
    }
}
