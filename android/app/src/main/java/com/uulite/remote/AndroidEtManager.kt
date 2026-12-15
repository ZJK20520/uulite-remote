package com.uulite.remote

import android.content.Context
import org.json.JSONArray
import java.io.BufferedReader
import java.io.File
import java.io.InputStreamReader
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.net.URI
import java.util.concurrent.TimeUnit

/**
 * Manages the bundled unpacked static `libeasytier_core.so` (`--no-tun --use-smoltcp`) sidecar
 * inside Android's `nativeLibraryDir` (SELinux-permitted executable dir, no root / no VPN needed).
 *
 * Supports:
 *  - Hot network switch restart (`restart()`) with fresh Android native DNS resolution
 *  - Cross-region TCP Relay Safe Mode (`forceRelay = true`: disables UDP hole-punching & listeners
 *    so cross-province ISP UDP QoS blackholes cannot freeze the session)
 *  - Dynamic peer UDP port-forwarding (`127.0.0.1:30000+N`) and live direct IPv6 peer extraction
 */
object AndroidEtManager {
    private const val RPC_PORT = 15891

    private data class Params(
        val selfVip: String,
        val hostname: String,
        val network: String,
        val secret: String,
        val rawEtServer: String,
        val resolvedEtServer: String,
        val quicPort: Int,
        val forceRelay: Boolean,
        val allowRelay: Boolean
    )

    private val lock = Any()
    private var appCtx: Context? = null
    private var proc: Process? = null
    private var currentParams: Params? = null
    private var lastPeerVips: List<String> = emptyList()
    private val forwardedVips = HashSet<String>()
    private var corePath: String = ""
    private var cliPath: String = ""

    @Volatile
    var statusText: String = ""
        private set

    @Volatile
    var lastError: String = ""
        private set

    fun overlayQuicPort(virtualIp: String): Int? {
        val parts = virtualIp.trim().split('.')
        if (parts.size != 4) return null
        val last = parts[3].toIntOrNull() ?: return null
        if (last !in 1..254) return null
        return 30000 + last
    }

    fun overlayQuicAddr(virtualIp: String): String {
        val p = overlayQuicPort(virtualIp) ?: return ""
        return "127.0.0.1:$p"
    }

    fun isRunning(): Boolean = synchronized(lock) {
        val p = proc ?: return false
        try {
            p.exitValue()
            false
        } catch (_: IllegalThreadStateException) {
            true
        }
    }

    fun isForceRelayActive(): Boolean = synchronized(lock) {
        currentParams?.forceRelay == true
    }

    fun isPureP2pMode(): Boolean = synchronized(lock) {
        currentParams?.allowRelay == false
    }

    private fun resolvePeerUris(rawServers: String, ipv4PreferredOnly: Boolean): List<String> {
        val out = mutableListOf<String>()
        for (item in rawServers.split(',').map { it.trim() }.filter { it.isNotEmpty() }) {
            try {
                val uri = URI(item)
                val scheme = uri.scheme?.lowercase().orEmpty()
                val host = uri.host.orEmpty()
                val port = uri.port
                if (scheme.isEmpty() || host.isEmpty() || port <= 0) {
                    out.add(item)
                    continue
                }
                val isLiteralIp = host.all { it.isDigit() || it == '.' } || host.contains(':')
                if (isLiteralIp) {
                    out.add(item)
                    continue
                }
                val addrs = InetAddress.getAllByName(host)
                val v4 = addrs.firstOrNull { it is Inet4Address }?.hostAddress
                val v6 = addrs.firstOrNull { it is Inet6Address }?.hostAddress
                if (v4 != null) out.add("$scheme://$v4:$port")
                if (v6 != null && (!ipv4PreferredOnly || v4 == null)) {
                    out.add("$scheme://[$v6]:$port")
                }
                if (v4 == null && v6 == null) out.add(item)
            } catch (_: Throwable) {
                out.add(item)
            }
        }
        return out.distinct()
    }

