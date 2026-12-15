package com.uulite.remote

import android.app.AlertDialog
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.BitmapDrawable
import android.graphics.drawable.GradientDrawable
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.DrawableRes
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

class MainActivity : AppCompatActivity() {

    companion object {
        // Process-level cache prevents the "all devices flash offline" glitch when returning from ViewerActivity.
        private val sessionPeers = mutableListOf<PeerItem>()
        private val wallpaperCache = ConcurrentHashMap<String, Bitmap>()
        @Volatile
        private var hasCompletedFirstScan = false
        @Volatile
        private var lastScanElapsedMs = 0L
    }

    private enum class MainTab { DEVICES, ASSIST, PROFILE }
    private enum class Screen { ROOT, DEVICE_HOME, DEVICE_INFO, MORE_TOOLS }
    private enum class AnimDir { NONE, PUSH, POP, TAB }

    private lateinit var cfg: ConfigStore
    private val ioExec = Executors.newFixedThreadPool(3)
    private val uiHandler = Handler(Looper.getMainLooper())

    private lateinit var rootFrame: FrameLayout
    private lateinit var bgView: ImageView
    private lateinit var bgScrim: View
    private lateinit var mainCol: LinearLayout
    private lateinit var contentHost: FrameLayout
    private lateinit var bottomBar: LinearLayout
    private lateinit var popupLayer: FrameLayout

    private var activeTab = MainTab.DEVICES
    private var activeScreen = Screen.ROOT
    private var selectedPeerId: String = ""
    private var onlineExpanded = true
    private var offlineExpanded = true
    private var filterOnlineOnly = false
    private var vpnBannerDismissed = false
    private var statusNote = ""
    private var statusInsetTop = 0
    private var navInsetBottom = 0

    private fun tr(zh: String, en: String): String = cfg.t(zh, en)

    private val peers = mutableListOf<PeerItem>()
    private val fetchingWallpapers = ConcurrentHashMap.newKeySet<String>()
    private val fetchingInfos = ConcurrentHashMap.newKeySet<String>()
    private val refreshInFlight = AtomicBoolean(false)
    private val queuedForceRestart = AtomicBoolean(false)

    // Hot network switch watcher (Wi-Fi <-> 5G genuine network handoff only)
    private var connectivityMgr: ConnectivityManager? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null
    private var lastNetworkHandle: Long = 0L
    private var pendingNetSwitchRunnable: Runnable? = null