    fun ensureStarted(
        context: Context,
        selfVip: String,
        hostname: String,
        etNetwork: String,
        etSecret: String,
        etServer: String,
        quicPort: Int,
        peerVips: List<String>,
        forceRelay: Boolean = false,
        allowRelay: Boolean = true,
        forceRestart: Boolean = false
    ): Boolean {
        if (selfVip.isBlank() || etNetwork.isBlank()) {
            statusText = ""
            return false
        }
        val effForceRelay = allowRelay && forceRelay
        appCtx = context.applicationContext
        val nativeDir = context.applicationInfo.nativeLibraryDir
        val core = File(nativeDir, "libeasytier_core.so")
        val cli = File(nativeDir, "libeasytier_cli.so")
        if (!core.exists()) {
            lastError = "未找到内置 EasyTier 组件"
            statusText = "EasyTier 缺失"
            return false
        }

        // Always re-resolve DNS on fresh start or hot network switch!
        val resolvedPeers = if (etServer.isNotBlank()) resolvePeerUris(etServer, effForceRelay) else emptyList()

        val want = Params(
            selfVip = selfVip.trim(),
            hostname = hostname.trim().ifEmpty { "Android" },
            network = etNetwork.trim(),
            secret = etSecret.trim(),
            rawEtServer = etServer.trim(),
            resolvedEtServer = resolvedPeers.joinToString(","),
            quicPort = quicPort.coerceIn(1, 65535),
            forceRelay = effForceRelay,
            allowRelay = allowRelay
        )

        var needDynamicAdd = false
        synchronized(lock) {
            corePath = core.absolutePath
            cliPath = cli.absolutePath
            lastPeerVips = peerVips.distinct()
            val alive = isRunning()
            if (alive && !forceRestart && currentParams == want) {
                needDynamicAdd = true
            } else {
                stopLocked()
                currentParams = want
                forwardedVips.clear()

                val args = mutableListOf(
                    corePath,
                    "--no-tun",
                    "--use-smoltcp",
                    "--multi-thread", "true",
                    "--multi-thread-count", "4",
                    "--latency-first", "true",
                    "--compression", "none",
                    // Disable birthday-attack symmetric NAT4 UDP flood probing on mobile 5G
                    // (avoids triggering cross-province ISP UDP QoS blackholes while keeping cone/IPv6 P2P).
                    "--disable-sym-hole-punching", "true",
                    "--ipv4", want.selfVip,
                    "--hostname", want.hostname,
                    "--network-name", want.network,
                    "--network-secret", want.secret,
                    "--rpc-portal", "127.0.0.1:$RPC_PORT"
                )
                if (!want.allowRelay) {
                    // Server enforces pure P2P policy: never route video data through the relay server!
                    // Prefer UDP P2P tunnels & disable TCP hole-punching so inner QUIC never suffers
                    // QUIC-over-TCP head-of-line blocking (59ms -> 800ms spikes & bitrate collapse).
                    args.add("--default-protocol"); args.add("udp")
                    args.add("--disable-tcp-hole-punching"); args.add("true")
                    args.add("-l"); args.add("udp://0.0.0.0:11010")
                    args.add("-l"); args.add("udp://[::]:11010")
                    args.add("-l"); args.add("tcp://0.0.0.0:11010")
                    args.add("-l"); args.add("tcp://[::]:11010")
                    args.add("--p2p-only"); args.add("true")
                    args.add("--need-p2p"); args.add("true")
                } else if (want.forceRelay) {
                    // TRUE 100% TCP Relay Safe Mode (cross-region ISP UDP/IPv6 QoS immunity):
                    // Also pass `--disable-ipv6 true` & `--default-protocol tcp` so EasyTier
                    // CANNOT bypass relay to dial remote hosts' public IPv6 `udp6` listeners
                    // even if the remote PC runs an older version with `--need-p2p true`!
                    args.add("--no-listener")
                    args.add("--disable-ipv6"); args.add("true")
                    args.add("--default-protocol"); args.add("tcp")
                    args.add("--disable-p2p"); args.add("true")
                    args.add("--disable-udp-hole-punching"); args.add("true")
                    args.add("--disable-tcp-hole-punching"); args.add("true")
                } else {
                    // Normal P2P mode: prefer UDP P2P over TCP P2P (while keeping relay fallback if server allows).
                    args.add("--default-protocol"); args.add("udp")
                    args.add("--disable-tcp-hole-punching"); args.add("true")
                    args.add("-l"); args.add("udp://0.0.0.0:11010")
                    args.add("-l"); args.add("udp://[::]:11010")
                    args.add("-l"); args.add("tcp://0.0.0.0:11010")
                    args.add("-l"); args.add("tcp://[::]:11010")
                }
                for (srv in resolvedPeers) {
                    args.add("--peers")
                    args.add(srv)
                }
                for (vip in lastPeerVips) {
                    val localP = overlayQuicPort(vip) ?: continue
                    args.add("--port-forward")
                    args.add("udp://127.0.0.1:$localP/$vip:${want.quicPort}")
                    forwardedVips.add(vip)
                }

                try {
                    DebugLog.log("ET", "launch allowRelay=${want.allowRelay} forceRelay=${want.forceRelay}")
                    val pb = ProcessBuilder(args)
                        .directory(context.filesDir)
                        .redirectErrorStream(true)
                    val started = pb.start()
                    proc = started
                    lastError = ""
                    statusText = when {
                        !want.allowRelay -> "纯 P2P 模式就绪"
                        want.forceRelay -> "中继稳连就绪"
                        else -> "EasyTier P2P 就绪"
                    }
                    drainLogsAsync(started)
                } catch (e: Throwable) {
                    lastError = "启动 EasyTier 失败: ${e.message}"
                    statusText = "EasyTier 启动失败"
                    DebugLog.log("ET", "launch failed: ${e.message}")
                    return false
                }
            }
        }

        if (needDynamicAdd) {
            applyNewPeers(peerVips, want.quicPort)
        }
        return true
    }

    /**
     * Cleanly recycles EasyTier sockets & re-resolves DNS after a Wi-Fi <-> 5G hot network switch
     * or when toggling Cross-Region Relay Safe Mode mid-session.
     */
    fun restart(forceRelayOverride: Boolean? = null, allowRelayOverride: Boolean? = null): Boolean {
        val ctx: Context
        val prev: Params
        val vips: List<String>
        synchronized(lock) {
            ctx = appCtx ?: return false
            prev = currentParams ?: return false
            vips = lastPeerVips.toList()
        }
        return ensureStarted(
            context = ctx,
            selfVip = prev.selfVip,
            hostname = prev.hostname,
            etNetwork = prev.network,
            etSecret = prev.secret,
            etServer = prev.rawEtServer,
            quicPort = prev.quicPort,
            peerVips = vips,
            forceRelay = forceRelayOverride ?: prev.forceRelay,
            allowRelay = allowRelayOverride ?: prev.allowRelay,
            forceRestart = true
        )
    }

    private fun drainLogsAsync(p: Process) {
        Thread({
            try {
                BufferedReader(InputStreamReader(p.inputStream)).use { br ->
                    var line: String?
                    while (br.readLine().also { line = it } != null) {
                        val s = line.orEmpty()
                        if (s.contains("ERROR", ignoreCase = true) || s.contains("panic", ignoreCase = true)) {
                            lastError = s.take(160)
                        }
                    }
                }
            } catch (_: Throwable) {
            }
        }, "uulite-et-log").apply { isDaemon = true }.start()
    }

    private fun applyNewPeers(peerVips: List<String>, quicPort: Int) {
        val missing: List<String>
        val cli: String
        synchronized(lock) {
            if (!isRunning() || cliPath.isEmpty()) return
            cli = cliPath
            missing = peerVips.distinct().filter { it.isNotBlank() && !forwardedVips.contains(it) }
        }
        for (vip in missing) {
            val localP = overlayQuicPort(vip) ?: continue
            try {
                val p = ProcessBuilder(
                    cli,
                    "--rpc-portal", "127.0.0.1:$RPC_PORT",
                    "port-forward", "add", "udp",
                    "127.0.0.1:$localP",
                    "$vip:$quicPort"
                ).redirectErrorStream(true).start()
                val done = p.waitFor(2500, TimeUnit.MILLISECONDS)
                if (done && p.exitValue() == 0) {
                    synchronized(lock) { forwardedVips.add(vip) }
                } else if (!done) {
                    try { p.destroyForcibly() } catch (_: Throwable) {}
                }
            } catch (_: Throwable) {
            }
        }
    }