    private val pickWallpaperLauncher = registerForActivityResult(
        ActivityResultContracts.GetContent()
    ) { uri: Uri? ->
        if (uri != null) {
            ioExec.execute {
                try {
                    val outFile = File(filesDir, "custom_wallpaper.img")
                    contentResolver.openInputStream(uri)?.use { inp ->
                        FileOutputStream(outFile).use { out -> inp.copyTo(out) }
                    }
                    cfg.customWallpaperPath = outFile.absolutePath
                    if (cfg.wallpaperStyle == "solid") cfg.wallpaperStyle = "liquid"
                    runOnUiThread {
                        applyBackground()
                        renderCurrentScreen()
                        toast("已应用相册壁纸")
                    }
                } catch (e: Throwable) {
                    runOnUiThread { toast("读取壁纸失败: ${e.message}") }
                }
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        cfg = ConfigStore(this)

        // Restore live in-memory peer state immediately (eliminates returning-from-viewer offline flash)
        statusNote = tr("正在同步设备状态...", "Syncing device status...")
        if (sessionPeers.isNotEmpty()) {
            peers.addAll(sessionPeers.map { it.copy(alias = cfg.getAlias(it.id)) })
            statusNote = if (AndroidEtManager.statusText.isNotEmpty()) AndroidEtManager.statusText else tr("已同步", "Synced")
        } else {
            val cached = cfg.loadCachedPeers().filterNot { cfg.getHiddenPeerIds().contains(it.id) }
            peers.addAll(cached)
        }
        loadCachedWallpapersFromDisk()

        buildShell()
        applyBackground()
        renderCurrentScreen()
        registerHotNetworkWatcher()
        refreshPeers(forceRestartEt = false)

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (popupLayer.visibility == View.VISIBLE) {
                    dismissPopup()
                    return
                }
                when (activeScreen) {
                    Screen.DEVICE_INFO, Screen.MORE_TOOLS -> {
                        activeScreen = Screen.DEVICE_HOME
                        renderCurrentScreen(AnimDir.POP)
                    }
                    Screen.DEVICE_HOME -> {
                        activeScreen = Screen.ROOT
                        renderCurrentScreen(AnimDir.POP)
                    }
                    Screen.ROOT -> {
                        if (activeTab != MainTab.DEVICES) {
                            activeTab = MainTab.DEVICES
                            renderCurrentScreen(AnimDir.TAB)
                        } else {
                            isEnabled = false
                            onBackPressedDispatcher.onBackPressed()
                        }
                    }
                }
            }
        })
    }

    override fun onResume() {
        super.onResume()
        // Re-check VPN state & refresh UI if user returned from VPN settings
        if (activeScreen == Screen.ROOT && activeTab == MainTab.DEVICES) {
            renderCurrentScreen()
        }
        // Quietly refresh only if stale (>20s) without clearing current online state
        val age = SystemClock.elapsedRealtime() - lastScanElapsedMs
        if (hasCompletedFirstScan && age > 20_000L) {
            refreshPeers(forceRestartEt = false)
        }
    }

    override fun onDestroy() {
        unregisterHotNetworkWatcher()
        super.onDestroy()
    }

    private fun registerHotNetworkWatcher() {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        connectivityMgr = cm
        // Seed with current active network BEFORE registering so initial callback never triggers restart!
        lastNetworkHandle = cm.activeNetwork?.networkHandle ?: 0L
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val h = network.networkHandle
                if (lastNetworkHandle == 0L) {
                    lastNetworkHandle = h
                    return
                }
                if (h == lastNetworkHandle) return
                lastNetworkHandle = h
                onNetworkHandover()
            }

            override fun onLost(network: Network) {
                if (network.networkHandle == lastNetworkHandle) {
                    uiHandler.post {
                        statusNote = "网络切换中..."
                    }
                }
            }
        }
        netCallback = cb
        try {
            cm.registerDefaultNetworkCallback(cb)
        } catch (_: Throwable) {
        }
    }

    private fun unregisterHotNetworkWatcher() {
        pendingNetSwitchRunnable?.let { uiHandler.removeCallbacks(it) }
        pendingNetSwitchRunnable = null
        val cm = connectivityMgr
        val cb = netCallback
        if (cm != null && cb != null) {
            try { cm.unregisterNetworkCallback(cb) } catch (_: Throwable) {}
        }
        netCallback = null
    }

    private fun onNetworkHandover() {
        pendingNetSwitchRunnable?.let { uiHandler.removeCallbacks(it) }
        try { NativeBridge.nativeClearRouteCache() } catch (_: Throwable) {}
        val task = Runnable {
            toast("检测到网络切换，正在重建连接并刷新...")
            refreshPeers(forceRestartEt = true)
        }
        pendingNetSwitchRunnable = task
        uiHandler.postDelayed(task, 500L)
    }

    private fun dp(v: Int): Int = UiKit.dp(this, v)

    private fun isOnWifiOrEthernet(): Boolean {
        val cm = connectivityMgr ?: (getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager)
            ?: return false
        val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return false
        return caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
    }

    private fun currentPeer(): PeerItem? = peers.find { it.id == selectedPeerId }

    private fun buildShell() {
        rootFrame = FrameLayout(this).apply {
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
            setBackgroundColor(UiKit.BG_LIGHT)
        }

        bgView = ImageView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            scaleType = ImageView.ScaleType.CENTER_CROP
        }
        rootFrame.addView(bgView)

        bgScrim = View(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        }
        rootFrame.addView(bgScrim)

        mainCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        }

        contentHost = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f
            )
        }
        mainCol.addView(contentHost)

        bottomBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            elevation = dp(8).toFloat()
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }
        mainCol.addView(bottomBar)
        rootFrame.addView(mainCol)

        popupLayer = FrameLayout(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            visibility = View.GONE
            isClickable = true
            setOnClickListener { dismissPopup() }
        }
        rootFrame.addView(popupLayer)

        ViewCompat.setOnApplyWindowInsetsListener(rootFrame) { _, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            statusInsetTop = bars.top
            navInsetBottom = bars.bottom
            mainCol.setPadding(0, statusInsetTop, 0, 0)
            updateBottomBarInsets()
            insets
        }

        setContentView(rootFrame)
    }

    private fun updateBottomBarInsets() {
        bottomBar.setPadding(dp(8), dp(9), dp(8), dp(9) + navInsetBottom)
    }

    private fun dismissPopup() {
        popupLayer.removeAllViews()
        popupLayer.visibility = View.GONE
    }

    private fun applyBackground() {
        val style = cfg.wallpaperStyle
        if (style == "solid") {
            bgView.setImageDrawable(null)
            bgScrim.visibility = View.GONE
            rootFrame.setBackgroundColor(UiKit.BG_LIGHT)
            bottomBar.setBackgroundColor(Color.WHITE)
            return
        }
        bgScrim.visibility = View.VISIBLE
        bgScrim.setBackgroundColor(
            if (style == "liquid") Color.argb(62, 248, 250, 255) else Color.argb(92, 244, 246, 250)
        )
        bottomBar.setBackgroundColor(
            if (style == "liquid") Color.argb(215, 255, 255, 255) else Color.argb(242, 255, 255, 255)
        )
        val customPath = cfg.customWallpaperPath
        if (customPath.isNotEmpty() && File(customPath).exists()) {
            val bmp = BitmapFactory.decodeFile(customPath)
            if (bmp != null) {
                bgView.setImageDrawable(BitmapDrawable(resources, bmp))
                return
            }
        }
        bgView.setImageDrawable(UiKit.presetWallpaperDrawable(cfg.wallpaperPreset))
    }

    private fun renderCurrentScreen(anim: AnimDir = AnimDir.NONE) {
        dismissPopup()
        contentHost.removeAllViews()
        bottomBar.visibility = if (activeScreen == Screen.ROOT) View.VISIBLE else View.GONE
        val nextView: View
        if (activeScreen == Screen.ROOT) {
            renderBottomNav()
            nextView = when (activeTab) {
                MainTab.DEVICES -> buildDevicesTabView()
                MainTab.ASSIST -> buildAssistTabView()
                MainTab.PROFILE -> buildProfileTabView()
            }
        } else {
            val peer = currentPeer()
            if (peer == null) {
                activeScreen = Screen.ROOT
                renderCurrentScreen(AnimDir.POP)
                return
            }
            nextView = when (activeScreen) {
                Screen.DEVICE_HOME -> buildDeviceHomeView(peer)
                Screen.DEVICE_INFO -> buildDeviceInfoView(peer)
                Screen.MORE_TOOLS -> buildMoreToolsView(peer)
                Screen.ROOT -> buildDevicesTabView()
            }
        }
        contentHost.addView(nextView)
        when (anim) {
            AnimDir.PUSH -> {
                nextView.alpha = 0f
                nextView.translationX = dp(46).toFloat()
                nextView.animate().alpha(1f).translationX(0f).setDuration(240L)
                    .setInterpolator(UiKit.EASE_OUT).start()
            }
            AnimDir.POP -> {
                nextView.alpha = 0f
                nextView.translationX = -dp(36).toFloat()
                nextView.animate().alpha(1f).translationX(0f).setDuration(210L)
                    .setInterpolator(UiKit.EASE_OUT).start()
            }
            AnimDir.TAB -> {
                nextView.alpha = 0f
                nextView.translationY = dp(10).toFloat()
                nextView.animate().alpha(1f).translationY(0f).setDuration(190L)
                    .setInterpolator(UiKit.EASE_OUT).start()
            }
            AnimDir.NONE -> {}
        }
    }

    private fun renderBottomNav() {
        bottomBar.removeAllViews()
        updateBottomBarInsets()
        val tabs = listOf(
            Triple(MainTab.DEVICES, R.drawable.ic_devices, tr("我的设备", "Devices")),
            Triple(MainTab.ASSIST, R.drawable.ic_assist, tr("远程协助", "Direct")),
            Triple(MainTab.PROFILE, R.drawable.ic_profile, tr("我的", "Me"))
        )
        for ((tab, iconRes, label) in tabs) {
            val active = activeTab == tab
            val tint = if (active) UiKit.ACCENT_BLUE else UiKit.TEXT_SUB
            val item = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                gravity = Gravity.CENTER
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                setPadding(0, dp(2), 0, dp(2))
                setOnClickListener {
                    if (activeTab != tab) {
                        activeTab = tab
                        renderCurrentScreen(AnimDir.TAB)
                    }
                }
            }
            val iconV = UiKit.iconView(this, iconRes, 22, tint)
            if (active) {
                iconV.scaleX = 0.85f
                iconV.scaleY = 0.85f
                iconV.animate().scaleX(1f).scaleY(1f).setDuration(220L)
                    .setInterpolator(UiKit.SPRING_POP).start()
            }
            item.addView(iconV)
            item.addView(UiKit.label(this, label, 11f, tint, bold = active, gravity = Gravity.CENTER).apply {
                setPadding(0, dp(4), 0, 0)
            })
            bottomBar.addView(item)
        }
    }

    // =========================================================================
    // TAB 1: 可控设备 (UU Mobile Screenshot 3)
    // =========================================================================
    private fun buildDevicesTabView(): View {
        val scroll = ScrollView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(24))
        }

        // Top Header: 可控设备 + Refresh + 全部设备
        val topRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(4), 0, dp(16))
        }
        topRow.addView(UiKit.label(this, tr("可控设备", "My Devices"), 24f, UiKit.TEXT_DARK, bold = true).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        })

        val pillFill = if (cfg.wallpaperStyle == "solid") Color.parseColor("#E9EEF5") else Color.argb(190, 255, 255, 255)
        val refreshIcon = UiKit.iconView(
            this@MainActivity,
            R.drawable.ic_refresh,
            18,
            if (refreshInFlight.get()) UiKit.ACCENT_BLUE else UiKit.TEXT_DARK
        ).apply {
            layoutParams = FrameLayout.LayoutParams(dp(18), dp(18), Gravity.CENTER)
            if (refreshInFlight.get()) {
                animate().rotationBy(360f).setDuration(700L).setInterpolator(UiKit.EASE_OUT).start()
            }
        }
        val refreshBtn = FrameLayout(this).apply {
            background = UiKit.roundedBg(this@MainActivity, pillFill, 18f)
            layoutParams = LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(8) }
            addView(refreshIcon)
            UiKit.attachPressAnim(this, 0.90f)
            setOnClickListener {
                refreshIcon.animate().rotationBy(360f).setDuration(550L).setInterpolator(UiKit.EASE_OUT).start()
                toast(tr("正在重连网络并刷新设备...", "Refreshing network and devices..."))
                refreshPeers(forceRestartEt = true)
            }
        }
        topRow.addView(refreshBtn)

        val filterPill = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), dp(9), dp(14), dp(9))
            background = UiKit.roundedBg(this@MainActivity, pillFill, 18f)
            setOnClickListener {
                filterOnlineOnly = !filterOnlineOnly
                renderCurrentScreen()
            }
        }
        filterPill.addView(UiKit.iconView(this, R.drawable.ic_devices, 16, UiKit.TEXT_DARK).apply {
            (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(6)
        })
        filterPill.addView(UiKit.label(this, if (filterOnlineOnly) tr("仅在线", "Online") else tr("全部设备", "All"), 13f, UiKit.TEXT_DARK, bold = true))
        topRow.addView(filterPill)
        col.addView(topRow)

        if (DebugLog.isVpnActive(this) && !vpnBannerDismissed) {
            col.addView(buildVpnWarningBanner())
        }

        if (cfg.serverUrl.isNotEmpty() && !cfg.serverAllowRelay) {
            val p2pBanner = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                background = UiKit.roundedBg(
                    this@MainActivity,
                    Color.parseColor("#EFF6FF"),
                    12f,
                    Color.parseColor("#BFDBFE"),
                    1f
                )
                setPadding(dp(12), dp(9), dp(12), dp(9))
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = dp(12) }
            }
            p2pBanner.addView(UiKit.iconView(this, R.drawable.ic_shield, 16, UiKit.ACCENT_BLUE).apply {
                (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(8)
            })
            p2pBanner.addView(UiKit.label(
                this,
                tr("纯 P2P 模式：服务端已禁止中继转发，仅通过直连/打洞通信", "Pure P2P Mode: Server relay disabled, direct/P2P only"),
                11.8f,
                Color.parseColor("#1E40AF"),
                maxLines = 2
            ).apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            })
            col.addView(p2pBanner)
        }

        if (cfg.serverUrl.isEmpty()) {
            val tipCard = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                background = UiKit.cardBg(this@MainActivity, cfg, 14f)
                elevation = dp(1).toFloat()
                setPadding(dp(14), dp(11), dp(12), dp(11))
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = dp(14) }
            }
            tipCard.addView(UiKit.label(this, tr("局域网模式 · 可一键导入电脑端分享配置", "LAN Mode · Tap to import PC share config"), 12.5f, UiKit.TEXT_SUB, maxLines = 2).apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = dp(10)
                }
            })
            tipCard.addView(UiKit.label(this, tr("导入配置", "Import"), 12.5f, Color.WHITE, bold = true, gravity = Gravity.CENTER).apply {
                setPadding(dp(12), dp(7), dp(12), dp(7))
                background = UiKit.roundedBg(this@MainActivity, UiKit.ACCENT_BLUE, 14f)
                setOnClickListener { showImportDialog() }
            })
            col.addView(tipCard)
        }

        // Before the very first scan completes on a cold launch, avoid falsely dumping all cached devices into "离线设备".
        val awaitingInitialScan = !hasCompletedFirstScan && refreshInFlight.get() && peers.none { it.online }
        if (awaitingInitialScan) {
            col.addView(buildSectionHeader(tr("正在同步设备状态...", "Syncing devices..."), true) {})
            for (p in peers) {
                col.addView(buildDeviceListCard(p, forceSyncingBadge = true))
            }
            if (peers.isEmpty()) {
                col.addView(buildEmptyHintCard(tr("正在连接中心服与局域网...", "Connecting to server and LAN...")))
            }
            scroll.addView(col)
            return scroll
        }

        val onlineList = peers.filter { it.online }
        val offlineList = peers.filter { !it.online }

        col.addView(buildSectionHeader(tr("在线设备 ${onlineList.size}", "Online ${onlineList.size}"), onlineExpanded) {
            onlineExpanded = !onlineExpanded
            renderCurrentScreen()
        })
        if (onlineExpanded) {
            if (onlineList.isEmpty()) {
                col.addView(buildEmptyHintCard(statusNote))
            } else {
                for (p in onlineList) {
                    col.addView(buildDeviceListCard(p, forceSyncingBadge = false))
                }
            }
        }

        if (!filterOnlineOnly && offlineList.isNotEmpty()) {
            col.addView(buildSectionHeader(tr("离线设备 ${offlineList.size}", "Offline ${offlineList.size}"), offlineExpanded) {
                offlineExpanded = !offlineExpanded
                renderCurrentScreen()
            }.apply {
                (layoutParams as LinearLayout.LayoutParams).topMargin = dp(10)
            })
            if (offlineExpanded) {
                for (p in offlineList) {
                    col.addView(buildDeviceListCard(p, forceSyncingBadge = false))
                }
            }
        }

        scroll.addView(col)
        return scroll
    }

    private fun buildVpnWarningBanner(): View {
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(
                this@MainActivity,
                Color.parseColor("#FFFBEB"),
                14f,
                Color.parseColor("#F59E0B"),
                1.2f
            )
            setPadding(dp(14), dp(12), dp(14), dp(12))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(12) }

            val head = LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
            head.addView(UiKit.iconView(this@MainActivity, R.drawable.ic_shield, 18, Color.parseColor("#D97706")).apply {
                (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(8)
            })
            head.addView(UiKit.label(
                this@MainActivity,
                tr("检测到手机已开启 VPN / 代理", "VPN / Proxy Detected"),
                13.5f,
                Color.parseColor("#92400E"),
                bold = true
            ).apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            })
            addView(head)

            addView(UiKit.label(
                this@MainActivity,
                tr(
                    "代理可能拦截公网 IPv6 与 P2P 打洞导致直连失败或画面卡顿，建议在代理软件（如 Clash/Mihomo）中将 UU Lite 设为分应用绕过/直连。",
                    "Active VPN/proxy may block IPv6 and P2P hole-punching, causing lag or failed connections. Add UU Lite to your VPN bypass list."
                ),
                12f,
                Color.parseColor("#78350F"),
                maxLines = 4
            ).apply {
                setLineSpacing(0f, 1.25f)
                setPadding(0, dp(6), 0, dp(10))
            })

            val actions = LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.END
            }
            actions.addView(UiKit.label(
                this@MainActivity,
                tr("暂不提醒", "Dismiss"),
                12f,
                Color.parseColor("#92400E"),
                gravity = Gravity.CENTER
            ).apply {
                setPadding(dp(12), dp(6), dp(12), dp(6))
                setOnClickListener {
                    vpnBannerDismissed = true
                    renderCurrentScreen()
                }
            })
            actions.addView(UiKit.label(
                this@MainActivity,
                tr("VPN 设置", "VPN Settings"),
                12f,
                Color.WHITE,
                bold = true,
                gravity = Gravity.CENTER
            ).apply {
                setPadding(dp(14), dp(6), dp(14), dp(6))
                background = UiKit.roundedBg(this@MainActivity, Color.parseColor("#D97706"), 10f)
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { marginStart = dp(8) }
                setOnClickListener {
                    if (!DebugLog.openVpnSettings(this@MainActivity)) {
                        toast(tr("无法打开系统 VPN 设置，请在系统设置中手动查看", "Unable to open VPN settings"))
                    }
                }
            })
            addView(actions)
        }
    }

    private fun buildSectionHeader(title: String, expanded: Boolean, onToggle: () -> Unit): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(2), dp(6), dp(2), dp(10))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
            addView(UiKit.label(this@MainActivity, title, 13.5f, UiKit.TEXT_SUB, bold = true))
            addView(UiKit.iconView(
                this@MainActivity,
                if (expanded) R.drawable.ic_chevron_up else R.drawable.ic_chevron_down,
                15,
                UiKit.TEXT_MUTED
            ).apply {
                (layoutParams as LinearLayout.LayoutParams).marginStart = dp(6)
            })
            setOnClickListener { onToggle() }
        }
    }

    private fun buildEmptyHintCard(note: String): View {
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            setPadding(dp(20), dp(24), dp(20), dp(24))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(12) }

            addView(UiKit.label(this@MainActivity, "暂未发现可连接的在线电脑", 15f, UiKit.TEXT_DARK, bold = true, gravity = Gravity.CENTER))
            addView(UiKit.label(
                this@MainActivity,
                "$note\n同 Wi-Fi 下自动发现，或点击「导入配置」/「刷新」重连",
                12.5f,
                UiKit.TEXT_SUB,
                maxLines = 3,
                gravity = Gravity.CENTER
            ).apply {
                setLineSpacing(0f, 1.25f)
                setPadding(0, dp(8), 0, dp(16))
            })
            val btnRow = LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER
            }
            btnRow.addView(UiKit.label(this@MainActivity, "导入配置", 13f, Color.WHITE, bold = true, gravity = Gravity.CENTER).apply {
                setPadding(dp(18), dp(9), dp(18), dp(9))
                background = UiKit.roundedBg(this@MainActivity, UiKit.ACCENT_BLUE, 18f)
                setOnClickListener { showImportDialog() }
            })
            btnRow.addView(UiKit.label(this@MainActivity, "重新扫描", 13f, UiKit.TEXT_DARK, bold = true, gravity = Gravity.CENTER).apply {
                setPadding(dp(18), dp(9), dp(18), dp(9))
                background = UiKit.roundedBg(this@MainActivity, Color.parseColor("#E9EEF5"), 18f)
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { marginStart = dp(10) }
                setOnClickListener { refreshPeers(forceRestartEt = true) }
            })
            addView(btnRow)
        }
    }

    private fun buildDeviceListCard(peer: PeerItem, forceSyncingBadge: Boolean): View {
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            elevation = dp(1).toFloat()
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(86)
            ).apply { bottomMargin = dp(11) }
            UiKit.clipRounded(this, dp(16).toFloat())
            UiKit.attachPressAnim(this, 0.975f)
            setOnClickListener {
                selectedPeerId = peer.id
                activeScreen = Screen.DEVICE_HOME
                renderCurrentScreen(AnimDir.PUSH)
                if (peer.online) fetchPeerDetailsAsync(peer)
            }
        }

        val thumbWrap = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(132), ViewGroup.LayoutParams.MATCH_PARENT)
        }
        val thumb = ImageView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            scaleType = ImageView.ScaleType.CENTER_CROP
            val bmp = wallpaperCache[peer.id]
            if (bmp != null) setImageBitmap(bmp) else setImageDrawable(UiKit.win11FallbackDrawable())
            alpha = if (peer.online || forceSyncingBadge) 1f else 0.72f
        }
        thumbWrap.addView(thumb)

        if (peer.online) {
            val badge = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(7), dp(4), dp(8), dp(4))
                background = UiKit.roundedBg(this@MainActivity, Color.argb(180, 17, 24, 39), 10f)
                layoutParams = FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.START
                ).apply {
                    topMargin = dp(7)
                    marginStart = dp(7)
                }
            }
            badge.addView(View(this).apply {
                background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(UiKit.ONLINE_GREEN)
                }
                layoutParams = LinearLayout.LayoutParams(dp(6), dp(6)).apply { marginEnd = dp(5) }
            })
            badge.addView(UiKit.label(this, tr("在线", "Online"), 10.5f, Color.WHITE, bold = true))
            thumbWrap.addView(badge)
        }
        card.addView(thumbWrap)

        val rightCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14), dp(10), dp(8), dp(10))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f)
        }
        rightCol.addView(UiKit.label(
            this,
            peer.displayName(),
            16.5f,
            if (peer.online || forceSyncingBadge) UiKit.TEXT_DARK else UiKit.TEXT_SUB,
            bold = true
        ))

        val badgeRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(8) }
        }
        val winBox = FrameLayout(this).apply {
            background = UiKit.roundedBg(
                this@MainActivity,
                if (peer.online) UiKit.ACCENT_BLUE else UiKit.TEXT_MUTED,
                5f
            )
            layoutParams = LinearLayout.LayoutParams(dp(19), dp(19)).apply { marginEnd = dp(6) }
            addView(UiKit.iconView(this@MainActivity, R.drawable.ic_windows, 11, Color.WHITE).apply {
                layoutParams = FrameLayout.LayoutParams(dp(11), dp(11), Gravity.CENTER)
            })
        }
        badgeRow.addView(winBox)

        val isPeerRelay = cfg.serverAllowRelay && (cfg.forceRelayMode || cfg.isPeerForceRelay(peer.id))
        val linkTag = when {
            peer.activeLink.contains("局域网") || peer.activeLink.contains("LAN", ignoreCase = true) -> "LAN"
            peer.activeLink.contains("IPv6", ignoreCase = true) -> "IPv6"
            peer.activeLink.contains("中继") -> tr("中继稳连", "Relay")
            peer.activeLink.contains("EasyTier", ignoreCase = true) || peer.activeLink.contains("P2P", ignoreCase = true) ->
                if (isPeerRelay) tr("中继稳连", "Relay") else "P2P"
            peer.lanDiscovered -> "LAN"
            isPeerRelay && peer.virtualIp.isNotEmpty() -> tr("中继稳连", "Relay")
            peer.ipv6Addr.isNotEmpty() -> "IPv6"
            peer.virtualIp.isNotEmpty() -> "P2P"
            else -> ""
        }
        if (peer.online && linkTag.isNotEmpty()) {
            val tagText = if (peer.rttMs >= 0) "$linkTag ${peer.rttMs}ms" else linkTag
            badgeRow.addView(UiKit.label(this, tagText, 10.5f, UiKit.ACCENT_BLUE, bold = true, gravity = Gravity.CENTER).apply {
                setPadding(dp(7), dp(3), dp(7), dp(3))
                background = UiKit.roundedBg(
                    this@MainActivity,
                    Color.argb(18, 22, 119, 255),
                    5f,
                    Color.argb(115, 22, 119, 255),
                    1f
                )
            })
        } else if (!peer.online && !forceSyncingBadge && peer.macAddr.isNotEmpty()) {
            badgeRow.addView(UiKit.label(this, "支持开机", 10.5f, UiKit.TEXT_MUTED, gravity = Gravity.CENTER).apply {
                setPadding(dp(7), dp(3), dp(7), dp(3))
                background = UiKit.roundedBg(this@MainActivity, Color.parseColor("#F1F5F9"), 5f)
            })
        }
        rightCol.addView(badgeRow)
        card.addView(rightCol)

        card.addView(UiKit.iconView(this, R.drawable.ic_chevron_right, 17, UiKit.TEXT_MUTED).apply {
            (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(12)
        })
        return card
    }

    // =========================================================================
    // SUB-SCREEN 1: 设备主页 (UU Mobile Screenshot 1 & 2)
    // =========================================================================
    private fun buildDeviceHomeView(peer: PeerItem): View {
        val scroll = ScrollView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(8), dp(16), dp(28) + navInsetBottom)
        }

        // Top Bar: < [● 在线] Name ⋮ (constrained so long names never push ⋮ off-screen)
        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(6), 0, dp(16))
        }
        topBar.addView(FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(6) }
            addView(UiKit.iconView(this@MainActivity, R.drawable.ic_back, 22, UiKit.TEXT_DARK).apply {
                layoutParams = FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER)
            })
            setOnClickListener {
                activeScreen = Screen.ROOT
                renderCurrentScreen(AnimDir.POP)
            }
        })

        val statusPill = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(5), dp(11), dp(5))
            background = UiKit.roundedBg(
                this@MainActivity,
                if (peer.online) Color.parseColor("#181B22") else Color.parseColor("#CBD5E1"),
                14f
            )
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = dp(10) }
        }
        statusPill.addView(View(this).apply {
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(if (peer.online) UiKit.ONLINE_GREEN else UiKit.TEXT_SUB)
            }
            layoutParams = LinearLayout.LayoutParams(dp(7), dp(7)).apply { marginEnd = dp(5) }
        })
        statusPill.addView(UiKit.label(
            this,
            if (peer.online) tr("在线", "Online") else tr("离线", "Offline"),
            12f,
            if (peer.online) Color.WHITE else UiKit.TEXT_DARK,
            bold = true
        ))
        topBar.addView(statusPill)

        topBar.addView(UiKit.label(this, peer.displayName(), 20f, UiKit.TEXT_DARK, bold = true).apply {
            maxWidth = dp(175)
        })

        val moreBtn = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginStart = dp(4) }
            addView(UiKit.iconView(this@MainActivity, R.drawable.ic_more_vert, 20, UiKit.TEXT_DARK).apply {
                layoutParams = FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER)
            })
            setOnClickListener { showDeviceDetailPopup(peer) }
        }
        topBar.addView(moreBtn)
        col.addView(topBar)

        // Unified Hero Card
        val heroCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 18f)
            elevation = dp(2).toFloat()
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(20) }
            UiKit.clipRounded(this, dp(18).toFloat())
        }

        val banner = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(206))
            UiKit.attachPressAnim(this, 0.985f)
            setOnClickListener { connectPeer(peer, viewOnly = false) }
        }
        val bmp = wallpaperCache[peer.id]
        val isExtremeRatio = bmp != null && bmp.height > 0 && run {
            val r = bmp.width.toFloat() / bmp.height.toFloat()
            r < 1.25f || r > 2.45f
        }
        if (bmp != null && isExtremeRatio) {
            banner.addView(ImageView(this).apply {
                layoutParams = FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT
                )
                scaleType = ImageView.ScaleType.CENTER_CROP
                setImageBitmap(bmp)
                alpha = if (peer.online) 0.36f else 0.24f
            })
        }
        val wpImg = ImageView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            scaleType = if (isExtremeRatio) ImageView.ScaleType.FIT_CENTER else ImageView.ScaleType.CENTER_CROP
            if (bmp != null) setImageBitmap(bmp) else setImageDrawable(UiKit.win11FallbackDrawable())
            if (!peer.online) alpha = 0.65f
        }
        banner.addView(wpImg)

        banner.addView(View(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                dp(86),
                Gravity.BOTTOM
            )
            background = GradientDrawable(
                GradientDrawable.Orientation.TOP_BOTTOM,
                intArrayOf(Color.TRANSPARENT, Color.argb(175, 8, 12, 22))
            )
        })

        val enterRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            setPadding(dp(20), dp(10), dp(16), dp(15))
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL
            )
        }
        enterRow.addView(UiKit.label(this, if (peer.online) tr("进入桌面", "Control Desktop") else tr("尝试直连 / 唤醒", "Connect / Wake"), 16.5f, Color.WHITE, bold = true).apply {
            setShadowLayer(4f, 0f, 1f, Color.argb(140, 0, 0, 0))
        })
        enterRow.addView(UiKit.iconView(this, R.drawable.ic_chevron_right, 18, Color.WHITE).apply {
            (layoutParams as LinearLayout.LayoutParams).marginStart = dp(4)
        })
        banner.addView(enterRow)
        heroCard.addView(banner)

        val dockRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            setPadding(dp(6), dp(14), dp(6), dp(14))
            background = GradientDrawable(
                GradientDrawable.Orientation.TOP_BOTTOM,
                intArrayOf(
                    if (cfg.wallpaperStyle == "solid") Color.parseColor("#FDF2F8") else Color.argb(40, 244, 114, 182),
                    Color.TRANSPARENT
                )
            )
        }
        dockRow.addView(buildHeroDockItem(R.drawable.ic_display, tr("画质预设", "Quality"), null) {
            showQuickQualityPicker(peer)
        })
        dockRow.addView(buildHeroDockItem(R.drawable.ic_eye, tr("观看模式", "Watch"), tr("画笔", "Pen")) {
            connectPeer(peer, viewOnly = true)
        })
        dockRow.addView(buildHeroDockItem(R.drawable.ic_terminal, tr("快捷操作", "Actions"), null) {
            showQuickActionsSheet(peer)
        })
        dockRow.addView(buildHeroDockItem(R.drawable.ic_grid_more, tr("更多", "More"), null) {
            activeScreen = Screen.MORE_TOOLS
            renderCurrentScreen(AnimDir.PUSH)
        })
        heroCard.addView(dockRow)
        col.addView(heroCard)

        // 远端硬件与链路参数卡片
        val specHeader = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(2), 0, dp(2), dp(10))
        }
        specHeader.addView(UiKit.label(this, tr("远端硬件与链路参数", "Host Specs & Link"), 16f, UiKit.TEXT_DARK, bold = true).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        })
        specHeader.addView(UiKit.label(this, tr("刷新", "Refresh"), 12f, UiKit.ACCENT_BLUE, bold = true, gravity = Gravity.CENTER).apply {
            setPadding(dp(11), dp(5), dp(11), dp(5))
            background = UiKit.roundedBg(this@MainActivity, Color.argb(22, 22, 119, 255), 11f)
            setOnClickListener {
                fetchingWallpapers.remove(peer.id)
                fetchingInfos.remove(peer.id)
                fetchPeerDetailsAsync(peer)
                toast("正在探测链路与硬件参数...")
            }
        })
        col.addView(specHeader)

        val specCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            elevation = dp(1).toFloat()
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }
        val isPeerRelayHome = cfg.serverAllowRelay && (cfg.forceRelayMode || cfg.isPeerForceRelay(peer.id))
        val linkRoute = buildString {
            if (peer.activeLink.isNotEmpty()) {
                append(peer.activeLink)
                if (peer.virtualIp.isNotEmpty() && !peer.activeLink.contains("局域网")) {
                    append(" (${peer.virtualIp})")
                }
            } else {
                val parts = mutableListOf<String>()
                if (peer.lanDiscovered) parts.add(tr("局域网直连", "LAN Direct"))
                if (!isPeerRelayHome && peer.ipv6Addr.isNotEmpty()) parts.add(tr("公网 IPv6", "Public IPv6"))
                if (peer.virtualIp.isNotEmpty()) {
                    parts.add(if (isPeerRelayHome) tr("TCP 中继稳连 (${peer.virtualIp})", "TCP Relay (${peer.virtualIp})") else "EasyTier P2P (${peer.virtualIp})")
                }
                if (parts.isEmpty()) append(tr("待建立连接", "Pending")) else append(parts.joinToString(" / "))
            }
            if (peer.rttMs >= 0) append(" · ${peer.rttMs} ms")
        }
        val homeSpecs = listOf(
            tr("网络链路", "Link") to linkRoute,
            tr("显示规格", "Display") to if (peer.resolution.isNotEmpty()) "${peer.resolution} @ ${peer.refreshHz}Hz (${peer.displayCount})" else tr("点击右上刷新探测", "Tap Refresh to probe"),
            tr("硬件编码", "Encoders") to peer.encoders.ifBlank { "H.264 / HEVC" },
            tr("系统 / CPU", "OS / CPU") to buildString {
                append(peer.osVersion.ifBlank { "Windows 64-bit" })
                if (peer.cpuCores > 0) append(tr(" · ${peer.cpuCores} 核", " · ${peer.cpuCores} Cores"))
            }
        )
        homeSpecs.forEachIndexed { idx, (k, v) ->
            specCard.addView(makeKeyValueRow(k, v, dp(88)))
            if (idx < homeSpecs.lastIndex) specCard.addView(makeHairline())
        }
        col.addView(specCard)

        scroll.addView(col)
        return scroll
    }

    private fun makeKeyValueRow(key: String, value: String, keyWidthPx: Int): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(14))
            addView(UiKit.label(this@MainActivity, key, 13.5f, UiKit.TEXT_SUB).apply {
                layoutParams = LinearLayout.LayoutParams(keyWidthPx, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                    marginEnd = dp(12)
                }
            })
            addView(UiKit.label(this@MainActivity, value, 13.5f, UiKit.TEXT_DARK, maxLines = 3, gravity = Gravity.END or Gravity.CENTER_VERTICAL).apply {
                setLineSpacing(0f, 1.2f)
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            })
        }
    }

    private fun buildHeroDockItem(
        @DrawableRes iconRes: Int,
        label: String,
        badge: String?,
        onClick: () -> Unit
    ): View {
        val wrap = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            UiKit.attachPressAnim(this, 0.93f)
            setOnClickListener { onClick() }
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setPadding(dp(4), dp(4), dp(4), dp(2))
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT
            )
        }
        col.addView(UiKit.iconView(this, iconRes, 22, UiKit.TEXT_DARK))
        col.addView(UiKit.label(this, label, 12f, UiKit.TEXT_DARK, gravity = Gravity.CENTER).apply {
            setPadding(0, dp(7), 0, 0)
        })
        wrap.addView(col)

        if (badge != null) {
            wrap.addView(UiKit.label(this, badge, 9f, Color.WHITE, bold = true, gravity = Gravity.CENTER).apply {
                setPadding(dp(5), dp(2), dp(5), dp(2))
                background = UiKit.roundedBg(this@MainActivity, UiKit.BADGE_AMBER, 4f)
                layoutParams = FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.END
                ).apply { marginEnd = dp(6) }
            })
        }
        return wrap
    }

    private fun showDeviceDetailPopup(peer: PeerItem) {
        popupLayer.removeAllViews()
        popupLayer.visibility = View.VISIBLE
        val bubble = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = UiKit.roundedBg(this@MainActivity, Color.WHITE, 14f)
            elevation = dp(10).toFloat()
            setPadding(dp(18), dp(14), dp(24), dp(14))
            layoutParams = FrameLayout.LayoutParams(
                dp(196),
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.TOP or Gravity.START
            ).apply {
                topMargin = statusInsetTop + dp(56)
                marginStart = dp(86)
            }
            setOnClickListener {
                dismissPopup()
                activeScreen = Screen.DEVICE_INFO
                renderCurrentScreen(AnimDir.PUSH)
                if (peer.online) fetchPeerDetailsAsync(peer)
            }
        }
        bubble.addView(UiKit.iconView(this, R.drawable.ic_info, 20, UiKit.TEXT_DARK).apply {
            (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(12)
        })
        bubble.addView(UiKit.label(this, "设备详情", 15f, UiKit.TEXT_DARK))
        bubble.alpha = 0f
        bubble.scaleX = 0.86f
        bubble.scaleY = 0.86f
        bubble.translationY = -dp(8).toFloat()
        popupLayer.addView(bubble)
        bubble.animate().alpha(1f).scaleX(1f).scaleY(1f).translationY(0f)
            .setDuration(170L).setInterpolator(UiKit.SPRING_POP).start()
    }

    // =========================================================================
    // SUB-SCREEN 2: 设备详情页 (UU Mobile Screenshot 4)
    // =========================================================================
    private fun buildDeviceInfoView(peer: PeerItem): View {
        val scroll = ScrollView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(8), dp(16), dp(28) + navInsetBottom)
        }

        col.addView(buildCenteredNavBar(peer.displayName()) {
            activeScreen = Screen.DEVICE_HOME
            renderCurrentScreen(AnimDir.POP)
        })

        val nameCard = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            setPadding(dp(16), dp(16), dp(14), dp(16))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(12) }
            setOnClickListener { showRenameDialog(peer) }
        }
        nameCard.addView(UiKit.label(this, "名称", 15f, UiKit.TEXT_DARK).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        })
        nameCard.addView(UiKit.label(this, peer.displayName(), 14f, UiKit.TEXT_SUB).apply {
            maxWidth = dp(180)
        })
        nameCard.addView(UiKit.iconView(this, R.drawable.ic_chevron_right, 16, UiKit.TEXT_MUTED).apply {
            (layoutParams as LinearLayout.LayoutParams).marginStart = dp(6)
        })
        col.addView(nameCard)

        val infoCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(16) }
        }
        val rows = listOf(
            "系统版本" to peer.osVersion.ifBlank { "Windows 64-bit" },
            "处理器" to if (peer.cpuCores > 0) "${peer.cpuCores} 核 CPU" else "待连接获取",
            "显示器" to if (peer.resolution.isNotEmpty()) "${peer.resolution} @ ${peer.refreshHz}Hz（${peer.displayCount} 块屏）" else "待连接获取",
            "硬件编码" to peer.encoders.ifBlank { "H.264 / HEVC" },
            "网卡 MAC" to peer.macAddr.ifBlank { "00:00:00:00:00:00" },
            "局域网地址" to peer.lanAddr.ifBlank { "未在同局域网" },
            "公网 IPv6" to peer.ipv6Addr.ifBlank { "未上报" },
            "识别码 / 延迟" to buildString {
                if (peer.code.isNotEmpty()) append(peer.code) else append(peer.id.take(10))
                if (peer.rttMs >= 0) append(" · ${peer.rttMs} ms")
            }
        )
        rows.forEachIndexed { idx, (k, v) ->
            infoCard.addView(makeKeyValueRow(k, v, dp(96)))
            if (idx < rows.lastIndex) infoCard.addView(makeHairline())
        }
        col.addView(infoCard)

        col.addView(makeFullActionCard("进入设备主页", UiKit.ACCENT_BLUE) {
            activeScreen = Screen.DEVICE_HOME
            renderCurrentScreen()
        }.apply {
            (layoutParams as LinearLayout.LayoutParams).bottomMargin = dp(12)
        })
        col.addView(makeFullActionCard("删除设备", UiKit.DANGER_RED) {
            AlertDialog.Builder(this)
                .setTitle("删除设备")
                .setMessage("确定从手机列表中移除「${peer.displayName()}」？")
                .setPositiveButton("删除") { _, _ ->
                    cfg.hidePeer(peer.id)
                    peers.removeAll { it.id == peer.id }
                    sessionPeers.removeAll { it.id == peer.id }
                    activeScreen = Screen.ROOT
                    renderCurrentScreen()
                    toast("已移除设备")
                }
                .setNegativeButton("取消", null)
                .show()
        })

        scroll.addView(col)
        return scroll
    }

    // =========================================================================
    // SUB-SCREEN 3: 更多工具页 (UU Mobile Screenshot 5)
    // =========================================================================
    private fun buildMoreToolsView(peer: PeerItem): View {
        val scroll = ScrollView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(8), dp(16), dp(28) + navInsetBottom)
        }

        col.addView(buildCenteredNavBar("更多工具") {
            activeScreen = Screen.DEVICE_HOME
            renderCurrentScreen(AnimDir.POP)
        })

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            UiKit.clipRounded(this, dp(16).toFloat())
        }

        data class ToolRow(
            @DrawableRes val icon: Int,
            val title: String,
            val badge: String?,
            val enabled: Boolean,
            val onClick: () -> Unit
        )

        val hasWol = peer.macAddr.isNotBlank() && peer.macAddr != "00:00:00:00:00:00"
        val items = listOf(
            ToolRow(R.drawable.ic_eye, "观看模式", "画笔", peer.online) { connectPeer(peer, viewOnly = true) },
            ToolRow(R.drawable.ic_lock, "锁定桌面", null, peer.online) { runOneShotAction(peer, "lock", "已发送锁屏指令") },
            ToolRow(R.drawable.ic_display, "恢复黑屏 / 唤醒显示", null, peer.online) {
                runOneShotAction(peer, "recover_display", "已触发无头/黑屏显示恢复")
            },
            ToolRow(R.drawable.ic_wallpaper, "设为手机主页面壁纸", null, wallpaperCache.containsKey(peer.id)) {
                applyPeerWallpaperToPhone(peer)
            },
            ToolRow(R.drawable.ic_wol, "远程开机 (WoL)", null, hasWol) {
                ioExec.execute {
                    val ok = NativeBridge.nativeSendWol(peer.macAddr)
                    runOnUiThread {
                        toast(if (ok) "已向 ${peer.macAddr} 发送唤醒魔术包" else "发送失败，请确认同局域网")
                    }
                }
            },
            ToolRow(R.drawable.ic_restart, "重启", null, peer.online) { confirmPowerAction(peer, "重启电脑", "reboot") },
            ToolRow(R.drawable.ic_power, "关机", null, peer.online) { confirmPowerAction(peer, "关闭电脑", "shutdown") }
        )

        items.forEachIndexed { idx, item ->
            val tint = if (item.enabled) UiKit.TEXT_DARK else UiKit.TEXT_MUTED
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(16), dp(16), dp(14), dp(16))
                alpha = if (item.enabled) 1f else 0.52f
                setOnClickListener {
                    if (item.enabled) item.onClick() else toast("当前设备状态不支持该操作")
                }
            }
            row.addView(UiKit.iconView(this, item.icon, 21, tint).apply {
                (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(14)
            })
            row.addView(UiKit.label(this, item.title, 15f, tint))
            if (item.badge != null) {
                row.addView(UiKit.label(this, item.badge, 10f, Color.WHITE, bold = true, gravity = Gravity.CENTER).apply {
                    setPadding(dp(6), dp(2), dp(6), dp(2))
                    background = UiKit.roundedBg(this@MainActivity, UiKit.BADGE_AMBER, 4f)
                    layoutParams = LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT
                    ).apply { marginStart = dp(8) }
                })
            }
            row.addView(View(this).apply { layoutParams = LinearLayout.LayoutParams(0, 1, 1f) })
            row.addView(UiKit.iconView(this, R.drawable.ic_chevron_right, 16, UiKit.TEXT_MUTED))
            card.addView(row)
            if (idx < items.lastIndex) card.addView(makeHairline())
        }
        col.addView(card)

        scroll.addView(col)
        return scroll
    }

    // =========================================================================
    // TAB 2: 远程协助
    // =========================================================================
    private fun buildAssistTabView(): View {
        val scroll = ScrollView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(24))
        }
        col.addView(UiKit.label(this, tr("远程协助", "Direct Connect"), 24f, UiKit.TEXT_DARK, bold = true).apply {
            setPadding(0, dp(4), 0, dp(16))
        })

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            elevation = dp(1).toFloat()
            setPadding(dp(16), dp(16), dp(16), dp(16))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
        }
        card.addView(UiKit.label(this, "输入电脑地址直连", 15.5f, UiKit.TEXT_DARK, bold = true))
        card.addView(UiKit.label(this, "支持局域网 IP、公网 IPv6（5G 直连）或 Tailscale IP", 12f, UiKit.TEXT_SUB, maxLines = 2).apply {
            setPadding(0, dp(5), 0, dp(12))
        })

        val addrEt = makeLightInput("例如 192.168.1.10:48200 或 [2408:...]:48200", cfg.directAddr)
        val pinEt = makeLightInput("访问密码（对方未设密码可留空）", cfg.accessPin).apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            (layoutParams as LinearLayout.LayoutParams).topMargin = dp(10)
        }
        card.addView(addrEt)
        card.addView(pinEt)

        val btnRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(14) }
        }
        btnRow.addView(makePillButton("进入桌面", UiKit.ACCENT_BLUE, Color.WHITE) {
            val addr = normalizeTargetAddr(addrEt.text.toString())
            if (addr.isEmpty()) { toast("请先输入电脑 IP:端口"); return@makePillButton }
            cfg.directAddr = addr
            cfg.accessPin = pinEt.text.toString().trim()
            cfg.recordRecentDirect(addr)
            launchViewer(addr, "", addr, "", "", "", false, cfg.fps, cfg.kbps)
        })
        btnRow.addView(makePillButton("观看模式", Color.parseColor("#E9EEF5"), UiKit.TEXT_DARK) {
            val addr = normalizeTargetAddr(addrEt.text.toString())
            if (addr.isEmpty()) { toast("请先输入电脑 IP:端口"); return@makePillButton }
            cfg.directAddr = addr
            cfg.accessPin = pinEt.text.toString().trim()
            cfg.recordRecentDirect(addr)
            launchViewer(addr, "", addr, "", "", "", true, cfg.fps, cfg.kbps)
        }.apply {
            (layoutParams as LinearLayout.LayoutParams).marginStart = dp(10)
        })
        card.addView(btnRow)
        col.addView(card)

        val recents = cfg.loadRecentDirect()
        if (recents.isNotEmpty()) {
            col.addView(UiKit.label(this, "最近直连记录", 13.5f, UiKit.TEXT_SUB, bold = true).apply {
                setPadding(dp(2), dp(4), 0, dp(8))
            })
            val recCard = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            }
            recents.forEachIndexed { i, addr ->
                val r = LinearLayout(this).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(dp(16), dp(14), dp(14), dp(14))
                    setOnClickListener {
                        addrEt.setText(addr)
                        cfg.directAddr = addr
                        launchViewer(addr, "", addr, "", "", "", false, cfg.fps, cfg.kbps)
                    }
                }
                r.addView(UiKit.label(this, addr, 14f, UiKit.TEXT_DARK).apply {
                    layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                        marginEnd = dp(10)
                    }
                })
                r.addView(UiKit.label(this, "直连", 12.5f, UiKit.ACCENT_BLUE, bold = true))
                recCard.addView(r)
                if (i < recents.lastIndex) recCard.addView(makeHairline())
            }
            col.addView(recCard)
        }

        scroll.addView(col)
        return scroll
    }

    // =========================================================================
    // TAB 3: 我的
    // =========================================================================
    private fun buildProfileTabView(): View {
        val scroll = ScrollView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(24))
        }
        col.addView(UiKit.label(this, tr("我的", "Settings"), 24f, UiKit.TEXT_DARK, bold = true).apply {
            setPadding(0, dp(4), 0, dp(16))
        })

        val idCard = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            elevation = dp(1).toFloat()
            setPadding(dp(16), dp(16), dp(16), dp(16))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
        }
        idCard.addView(ImageView(this).apply {
            setImageResource(R.mipmap.ic_launcher)
            layoutParams = LinearLayout.LayoutParams(dp(46), dp(46)).apply { marginEnd = dp(14) }
            UiKit.clipRounded(this, dp(12).toFloat())
        })
        val idCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        idCol.addView(UiKit.label(this, cfg.deviceName(), 16.5f, UiKit.TEXT_DARK, bold = true))
        idCol.addView(UiKit.label(
            this,
            if (cfg.serverUrl.isNotEmpty()) "房间：${cfg.room} · ${cfg.serverUrl}" else "纯局域网 / 直连模式 · 房间 ${cfg.room}",
            12f,
            UiKit.TEXT_SUB
        ).apply {
            setPadding(0, dp(5), 0, 0)
        })
        idCard.addView(idCol)
        col.addView(idCard)

        val srvCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
        }
        srvCard.addView(makeSettingsRow(R.drawable.ic_import, tr("一键导入电脑端配置", "Import PC Share Config"), "uulite:// / JSON") {
            showImportDialog()
        })
        srvCard.addView(makeHairline())
        srvCard.addView(makeSettingsRow(R.drawable.ic_assist, tr("中心服务器与房间设置", "Center Server & Room"), cfg.serverUrl.ifEmpty { tr("未配置", "Not set") }) {
            showServerConfigDialog()
        })
        col.addView(srvCard)

        val prefCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.cardBg(this@MainActivity, cfg, 16f)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
        }
        val wpLabel = when (cfg.wallpaperStyle) {
            "liquid" -> tr("液态玻璃", "Liquid Glass")
            "wallpaper" -> tr("普通壁纸", "Wallpaper")
            else -> tr("默认浅色", "Light")
        }
        prefCard.addView(makeSettingsRow(R.drawable.ic_wallpaper, tr("主页面壁纸与液态玻璃", "Wallpaper & Liquid Glass"), wpLabel) {
            showAppearanceDialog()
        })
        prefCard.addView(makeHairline())
        val modeTag = when {
            !cfg.serverAllowRelay -> tr("纯 P2P", "Pure P2P")
            cfg.forceRelayMode -> tr("跨地区中继", "TCP Relay")
            else -> "${cfg.fps}fps·${cfg.kbps / 1000}M"
        }
        prefCard.addView(makeSettingsRow(R.drawable.ic_sliders, tr("默认画质、链路与操控", "Stream, Link & Input"), modeTag) {
            showStreamPrefsDialog()
        })
        prefCard.addView(makeHairline())
        prefCard.addView(makeSettingsRow(R.drawable.ic_info, tr("界面语言 / Language", "Language / 界面语言"), if (cfg.isEn()) "English" else "简体中文") {
            cfg.language = if (cfg.isEn()) "zh" else "en"
            renderCurrentScreen()
            toast(if (cfg.isEn()) "Switched to English" else "已切换为简体中文")
        })
        prefCard.addView(makeHairline())
        prefCard.addView(makeSettingsRow(
            R.drawable.ic_info,
            tr("关于 UU Lite 远程", "About UU Lite"),
            if (AndroidEtManager.statusText.isNotEmpty()) "v3.8.0 · ${AndroidEtManager.statusText}" else "v3.8.0"
        ) {
            val detail = AndroidEtManager.lastError.ifBlank {
                if (!cfg.serverAllowRelay) tr("纯 P2P 策略 · QUIC + 硬件解码", "Pure P2P · QUIC + HW Decode")
                else tr("EasyTier P2P + QUIC + 硬件解码", "EasyTier P2P + QUIC + HW Decode")
            }
            toast("UU Lite v3.8.0 ($detail)")
        })
        col.addView(prefCard)

        scroll.addView(col)
        return scroll
    }

    // =========================================================================
    // Shared UI Helpers
    // =========================================================================
    private fun buildCenteredNavBar(title: String, onBack: () -> Unit): FrameLayout {
        return FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(46)
            ).apply { bottomMargin = dp(10) }
            addView(FrameLayout(this@MainActivity).apply {
                layoutParams = FrameLayout.LayoutParams(dp(40), dp(40), Gravity.START or Gravity.CENTER_VERTICAL)
                addView(UiKit.iconView(this@MainActivity, R.drawable.ic_back, 22, UiKit.TEXT_DARK).apply {
                    layoutParams = FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER)
                })
                setOnClickListener { onBack() }
            })
            addView(UiKit.label(this@MainActivity, title, 17.5f, UiKit.TEXT_DARK, bold = true, gravity = Gravity.CENTER).apply {
                maxWidth = dp(220)
                layoutParams = FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.CENTER
                )
            })
        }
    }

    private fun makeHairline(): View = View(this).apply {
        setBackgroundColor(UiKit.DIVIDER_LIGHT)
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(1)).apply {
            marginStart = dp(16)
            marginEnd = dp(16)
        }
    }

    private fun makeFullActionCard(label: String, textColor: Int, onClick: () -> Unit): TextView =
        UiKit.label(this, label, 15f, textColor, bold = true, gravity = Gravity.CENTER).apply {
            background = UiKit.cardBg(this@MainActivity, cfg, 14f)
            setPadding(0, dp(15), 0, dp(15))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
            setOnClickListener { onClick() }
        }

    private fun makeSettingsRow(
        @DrawableRes iconRes: Int,
        title: String,
        value: String,
        onClick: () -> Unit
    ): LinearLayout = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        setPadding(dp(16), dp(15), dp(14), dp(15))
        addView(UiKit.iconView(this@MainActivity, iconRes, 20, UiKit.ACCENT_BLUE).apply {
            (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(12)
        })
        addView(UiKit.label(this@MainActivity, title, 14.5f, UiKit.TEXT_DARK).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = dp(8)
            }
        })
        addView(UiKit.label(this@MainActivity, value, 12f, UiKit.TEXT_SUB, gravity = Gravity.END or Gravity.CENTER_VERTICAL).apply {
            maxWidth = dp(135)
        })
        addView(UiKit.iconView(this@MainActivity, R.drawable.ic_chevron_right, 16, UiKit.TEXT_MUTED).apply {
            (layoutParams as LinearLayout.LayoutParams).marginStart = dp(4)
        })
        setOnClickListener { onClick() }
    }

    private fun makeLightInput(hintText: String, initial: String): EditText = EditText(this).apply {
        hint = hintText
        setText(initial)
        setTextColor(UiKit.TEXT_DARK)
        setHintTextColor(UiKit.TEXT_MUTED)
        setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
        isSingleLine = true
        setPadding(dp(14), dp(12), dp(14), dp(12))
        background = UiKit.roundedBg(this@MainActivity, Color.parseColor("#F1F5F9"), 12f)
        layoutParams = LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.WRAP_CONTENT
        )
    }

    private fun makePillButton(label: String, bgColor: Int, fgColor: Int, onClick: () -> Unit): TextView =
        UiKit.label(this, label, 14.5f, fgColor, bold = true, gravity = Gravity.CENTER).apply {
            background = UiKit.roundedBg(this@MainActivity, bgColor, 12f)
            setPadding(0, dp(13), 0, dp(13))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            setOnClickListener { onClick() }
        }

    // =========================================================================
    // Peer Discovery, Hot Network Switch, EasyTier & Details
    // =========================================================================
    private fun loadCachedWallpapersFromDisk() {
        for (p in peers) {
            if (wallpaperCache.containsKey(p.id)) continue
            val f = File(cacheDir, "wp_${p.id}.jpg")
            if (f.exists()) {
                BitmapFactory.decodeFile(f.absolutePath)?.let { wallpaperCache[p.id] = it }
            }
        }
    }

    private fun refreshPeers(forceRestartEt: Boolean) {
        if (!refreshInFlight.compareAndSet(false, true)) {
            if (forceRestartEt) queuedForceRestart.set(true)
            return
        }
        if (forceRestartEt) {
            fetchingWallpapers.clear()
            fetchingInfos.clear()
        }
        statusNote = if (forceRestartEt) "正在重建网络与设备列表..." else "正在扫描局域网与中心服..."
        runOnUiThread { renderCurrentScreen() }

        ioExec.execute {
            try {
                // Keep cached hardware/MAC metadata, but NEVER keep stale LAN/IPv6 addresses from an old network!
                val metaById = HashMap<String, PeerItem>()
                for (c in cfg.loadCachedPeers()) metaById[c.id] = c
                for (live in sessionPeers) metaById[live.id] = live

                val merged = LinkedHashMap<String, PeerItem>()
                for ((id, c) in metaById) {
                    if (!cfg.getHiddenPeerIds().contains(id)) {
                        merged[id] = c.copy(
                            online = false,
                            lanAddr = "",
                            ipv6Addr = "",
                            lanDiscovered = false,
                            activeLink = "",
                            alias = cfg.getAlias(id)
                        )
                    }
                }

                // 1. Run LAN UDP Discovery (Wi-Fi/Ethernet only, 500ms) IN PARALLEL with Center Server!
                //    Skips LAN scan completely on 5G cellular (saves a full 1000ms on every cold start).
                val onLan = isOnWifiOrEthernet()
                val lanFuture = if (onLan) {
                    ioExec.submit<String> {
                        try {
                            NativeBridge.nativeDiscoverLan(cfg.room, cfg.secret, 500)
                        } catch (_: Throwable) {
                            "[]"
                        }
                    }
                } else {
                    null
                }

                // 2. Center Server Roster + EasyTier (--no-tun)
                var srvOk = cfg.serverUrl.isEmpty()
                var srvNote = if (cfg.serverUrl.isEmpty()) "局域网扫描完成" else "中心服在线"
                var etRestartedNow = false
                if (cfg.serverUrl.isNotEmpty()) {
                    try {
                        val resJson = NativeBridge.nativeFetchPeers(
                            cfg.serverUrl,
                            cfg.room,
                            cfg.secret,
                            cfg.deviceName(),
                            cfg.deviceId()
                        )
                        val root = JSONObject(resJson)
                        if (root.optBoolean("ok", false)) {
                            srvOk = true
                            val arr = root.optJSONArray("peers") ?: JSONArray()
                            for (i in 0 until arr.length()) {
                                val p = parsePeer(arr.getJSONObject(i))
                                if (p.online) cfg.unhidePeer(p.id)
                                if (!cfg.getHiddenPeerIds().contains(p.id)) {
                                    merged[p.id] = mergePeerFresh(merged[p.id], p)
                                }
                            }
                            val selfVip = root.optString("self_vip")
                            val etSrv = root.optString("et_server")
                            val etNet = root.optString("et_network")
                            val etSec = root.optString("et_secret")
                            val allowRelay = root.optBoolean("allow_relay", true)
                            cfg.serverAllowRelay = allowRelay
                            if (selfVip.isNotEmpty() && etNet.isNotEmpty()) {
                                cfg.lastSelfVip = selfVip
                                cfg.lastEtServer = etSrv
                                cfg.lastEtNetwork = etNet
                                cfg.lastEtSecret = etSec
                                val wasRunning = AndroidEtManager.isRunning()
                                val wantForceRelay = allowRelay && cfg.forceRelayMode
                                val relayChanged = AndroidEtManager.isForceRelayActive() != wantForceRelay ||
                                    AndroidEtManager.isPureP2pMode() != (!allowRelay)
                                val vips = merged.values.map { it.virtualIp }.filter { it.isNotEmpty() }
                                val ok = AndroidEtManager.ensureStarted(
                                    applicationContext,
                                    selfVip,
                                    cfg.deviceName(),
                                    etNet,
                                    etSec,
                                    etSrv,
                                    cfg.quicPort,
                                    vips,
                                    forceRelay = wantForceRelay,
                                    allowRelay = allowRelay,
                                    forceRestart = forceRestartEt || relayChanged
                                )
                                if (ok) {
                                    etRestartedNow = !wasRunning || forceRestartEt || relayChanged
                                    srvNote = when {
                                        !allowRelay -> tr("中心服 + 纯 P2P 模式就绪", "Server + Pure P2P Ready")
                                        wantForceRelay -> tr("中心服 + 中继稳连就绪", "Server + TCP Relay Ready")
                                        else -> tr("中心服 + EasyTier P2P 就绪", "Server + EasyTier P2P Ready")
                                    }
                                } else if (AndroidEtManager.lastError.isNotEmpty()) {
                                    srvNote = AndroidEtManager.lastError
                                }
                            }
                        } else {
                            srvNote = root.optString("error", "中心服未连通")
                        }
                    } catch (_: Throwable) {
                        srvNote = "中心服连接失败"
                    }
                }

                // Merge parallel LAN discovery results once server fetch completes
                if (lanFuture != null) {
                    try {
                        val lanJson = lanFuture.get()
                        val arr = JSONArray(lanJson)
                        for (i in 0 until arr.length()) {
                            val p = parsePeer(arr.getJSONObject(i))
                            cfg.unhidePeer(p.id)
                            merged[p.id] = mergePeerFresh(merged[p.id], p)
                        }
                    } catch (_: Throwable) {
                    }
                }

                // If center server transiently failed mid-network-switch, preserve previous online flags instead of flashing all offline!
                if (!srvOk && sessionPeers.isNotEmpty()) {
                    for (prev in sessionPeers) {
                        val cur = merged[prev.id]
                        if (cur != null && prev.online && !cur.online) {
                            merged[prev.id] = cur.copy(online = true, virtualIp = prev.virtualIp, quicAddr = prev.quicAddr)
                        }
                    }
                }

                val list = merged.values.sortedWith(
                    compareByDescending<PeerItem> { it.online }.thenBy { it.displayName() }
                )
                if (srvOk || list.any { it.online }) {
                    hasCompletedFirstScan = true
                    lastScanElapsedMs = SystemClock.elapsedRealtime()
                }
                cfg.saveCachedPeers(list)
                synchronized(sessionPeers) {
                    sessionPeers.clear()
                    sessionPeers.addAll(list)
                }

                runOnUiThread {
                    peers.clear()
                    peers.addAll(list)
                    statusNote = srvNote
                    renderCurrentScreen()
                }

                if (etRestartedNow) {
                    val firstVip = list.firstOrNull { it.online && it.virtualIp.isNotEmpty() }?.virtualIp
                    if (!firstVip.isNullOrEmpty()) {
                        AndroidEtManager.waitUntilReady(firstVip, 1400L)
                    } else {
                        try { Thread.sleep(400) } catch (_: InterruptedException) {}
                    }
                }
                for (p in list.filter { it.online }) {
                    fetchPeerDetailsAsync(p)
                }
            } finally {
                refreshInFlight.set(false)
                if (queuedForceRestart.getAndSet(false)) {
                    refreshPeers(forceRestartEt = true)
                } else {
                    runOnUiThread { renderCurrentScreen() }
                }
            }
        }
    }

    private fun mergePeerFresh(prev: PeerItem?, fresh: PeerItem): PeerItem {
        if (prev == null) return fresh.copy(alias = cfg.getAlias(fresh.id))
        return fresh.copy(
            // LAN & IPv6 ONLY come from current scan results (never stale old-network addresses)
            lanAddr = fresh.lanAddr.ifEmpty { prev.lanAddr },
            ipv6Addr = fresh.ipv6Addr.ifEmpty { prev.ipv6Addr },
            quicAddr = fresh.quicAddr.ifEmpty { prev.quicAddr },
            virtualIp = fresh.virtualIp.ifEmpty { prev.virtualIp },
            online = fresh.online || prev.online,
            lanDiscovered = fresh.lanDiscovered || prev.lanDiscovered,
            activeLink = fresh.activeLink.ifEmpty { prev.activeLink },
            alias = cfg.getAlias(fresh.id),
            macAddr = prev.macAddr,
            osVersion = prev.osVersion,
            cpuCores = prev.cpuCores,
            resolution = prev.resolution,
            refreshHz = prev.refreshHz,
            encoders = prev.encoders,
            displayCount = prev.displayCount,
            rttMs = prev.rttMs
        )
    }

    private fun parsePeer(o: JSONObject): PeerItem {
        val id = o.optString("id")
        val src = o.optString("source")
        return PeerItem(
            id = id,
            code = o.optString("code"),
            name = o.optString("name").ifEmpty { id },
            lanAddr = o.optString("lan_addr"),
            ipv6Addr = o.optString("ipv6_addr"),
            quicAddr = o.optString("quic_addr"),
            virtualIp = o.optString("virtual_ip"),
            online = o.optBoolean("online", false),
            source = src,
            lanDiscovered = src.equals("LAN", ignoreCase = true),
            alias = cfg.getAlias(id)
        )
    }

    private fun fetchPeerDetailsAsync(peer: PeerItem, allowRetry: Boolean = true) {
        val wantRelay = cfg.serverAllowRelay && (cfg.forceRelayMode || cfg.isPeerForceRelay(peer.id))
        val allowLan = isOnWifiOrEthernet()
        val (primaryInit, _) = peer.primaryAndFallback(wantRelay, allowLan)
        if (primaryInit.isEmpty()) return

        ioExec.execute {
            var effectivePeer = peer
            if (!wantRelay && peer.virtualIp.isNotEmpty() && AndroidEtManager.isRunning()) {
                val liveV6 = AndroidEtManager.lookupPeerDirectIpv6(peer.virtualIp, cfg.quicPort)
                if (liveV6.isNotEmpty() && liveV6 != peer.ipv6Addr) {
                    effectivePeer = peer.copy(ipv6Addr = liveV6)
                    updatePeerInPlace(peer.id) { it.copy(ipv6Addr = liveV6) }
                }
            }
            val (primary, fallback) = effectivePeer.primaryAndFallback(wantRelay, allowLan)
            if (primary.isEmpty()) return@execute

            var gotWallpaper = wallpaperCache.containsKey(peer.id)
            if (fetchingWallpapers.add(peer.id)) {
                try {
                    val jpeg = NativeBridge.nativeFetchWallpaper(primary, fallback, cfg.secret)
                    if (jpeg != null && jpeg.size > 64) {
                        val bmp = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size)
                        if (bmp != null) {
                            wallpaperCache[peer.id] = bmp
                            File(cacheDir, "wp_${peer.id}.jpg").writeBytes(jpeg)
                            gotWallpaper = true
                            runOnUiThread { renderCurrentScreen() }
                        }
                    }
                } catch (_: Throwable) {
                } finally {
                    fetchingWallpapers.remove(peer.id)
                }
            }
            // If cold EasyTier P2P tunnel was still punching on first probe, auto-retry once 3.2s later.
            if (!gotWallpaper && allowRetry && effectivePeer.online) {
                uiHandler.postDelayed({
                    val cur = peers.find { it.id == peer.id && it.online }
                    if (cur != null && !wallpaperCache.containsKey(peer.id)) {
                        fetchPeerDetailsAsync(cur, allowRetry = false)
                    }
                }, 3200L)
            }

            if (fetchingInfos.add(peer.id)) {
                try {
                    val jsonStr = NativeBridge.nativeFetchHostInfo(primary, fallback, cfg.secret)
                    val root = JSONObject(jsonStr)
                    if (root.optBoolean("ok", false)) {
                        val rtt = root.optInt("rtt_ms", -1)
                        val rawLink = root.optString("link", "")
                        val probedLink = if (wantRelay &&
                            !rawLink.contains("局域网") &&
                            !rawLink.contains("LAN", ignoreCase = true) &&
                            !rawLink.contains("IPv6", ignoreCase = true)
                        ) {
                            "TCP 中继稳连"
                        } else {
                            rawLink
                        }
                        val info = root.optJSONObject("info")
                        if (info != null) {
                            val encArr = info.optJSONArray("encoders")
                            val encList = mutableListOf<String>()
                            if (encArr != null) {
                                for (i in 0 until encArr.length()) encList.add(encArr.optString(i))
                            }
                            val dispArr = info.optJSONArray("displays")
                            val dispCount = (dispArr?.length() ?: 1).coerceAtLeast(1)
                            val w = info.optInt("width", 0)
                            val h = info.optInt("height", 0)
                            updatePeerInPlace(peer.id) { cur ->
                                cur.copy(
                                    macAddr = info.optString("mac_addr", cur.macAddr),
                                    osVersion = info.optString("os_version", cur.osVersion),
                                    cpuCores = info.optInt("cpu_cores", cur.cpuCores),
                                    resolution = if (w > 0 && h > 0) "${w}×${h}" else cur.resolution,
                                    refreshHz = info.optInt("refresh_hz", cur.refreshHz),
                                    encoders = encList.joinToString(" / "),
                                    displayCount = dispCount,
                                    rttMs = rtt,
                                    activeLink = probedLink.ifEmpty { cur.activeLink }
                                )
                            }
                        }
                    }
                } catch (_: Throwable) {
                } finally {
                    fetchingInfos.remove(peer.id)
                }
            }
        }
    }

    private fun updatePeerInPlace(peerId: String, transform: (PeerItem) -> PeerItem) {
        runOnUiThread {
            val idx = peers.indexOfFirst { it.id == peerId }
            if (idx >= 0) {
                val updated = transform(peers[idx])
                peers[idx] = updated
                synchronized(sessionPeers) {
                    val sIdx = sessionPeers.indexOfFirst { it.id == peerId }
                    if (sIdx >= 0) sessionPeers[sIdx] = updated
                }
                cfg.saveCachedPeers(peers)
                renderCurrentScreen()
            }
        }
    }

    private fun connectPeer(
        peer: PeerItem,
        viewOnly: Boolean,
        fpsOverride: Int = cfg.fps,
        kbpsOverride: Int = cfg.kbps
    ) {
        val wantRelay = cfg.serverAllowRelay && (cfg.forceRelayMode || cfg.isPeerForceRelay(peer.id))
        val (primary, fallback) = peer.primaryAndFallback(wantRelay, isOnWifiOrEthernet())
        if (primary.isEmpty()) {
            val hint = AndroidEtManager.lastError.ifBlank {
                "该设备暂无可达地址，请点击刷新以重建网络链路"
            }
            toast(hint)
            return
        }
        launchViewer(
            primary,
            fallback,
            peer.displayName(),
            peer.lanAddr,
            peer.ipv6Addr,
            peer.virtualIp,
            viewOnly,
            fpsOverride,
            kbpsOverride,
            peer.id
        )
    }

    private fun launchViewer(
        primary: String,
        fallback: String,
        peerName: String,
        peerLan: String,
        peerIpv6: String,
        peerVip: String,
        viewOnly: Boolean,
        fps: Int,
        kbps: Int,
        peerId: String = ""
    ) {
        val pin = cfg.accessPin
        val token = if (pin.isEmpty()) cfg.secret else "${cfg.secret}|$pin"
        val intent = Intent(this, ViewerActivity::class.java).apply {
            putExtra("peer_id", peerId)
            putExtra("primary", primary)
            putExtra("fallback", fallback)
            putExtra("peer_lan", peerLan)
            putExtra("peer_ipv6", peerIpv6)
            putExtra("peer_vip", peerVip)
            putExtra("secret", token)
            putExtra("base_secret", cfg.secret)
            putExtra("peer_name", peerName)
            putExtra("view_only", viewOnly)
            putExtra("fps", fps)
            putExtra("kbps", kbps)
        }
        startActivity(intent)
        @Suppress("DEPRECATION")
        overridePendingTransition(android.R.anim.fade_in, android.R.anim.fade_out)
    }

    private fun runOneShotAction(peer: PeerItem, action: String, okMsg: String) {
        val wantRelay = cfg.serverAllowRelay && (cfg.forceRelayMode || cfg.isPeerForceRelay(peer.id))
        val (primary, fallback) = peer.primaryAndFallback(wantRelay, isOnWifiOrEthernet())
        if (primary.isEmpty()) { toast("设备不可达"); return }
        val token = if (cfg.accessPin.isEmpty()) cfg.secret else "${cfg.secret}|${cfg.accessPin}"
        ioExec.execute {
            val res = NativeBridge.nativeRunHostAction(
                primary, fallback, token, cfg.deviceName(), cfg.deviceId(), action
            )
            val obj = try { JSONObject(res) } catch (_: Throwable) { JSONObject() }
            runOnUiThread {
                if (obj.optBoolean("ok", false)) toast(okMsg)
                else toast("执行失败: ${obj.optString("error", "未知错误")}")
            }
        }
    }

    private fun confirmPowerAction(peer: PeerItem, title: String, action: String) {
        AlertDialog.Builder(this)
            .setTitle(title)
            .setMessage("确定要对「${peer.displayName()}」执行${title}吗？")
            .setPositiveButton("确定") { _, _ -> runOneShotAction(peer, action, "已发送${title}指令") }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun applyPeerWallpaperToPhone(peer: PeerItem) {
        val src = File(cacheDir, "wp_${peer.id}.jpg")
        if (!src.exists()) { toast("暂未拉取到该电脑壁纸"); return }
        val dst = File(filesDir, "custom_wallpaper.img")
        src.copyTo(dst, overwrite = true)
        cfg.customWallpaperPath = dst.absolutePath
        if (cfg.wallpaperStyle == "solid") cfg.wallpaperStyle = "liquid"
        applyBackground()
        renderCurrentScreen()
        toast("已将该电脑壁纸设为手机液态玻璃背景")
    }

    // =========================================================================
    // Dialogs
    // =========================================================================
    private fun showImportDialog() {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(18), dp(10), dp(18), dp(4))
        }
        val input = EditText(this).apply {
            hint = "粘贴 PC 端导出的 uulite:// 分享码、config.json 或 KEY=VALUE"
            minLines = 3
            maxLines = 6
            textSize = 13.5f
        }
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        val clipTxt = cm?.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString()?.trim().orEmpty()
        if (clipTxt.contains("uulite://", ignoreCase = true) ||
            (clipTxt.startsWith("{") && clipTxt.contains("server"))
        ) {
            input.setText(clipTxt)
        }
        box.addView(input)

        val pasteBtn = UiKit.label(this, "从剪贴板粘贴", 13f, UiKit.ACCENT_BLUE, bold = true).apply {
            setPadding(0, dp(8), 0, dp(4))
            setOnClickListener {
                val txt = cm?.primaryClip?.getItemAt(0)?.coerceToText(this@MainActivity)?.toString()?.trim().orEmpty()
                if (txt.isEmpty()) toast("剪贴板为空") else input.setText(txt)
            }
        }
        box.addView(pasteBtn)

        AlertDialog.Builder(this)
            .setTitle("一键导入电脑端配置")
            .setView(box)
            .setPositiveButton("立即导入") { _, _ ->
                val raw = input.text.toString().trim()
                if (raw.isEmpty()) return@setPositiveButton
                try {
                    val obj = JSONObject(NativeBridge.nativeParseShareUri(raw))
                    if (!obj.optBoolean("ok", false)) {
                        toast(obj.optString("error", "无法识别该配置"))
                        return@setPositiveButton
                    }
                    val srv = obj.optString("server")
                    val room = obj.optString("room")
                    val sec = obj.optString("secret")
                    val port = obj.optInt("quic_port", 48200)
                    if (srv.isNotEmpty()) cfg.serverUrl = srv
                    if (room.isNotEmpty()) cfg.room = room
                    if (sec.isNotEmpty()) cfg.secret = sec
                    if (port in 1..65535) cfg.quicPort = port
                    renderCurrentScreen()
                    refreshPeers(forceRestartEt = true)
                    toast("导入成功：房间 ${cfg.room}")
                } catch (e: Throwable) {
                    toast("解析失败: ${e.message}")
                }
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun showRenameDialog(peer: PeerItem) {
        val et = EditText(this).apply {
            setText(peer.displayName())
            hint = "留空则恢复默认名称 (${peer.name})"
            isSingleLine = true
        }
        val box = FrameLayout(this).apply {
            setPadding(dp(20), dp(12), dp(20), dp(4))
            addView(et)
        }
        AlertDialog.Builder(this)
            .setTitle("修改设备备注名称")
            .setView(box)
            .setPositiveButton("保存") { _, _ ->
                val newAlias = et.text.toString().trim()
                cfg.setAlias(peer.id, if (newAlias == peer.name) "" else newAlias)
                updatePeerInPlace(peer.id) { it.copy(alias = cfg.getAlias(peer.id)) }
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun showQuickQualityPicker(peer: PeerItem) {
        val labels = arrayOf(
            "原画高刷（120帧 · 24M）立即进入",
            "超清流畅（60帧 · 16M）立即进入",
            "高清均衡（60帧 · 12M）立即进入",
            "省流模式（30帧 · 6M）立即进入"
        )
        AlertDialog.Builder(this)
            .setTitle("选择画质并进入桌面")
            .setItems(labels) { _, which ->
                when (which) {
                    0 -> connectPeer(peer, false, 120, 24000)
                    1 -> connectPeer(peer, false, 60, 16000)
                    2 -> connectPeer(peer, false, 60, 12000)
                    3 -> connectPeer(peer, false, 30, 6000)
                }
            }
            .show()
    }

    private fun showQuickActionsSheet(peer: PeerItem) {
        val labels = arrayOf(
            "锁定远程桌面",
            "发送 Ctrl+Alt+Del",
            "恢复黑屏 / 唤醒显示器",
            "将该电脑壁纸设为手机壁纸",
            "重启电脑",
            "关闭电脑"
        )
        AlertDialog.Builder(this)
            .setTitle("${peer.displayName()} · 快捷操作")
            .setItems(labels) { _, which ->
                when (which) {
                    0 -> runOneShotAction(peer, "lock", "已发送锁屏指令")
                    1 -> runOneShotAction(peer, "ctrl_alt_del", "已发送 Ctrl+Alt+Del")
                    2 -> runOneShotAction(peer, "recover_display", "已触发显示恢复")
                    3 -> applyPeerWallpaperToPhone(peer)
                    4 -> confirmPowerAction(peer, "重启电脑", "reboot")
                    5 -> confirmPowerAction(peer, "关闭电脑", "shutdown")
                }
            }
            .show()
    }

    private fun showServerConfigDialog() {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(12), dp(20), dp(4))
        }
        val etSrv = EditText(this).apply {
            hint = "中心服地址（如 http://你的域名:8080，留空=纯局域网）"
            setText(cfg.serverUrl)
        }
        val etRoom = EditText(this).apply {
            hint = "房间号（默认 local）"
            setText(cfg.room)
        }
        val etSec = EditText(this).apply {
            hint = "房间密钥"
            setText(cfg.secret)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
        }
        box.addView(etSrv)
        box.addView(etRoom)
        box.addView(etSec)
        AlertDialog.Builder(this)
            .setTitle("中心服务器与房间设置")
            .setView(box)
            .setPositiveButton("保存") { _, _ ->
                cfg.serverUrl = etSrv.text.toString()
                cfg.room = etRoom.text.toString()
                cfg.secret = etSec.text.toString()
                renderCurrentScreen()
                refreshPeers(forceRestartEt = true)
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun showStreamPrefsDialog() {
        val relayStatus = when {
            !cfg.serverAllowRelay -> tr("服务端已禁用（纯 P2P 模式）", "Disabled by server (Pure P2P)")
            cfg.forceRelayMode -> tr("已开启（防跨省UDP断流）", "Enabled (TCP Relay)")
            else -> tr("关闭（智能P2P/IPv6）", "Off (Smart P2P / IPv6)")
        }
        val items = arrayOf(
            tr("默认帧率：${cfg.fps} 帧（30 / 60 / 90 / 120 / 144）", "Default FPS: ${cfg.fps} (30/60/90/120/144)"),
            tr("默认码率：${cfg.kbps / 1000} Mbps（6 / 12 / 20 / 30）", "Default Bitrate: ${cfg.kbps / 1000} Mbps"),
            tr("编码偏好：${if (cfg.preferHevc) "H.265 (HEVC) 优先" else "H.264"}", "Codec: ${if (cfg.preferHevc) "HEVC Preferred" else "H.264"}"),
            tr("操控方式：${if (cfg.trackpadMode) "鼠标指针模式（推荐）" else "屏幕触控模式"}", "Input: ${if (cfg.trackpadMode) "Trackpad Cursor" else "Direct Touch"}"),
            tr("悬浮鼠标按键：${if (cfg.showMouseButtons) "显示" else "隐藏"}", "Mouse Buttons: ${if (cfg.showMouseButtons) "Show" else "Hide"}"),
            tr("同步剪贴板：${if (cfg.syncClipboard) "开启" else "关闭"}", "Clipboard Sync: ${if (cfg.syncClipboard) "On" else "Off"}"),
            tr("跨地区稳连模式（强制中继）：$relayStatus", "Force TCP Relay: $relayStatus")
        )
        AlertDialog.Builder(this)
            .setTitle(tr("画质、链路与操控默认偏好", "Stream, Link & Input"))
            .setItems(items) { _, which ->
                var needRestartEt = false
                when (which) {
                    0 -> cfg.fps = when (cfg.fps) {
                        30 -> 60; 60 -> 90; 90 -> 120; 120 -> 144; else -> 30
                    }
                    1 -> cfg.kbps = when {
                        cfg.kbps <= 6000 -> 12000
                        cfg.kbps <= 12000 -> 20000
                        cfg.kbps <= 20000 -> 30000
                        else -> 6000
                    }
                    2 -> cfg.preferHevc = !cfg.preferHevc
                    3 -> cfg.trackpadMode = !cfg.trackpadMode
                    4 -> cfg.showMouseButtons = !cfg.showMouseButtons
                    5 -> cfg.syncClipboard = !cfg.syncClipboard
                    6 -> {
                        if (!cfg.serverAllowRelay) {
                            toast(tr("当前服务端已关闭中继转发（UU_ALLOW_RELAY=false），仅支持纯 P2P 直连", "Server disabled relay (Pure P2P only)"))
                        } else {
                            cfg.forceRelayMode = !cfg.forceRelayMode
                            needRestartEt = true
                        }
                    }
                }
                renderCurrentScreen()
                if (needRestartEt) refreshPeers(forceRestartEt = true)
                showStreamPrefsDialog()
            }
            .setPositiveButton(tr("完成", "Done"), null)
            .show()
    }

    private fun showAppearanceDialog() {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(12), dp(20), dp(8))
        }
        val modeRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(12) }
        }
        val modes = listOf("solid" to "默认浅色", "wallpaper" to "普通壁纸", "liquid" to "液态玻璃")
        modes.forEachIndexed { i, (key, title) ->
            val active = cfg.wallpaperStyle == key
            modeRow.addView(UiKit.label(
                this,
                title,
                13f,
                if (active) Color.WHITE else UiKit.TEXT_DARK,
                bold = active,
                gravity = Gravity.CENTER
            ).apply {
                setPadding(dp(8), dp(10), dp(8), dp(10))
                background = UiKit.roundedBg(
                    this@MainActivity,
                    if (active) UiKit.ACCENT_BLUE else Color.parseColor("#EEF2F7"),
                    10f
                )
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = if (i == modes.lastIndex) 0 else dp(6)
                }
                setOnClickListener {
                    cfg.wallpaperStyle = key
                    applyBackground()
                    renderCurrentScreen()
                    toast("已切换为「$title」")
                }
            })
        }
        box.addView(modeRow)

        val alphaLabel = UiKit.label(this, "液态玻璃卡片不透明度：${(cfg.glassAlpha * 100 / 255)}%", 12.5f, UiKit.TEXT_SUB)
        box.addView(alphaLabel)
        val seek = SeekBar(this).apply {
            max = 128
            progress = (cfg.glassAlpha - 120).coerceIn(0, 128)
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(s: SeekBar?, p: Int, fromUser: Boolean) {
                    cfg.glassAlpha = 120 + p
                    alphaLabel.text = "液态玻璃卡片不透明度：${(cfg.glassAlpha * 100 / 255)}%"
                    if (cfg.wallpaperStyle == "liquid") renderCurrentScreen()
                }
                override fun onStartTrackingTouch(s: SeekBar?) {}
                override fun onStopTrackingTouch(s: SeekBar?) {}
            })
        }
        box.addView(seek)

        val presetRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(10); bottomMargin = dp(10) }
        }
        val presets = listOf("aurora" to "极光蓝", "sunset" to "落日霞", "mist" to "晴空雾", "bamboo" to "翠竹影")
        presets.forEachIndexed { i, (key, title) ->
            presetRow.addView(UiKit.label(this, title, 12f, UiKit.TEXT_DARK, gravity = Gravity.CENTER).apply {
                setPadding(dp(4), dp(9), dp(4), dp(9))
                background = UiKit.roundedBg(this@MainActivity, Color.parseColor("#EEF2F7"), 8f)
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = if (i == presets.lastIndex) 0 else dp(5)
                }
                setOnClickListener {
                    cfg.customWallpaperPath = ""
                    cfg.wallpaperPreset = key
                    if (cfg.wallpaperStyle == "solid") cfg.wallpaperStyle = "liquid"
                    applyBackground()
                    renderCurrentScreen()
                    toast("已应用预设「$title」")
                }
            })
        }
        box.addView(presetRow)

        box.addView(UiKit.label(this, "从手机相册选择自定义壁纸", 13.5f, Color.WHITE, bold = true, gravity = Gravity.CENTER).apply {
            setPadding(0, dp(12), 0, dp(12))
            background = UiKit.roundedBg(this@MainActivity, UiKit.ACCENT_BLUE, 10f)
            setOnClickListener { pickWallpaperLauncher.launch("image/*") }
        })

        AlertDialog.Builder(this)
            .setTitle("主页面壁纸与液态玻璃")
            .setView(box)
            .setPositiveButton("完成", null)
            .show()
    }

    private fun normalizeTargetAddr(raw: String): String {
        val s = raw.trim()
        if (s.isEmpty()) return ""
        if (s.startsWith("[")) return if (s.contains("]:")) s else "$s:${cfg.quicPort}"
        val colonCount = s.count { it == ':' }
        return when {
            colonCount == 0 -> "$s:${cfg.quicPort}"
            colonCount == 1 -> s
            else -> "[$s]:${cfg.quicPort}"
        }
    }

    private fun toast(msg: String) {
        Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
    }
}