    /**
     * Polls `easytier-cli` until the target virtual IP appears in the live EasyTier mesh peer table
     * (meaning the relay/P2P control plane is up and UDP port-forwarding is ready to dial),
     * instead of relying on a blind fixed sleep that often times out on cold 5G starts.
     */
    fun waitUntilReady(peerVirtualIp: String, timeoutMs: Long = 2800L): Boolean {
        val wantOctet = peerVirtualIp.trim().split('.').getOrNull(3)?.toIntOrNull()
        val deadline = System.currentTimeMillis() + timeoutMs.coerceIn(500L, 10000L)
        while (System.currentTimeMillis() < deadline) {
            val cli = synchronized(lock) {
                if (!isRunning()) return false
                cliPath
            }
            if (cli.isNotEmpty() && wantOctet != null) {
                try {
                    val p = ProcessBuilder(cli, "-p", "127.0.0.1:$RPC_PORT", "-v", "peer")
                        .redirectErrorStream(false)
                        .start()
                    val text = p.inputStream.bufferedReader().readText()
                    val ok = p.waitFor(700, TimeUnit.MILLISECONDS)
                    if (!ok) {
                        try { p.destroyForcibly() } catch (_: Throwable) {}
                    } else if (hasPeerOctetInCliJson(text, wantOctet)) {
                        return true
                    }
                } catch (_: Throwable) {
                }
            }
            try { Thread.sleep(120) } catch (_: InterruptedException) { return false }
        }
        return isRunning()
    }

    private fun hasPeerOctetInCliJson(json: String, wantOctet: Int): Boolean {
        val arr = try { JSONArray(json) } catch (_: Throwable) { return false }
        for (i in 0 until arr.length()) {
            val entry = arr.optJSONObject(i) ?: continue
            val addrLong = entry.optJSONObject("route")
                ?.optJSONObject("ipv4_addr")
                ?.optJSONObject("address")
                ?.optLong("addr", -1L) ?: -1L
            if (addrLong >= 0 && (addrLong.toInt() and 0xFF) == wantOctet) {
                return true
            }
        }
        return false
    }

    fun lookupPeerDirectIpv6(virtualIp: String, quicPort: Int): String {
        val wantOctet = virtualIp.trim().split('.').getOrNull(3)?.toIntOrNull() ?: return ""
        val cli = synchronized(lock) {
            if (!isRunning() || cliPath.isEmpty() || currentParams?.forceRelay == true) return ""
            cliPath
        }
        return try {
            val p = ProcessBuilder(cli, "-p", "127.0.0.1:$RPC_PORT", "-v", "peer")
                .redirectErrorStream(false)
                .start()
            val text = p.inputStream.bufferedReader().readText()
            p.waitFor(2000, TimeUnit.MILLISECONDS)
            parseDirectIpv6FromCliJson(text, wantOctet, quicPort)
        } catch (_: Throwable) {
            ""
        }
    }

    private fun parseDirectIpv6FromCliJson(json: String, wantOctet: Int, quicPort: Int): String {
        val arr = try { JSONArray(json) } catch (_: Throwable) { return "" }
        for (i in 0 until arr.length()) {
            val entry = arr.optJSONObject(i) ?: continue
            val addrLong = entry.optJSONObject("route")
                ?.optJSONObject("ipv4_addr")
                ?.optJSONObject("address")
                ?.optLong("addr", -1L) ?: -1L
            if (addrLong < 0 || (addrLong.toInt() and 0xFF) != wantOctet) continue
            val conns = entry.optJSONObject("peer")?.optJSONArray("conns") ?: continue
            for (j in 0 until conns.length()) {
                val c = conns.optJSONObject(j) ?: continue
                if (c.optBoolean("is_closed", false)) continue
                val url = c.optJSONObject("tunnel")?.optJSONObject("remote_addr")?.optString("url").orEmpty()
                val startIdx = when {
                    url.startsWith("udp://[") -> 7
                    url.startsWith("tcp://[") -> 7
                    else -> continue
                }
                val endIdx = url.indexOf("]:")
                if (endIdx <= startIdx) continue
                val v6 = url.substring(startIdx, endIdx)
                val first = v6.firstOrNull()?.lowercaseChar() ?: continue
                if (first == '2' || first == '3') {
                    return "[$v6]:$quicPort"
                }
            }
        }
        return ""
    }

    fun stop() {
        synchronized(lock) {
            stopLocked()
            currentParams = null
            forwardedVips.clear()
            statusText = ""
        }
    }

    private fun stopLocked() {
        proc?.let {
            try { it.destroy() } catch (_: Throwable) {}
            try { it.destroyForcibly() } catch (_: Throwable) {}
        }
        proc = null
    }
}
