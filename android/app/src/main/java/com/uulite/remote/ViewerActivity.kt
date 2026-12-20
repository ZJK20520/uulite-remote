package com.uulite.remote

import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.annotation.DrawableRes
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import org.json.JSONArray
import java.util.concurrent.Executors
import kotlin.math.abs
import kotlin.math.hypot

class ViewerActivity : AppCompatActivity(), SurfaceHolder.Callback, NativeBridge.SessionCallback {

    private enum class DrawerPage { MAIN, DISPLAY, SECURITY, MORE, SYSTEM }

    private data class RemoteDisplay(val index: Int, val name: String, val width: Int, val height: Int)

    private lateinit var cfg: ConfigStore
    private val decoder = VideoDecoder()
    private val audio = AudioRenderer()
    private val uiHandler = Handler(Looper.getMainLooper())
    private val bgExec = Executors.newSingleThreadExecutor()

    private var sessionHandle: Long = 0L
    private var sessionGen: Long = 0L
    private var peerId: String = ""
    private var primaryAddr: String = ""
    private var fallbackAddr: String = ""
    private var peerLanAddr: String = ""
    private var peerIpv6Addr: String = ""
    private var peerVirtualIp: String = ""
    private var roomSecret: String = ""
    private var baseSecret: String = ""
    private var peerName: String = ""
    private var viewOnly: Boolean = false
    private var trackpadMode: Boolean = true
    private var showMouseButtons: Boolean = true
    private var fillScreen: Boolean = false
    private var privacyEnabled: Boolean = false
    private var isPortrait: Boolean = false
    private var targetFps: Int = 60
    private var targetKbps: Int = 12000
    private var preferHevc: Boolean = true

    // Cross-region resilience & hot network switch state
    private var userClosing: Boolean = false
    private var reconnectAttempts: Int = 0
    private var connectedAtMs: Long = 0L
    private var pendingReconnectRunnable: Runnable? = null
    private var connectivityMgr: ConnectivityManager? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null
    private var lastNetHandle: Long = 0L

    // Video & live metrics
    private var srcW: Int = 1920
    private var srcH: Int = 1080
    private var activeLink: String = ""
    private var activeCodecLabel: String = ""
    private var liveRttMs: Int = 0
    private var liveFps: Int = 0
    private var liveKbps: Int = 0
    private val displays = mutableListOf<RemoteDisplay>()
    private var activeMonitorIdx: Int = 0
    private var confirmedMonitorIdx: Int? = null

    // Watch Mode zoom/pan & pen state
    private var watchZoom: Float = 1f
    private var watchPanX: Float = 0f
    private var watchPanY: Float = 0f
    private var watchDockCollapsed: Boolean = false
    private var penMode: Boolean = false
    private var penColor: Int = Color.parseColor("#EF4444")
    private var penWidthDp: Float = 5f
    private var penAutoFade: Boolean = true
    private var penSyncRemote: Boolean = true
    private var pinchPrevDist: Float = 0f

    // Trackpad virtual cursor state (0..1)
    private var curX: Float = 0.5f
    private var curY: Float = 0.5f
    private var lastTouchX: Float = 0f
    private var lastTouchY: Float = 0f
    private var downTouchX: Float = 0f
    private var downTouchY: Float = 0f
    private var downTimeMs: Long = 0L
    private var movedBeyondSlop: Boolean = false
    private var twoFingerGesture: Boolean = false
    private var twoFingerLastY = 0f
    private var twoFingerLastX = 0f
    private var initialSpan = 0f
    private var initialZoom = 1f
    private var fingerCount = 0
    private lateinit var floatingPad: FloatingKeyPad
    private var hardwareButtons = 0
    private var lastPadTap = -1L
    private var lastPadX = 0f
    private var lastPadY = 0f
    private var doubleTapHeld = false
    private var pinching = false
    private var rightBtnHeld = false
    private val heldKeys = mutableMapOf<Int, KeyMapper.WinKey>()
    private val mappings by lazy { getSharedPreferences("remote_input", Context.MODE_PRIVATE) }
    private val shortcuts = listOf("off", "ctrl_c", "ctrl_v", "ctrl_z", "ctrl_a", "ctrl_s", "win_d", "win_tab", "esc", "taskmgr")
    private val shortcutNames by lazy {
        listOf(tr("关闭", "Off"), "Ctrl+C", "Ctrl+V", "Ctrl+Z", "Ctrl+A", "Ctrl+S", "Win+D", "Win+Tab", "Esc", "Ctrl+Shift+Esc")
    }
    private var lastMoveSendMs: Long = 0L
    private var longPressRunnable: Runnable? = null
    private var directDragActive: Boolean = false
    private var leftBtnHeld: Boolean = false
    private var lastSyncedClip: String = ""

    // Views
    private lateinit var rootLayout: FrameLayout
    private lateinit var videoHolder: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var drawView: WatchDrawView
    private lateinit var statusBanner: TextView
    private lateinit var watchTopBanner: TextView
    private lateinit var imeInput: EditText

    // Right vertical slim dock + collapse tab
    private lateinit var rightDock: LinearLayout
    private lateinit var dockExpandPill: FrameLayout
    private var dockHidden: Boolean = false

    // Floating draggable virtual mouse controls
    private lateinit var mouseOverlay: FrameLayout
    private lateinit var btnMouseLeft: FrameLayout
    private lateinit var btnMouseRight: FrameLayout
    private lateinit var btnMouseScroll: FrameLayout
    private var mouseButtonsPositioned = false

    // Right dark control drawer
    private lateinit var drawerBackdrop: FrameLayout
    private lateinit var drawerCard: LinearLayout
    private var drawerStatsTv: TextView? = null
    private var drawerNetSubTv: TextView? = null
    private var drawerOpen: Boolean = false
    private var drawerPage: DrawerPage = DrawerPage.MAIN

    // 3-tab bottom keyboard drawer
    private lateinit var keyboardPanel: PcKeyboardPanel

    // Watch Mode white floating pill
    private lateinit var watchBottomWrap: LinearLayout
    private lateinit var penSubBar: LinearLayout
    private lateinit var watchDockPill: LinearLayout
    private lateinit var watchReopenChip: TextView
    private lateinit var btnWatchPanIcon: FrameLayout
    private lateinit var btnWatchPenIcon: FrameLayout

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        cfg = ConfigStore(this)
        trackpadMode = cfg.trackpadMode
        showMouseButtons = cfg.showMouseButtons
        dockHidden = cfg.autoHideSideBar
        preferHevc = cfg.preferHevc
        peerId = intent.getStringExtra("peer_id").orEmpty()
        primaryAddr = intent.getStringExtra("primary").orEmpty()
        fallbackAddr = intent.getStringExtra("fallback").orEmpty()
        peerLanAddr = intent.getStringExtra("peer_lan").orEmpty()
        peerIpv6Addr = intent.getStringExtra("peer_ipv6").orEmpty()
        peerVirtualIp = intent.getStringExtra("peer_vip").orEmpty()
        roomSecret = intent.getStringExtra("secret").orEmpty()
        baseSecret = intent.getStringExtra("base_secret").orEmpty().ifEmpty { cfg.secret }
        peerName = intent.getStringExtra("peer_name").orEmpty().ifEmpty { primaryAddr }
        viewOnly = intent.getBooleanExtra("view_only", false)
        targetFps = intent.getIntExtra("fps", cfg.fps).coerceIn(30, 144)
        targetKbps = intent.getIntExtra("kbps", cfg.kbps).coerceIn(4000, 40000)

        // Wire MediaCodec automatic IDR recovery callback!
        decoder.onNeedKeyframe = {
            val h = sessionHandle
            if (h != 0L) NativeBridge.nativeRequestKeyframe(h)
        }

        buildUi()
        enterImmersive()
        registerSessionNetworkWatcher()
        if (DebugLog.isVpnActive(this) && !isOnWifiOrEthernet()) {
            toast(tr("检测到已开启 VPN/代理，若直连失败请在代理中将 UU Lite 设为绕过", "VPN/Proxy active — add UU Lite to VPN bypass if P2P fails"))
        }
        // Preserve the direct tunnel across retries. Old relay preferences are ignored.
        val needColdStartEt = peerVirtualIp.isNotEmpty() && !AndroidEtManager.isRunning() &&
            cfg.lastSelfVip.isNotEmpty() && cfg.lastEtNetwork.isNotEmpty()
        if (needColdStartEt) {
            statusBanner.visibility = View.VISIBLE
            statusBanner.text = tr("正在直连 $peerName...", "Connecting directly to $peerName...")
            bgExec.execute {
                AndroidEtManager.ensureStarted(
                    applicationContext, cfg.lastSelfVip, cfg.deviceName(), cfg.lastEtNetwork,
                    cfg.lastEtSecret, cfg.lastEtServer, cfg.quicPort, listOf(peerVirtualIp)
                )
                AndroidEtManager.waitUntilReady(peerVirtualIp, 2600L)
                uiHandler.post {
                    if (!userClosing) startSession(viewOnly)
                }
            }
        } else {
            startSession(viewOnly)
        }
    }

    private fun tr(zh: String, en: String): String = cfg.t(zh, en)

    private fun enterImmersive() {
        WindowCompat.setDecorFitsSystemWindows(window, false)
        val ctrl = WindowInsetsControllerCompat(window, rootLayout)
        ctrl.hide(WindowInsetsCompat.Type.systemBars())
        ctrl.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
    }

    private fun dp(v: Int): Int = UiKit.dp(this, v)

    private fun registerSessionNetworkWatcher() {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        connectivityMgr = cm
        // Seed BEFORE registering so initial onAvailable never falsely restarts the session!
        lastNetHandle = cm.activeNetwork?.networkHandle ?: 0L
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val h = network.networkHandle
                if (lastNetHandle == 0L) {
                    lastNetHandle = h
                    return
                }
                if (h == lastNetHandle || userClosing) return
                lastNetHandle = h
                // Genuine Wi-Fi <-> 5G network handoff: clear route cache & per-session skips and recycle EasyTier.
                try { NativeBridge.nativeClearRouteCache() } catch (_: Throwable) {}
                reconnectAttempts = 0
                scheduleAutoReconnect(
                    reason = "检测到网络切换，正在热切换链路重连...",
                    restartEt = peerVirtualIp.isNotEmpty(),
                    delayMs = 500L
                )
            }
        }
        netCallback = cb
        try { cm.registerDefaultNetworkCallback(cb) } catch (_: Throwable) {}
    }

    private fun unregisterSessionNetworkWatcher() {
        val cm = connectivityMgr
        val cb = netCallback
        if (cm != null && cb != null) {
            try { cm.unregisterNetworkCallback(cb) } catch (_: Throwable) {}
        }
        netCallback = null
    }

    private fun isOnWifiOrEthernet(): Boolean {
        val cm = connectivityMgr ?: (getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager)
            ?: return true
        val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return true
        return caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
    }

    private fun isPrivateLanAddr(addr: String): Boolean {
        val host = addr.substringBefore(':').trim()
        if (host.startsWith("192.168.") || host.startsWith("10.")) return true
        if (host.startsWith("172.")) {
            val second = host.split('.').getOrNull(1)?.toIntOrNull() ?: return false
            return second in 16..31
        }
        return false
    }

    private fun computeEffectiveRoutes(): Pair<String, String> {
        val overlay = AndroidEtManager.overlayQuicAddr(peerVirtualIp)
        if (peerLanAddr.isEmpty() && peerIpv6Addr.isEmpty() && overlay.isEmpty()) {
            return primaryAddr to fallbackAddr
        }
        val onLanCapable = isOnWifiOrEthernet()
        val candidates = mutableListOf<String>()
        // Skip RFC1918 private LAN IPs while on pure 5G cellular to avoid pointless timeouts.
        if (peerLanAddr.isNotEmpty() && (onLanCapable || !isPrivateLanAddr(peerLanAddr))) {
            candidates.add(peerLanAddr)
        }
        if (peerIpv6Addr.isNotEmpty()) {
            candidates.add(peerIpv6Addr)
        }
        if (overlay.isNotEmpty()) candidates.add(overlay)
        if (candidates.isEmpty()) {
            if (primaryAddr.isNotEmpty()) candidates.add(primaryAddr)
            if (fallbackAddr.isNotEmpty()) candidates.add(fallbackAddr)
        }
        val uniq = candidates.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
        return when (uniq.size) {
            0 -> "" to ""
            1 -> uniq[0] to ""
            else -> uniq[0] to uniq.drop(1).joinToString(",")
        }
    }

    private fun scheduleAutoReconnect(reason: String, restartEt: Boolean, delayMs: Long) {
        if (userClosing) return
        pendingReconnectRunnable?.let { uiHandler.removeCallbacks(it) }
        val r = Runnable {
            if (userClosing) return@Runnable
            statusBanner.visibility = View.VISIBLE
            statusBanner.text = reason
            stopSession()
            decoder.resetForReconnect()
            val mustRestartEt = peerVirtualIp.isNotEmpty() && (restartEt || !AndroidEtManager.isRunning())
            if (mustRestartEt) {
                bgExec.execute {
                    AndroidEtManager.restart()
                    AndroidEtManager.waitUntilReady(peerVirtualIp, 2600L)
                    uiHandler.post {
                        if (!userClosing) startSession(viewOnly)
                    }
                }
            } else {
                startSession(viewOnly)
            }
        }
        pendingReconnectRunnable = r
        uiHandler.postDelayed(r, delayMs)
    }

    private fun buildUi() {
        rootLayout = FrameLayout(this).apply {
            setBackgroundColor(Color.parseColor("#080B12"))
        }

        videoHolder = FrameLayout(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
                Gravity.CENTER
            )
        }
        surfaceView = SurfaceView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            holder.addCallback(this@ViewerActivity)
        }
        drawView = WatchDrawView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            setOnTouchListener { _, ev ->
                if (ev.isFromSource(android.view.InputDevice.SOURCE_MOUSE)) handleMouse(ev)
                else handleCanvasTouch(ev)
            }
            setOnGenericMotionListener { _, ev -> handleMouse(ev) }
            setOnHoverListener { _, ev -> handleMouse(ev) }
        }
        videoHolder.addView(surfaceView)
        videoHolder.addView(drawView)
        rootLayout.addView(videoHolder)

        imeInput = EditText(this).apply {
            layoutParams = FrameLayout.LayoutParams(1, 1)
            alpha = 0f
            isFocusable = true
            isFocusableInTouchMode = true
            addTextChangedListener(object : TextWatcher {
                private var busy = false
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                    if (busy || viewOnly || sessionHandle == 0L || s == null) return
                    if (count > 0) {
                        val added = s.subSequence(start, start + count).toString()
                        val hasNonAscii = added.any { it.code > 127 }
                        if (hasNonAscii) {
                            NativeBridge.nativeSendClipboard(sessionHandle, added)
                            uiHandler.postDelayed({
                                if (sessionHandle != 0L && !viewOnly) {
                                    KeyMapper.sendCombo(sessionHandle, "ctrl_v")
                                }
                            }, 60L)
                        } else {
                            for (ch in added) {
                                KeyMapper.mapChar(ch)?.let { KeyMapper.sendTap(sessionHandle, it) }
                            }
                        }
                    }
                    if (s.length > 24) {
                        busy = true
                        setText("")
                        busy = false
                    }
                }
                override fun afterTextChanged(s: Editable?) {}
            })
            setOnKeyListener { _, keyCode, event ->
                if (viewOnly || sessionHandle == 0L) return@setOnKeyListener false
                val wk = KeyMapper.mapAndroidKeyCode(keyCode) ?: return@setOnKeyListener false
                if (event.action == KeyEvent.ACTION_DOWN) {
                    NativeBridge.nativeSendKey(sessionHandle, wk.vk, wk.scan, true)
                    return@setOnKeyListener true
                } else if (event.action == KeyEvent.ACTION_UP) {
                    NativeBridge.nativeSendKey(sessionHandle, wk.vk, wk.scan, false)
                    return@setOnKeyListener true
                }
                false
            }
        }
        rootLayout.addView(imeInput)

        rootLayout.isMotionEventSplittingEnabled = true
        buildFloatingMouseControls()
        floatingPad = FloatingKeyPad(this, ::tr) { index, key, down ->
            if (!viewOnly && sessionHandle != 0L) dispatchRemoteKey(-100 - index, key, down)
        }
        rootLayout.addView(floatingPad, FrameLayout.LayoutParams(-1, -1))

        watchTopBanner = UiKit.label(
            this,
            tr("当前为观看模式 · 点击右侧「操作」切换控制", "Watch Mode · Open Menu to Switch to Control"),
            11.5f,
            Color.parseColor("#1E293B"),
            bold = true,
            gravity = Gravity.CENTER
        ).apply {
            isClickable = false
            isFocusable = false
            setPadding(dp(14), dp(7), dp(14), dp(7))
            background = UiKit.roundedBg(this@ViewerActivity, Color.argb(238, 255, 255, 255), 14f)
            visibility = View.GONE
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.TOP or Gravity.CENTER_HORIZONTAL
            ).apply { topMargin = dp(10) }
        }
        rootLayout.addView(watchTopBanner)

        statusBanner = UiKit.label(this, "正在连接 $peerName...", 13.5f, Color.WHITE, maxLines = 2, gravity = Gravity.CENTER).apply {
            setPadding(dp(18), dp(10), dp(18), dp(10))
            background = UiKit.roundedBg(this@ViewerActivity, Color.argb(225, 15, 23, 42), 14f)
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER
            )
        }
        rootLayout.addView(statusBanner)

        buildRightVerticalDock()
        buildWatchModeDock()
        buildControlDrawer()

        keyboardPanel = PcKeyboardPanel(
            this,
            onSendCombo = { combo ->
                if (!viewOnly && sessionHandle != 0L) KeyMapper.sendCombo(sessionHandle, combo)
            },
            onSendKey = { wk, c, s, a, w ->
                if (!viewOnly && sessionHandle != 0L) KeyMapper.sendWithModifiers(sessionHandle, wk, c, s, a, w)
            },
            onShowIme = { showSoftIme() },
            onHideIme = { hideSoftIme() },
            onClose = {
                hideKeyboardPanelAnimated()
                enterImmersive()
            }
        ).apply {
            visibility = View.GONE
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.BOTTOM
            )
        }
        rootLayout.addView(keyboardPanel)

        setContentView(rootLayout)
        rootLayout.post {
            updateVideoLayout()
            positionDefaultMouseButtons()
        }
        updateUiModes()
    }

    // =========================================================================
    // Floating Draggable Virtual Mouse Buttons
    // =========================================================================
    private fun buildFloatingMouseControls() {
        mouseOverlay = FrameLayout(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        }

        btnMouseLeft = makeVirtualMouseCircle(R.drawable.ic_mouse_left, 54, 54, 27f)
        btnMouseRight = makeVirtualMouseCircle(R.drawable.ic_mouse_right, 54, 54, 27f)
        btnMouseScroll = makeVirtualMouseCircle(R.drawable.ic_mouse_scroll, 46, 76, 23f)

        attachMouseClickOrDrag(btnMouseLeft, buttonCode = 0)
        attachMouseClickOrDrag(btnMouseRight, buttonCode = 1)
        attachScrollWheelHandler(btnMouseScroll)

        mouseOverlay.addView(btnMouseLeft)
        mouseOverlay.addView(btnMouseRight)
        mouseOverlay.addView(btnMouseScroll)
        rootLayout.addView(mouseOverlay)
    }

    private fun makeVirtualMouseCircle(@DrawableRes icon: Int, wDp: Int, hDp: Int, radiusDp: Float): FrameLayout {
        return FrameLayout(this).apply {
            background = UiKit.roundedBg(
                this@ViewerActivity,
                Color.argb(195, 226, 232, 240),
                radiusDp,
                Color.argb(170, 255, 255, 255),
                1.5f
            )
            elevation = dp(4).toFloat()
            layoutParams = FrameLayout.LayoutParams(dp(wDp), dp(hDp))
            addView(ImageView(this@ViewerActivity).apply {
                setImageResource(icon)
                scaleType = ImageView.ScaleType.FIT_CENTER
                layoutParams = FrameLayout.LayoutParams(dp(wDp - 18), dp(hDp - 18), Gravity.CENTER)
            })
        }
    }

    private fun positionDefaultMouseButtons() {
        if (mouseButtonsPositioned) return
        val rw = rootLayout.width
        val rh = rootLayout.height
        if (rw <= 0 || rh <= 0) return
        mouseButtonsPositioned = true
        btnMouseLeft.x = (rw * 0.42f)
        btnMouseLeft.y = (rh - dp(82)).toFloat()
        btnMouseRight.x = (rw * 0.42f + dp(68))
        btnMouseRight.y = (rh - dp(82)).toFloat()
        btnMouseScroll.x = (rw - dp(126)).toFloat()
        btnMouseScroll.y = (rh * 0.42f)
    }

    private fun attachMouseClickOrDrag(view: FrameLayout, buttonCode: Int) {
        var downRawX = 0f
        var downRawY = 0f
        var origX = 0f
        var origY = 0f
        var draggingButton = false
        var pressedRemote = false

        view.setOnTouchListener { v, ev ->
            val handle = sessionHandle
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    downRawX = ev.rawX
                    downRawY = ev.rawY
                    origX = v.x
                    origY = v.y
                    draggingButton = false
                    v.scaleX = 0.93f
                    v.scaleY = 0.93f
                    if (!viewOnly && handle != 0L) {
                        pressedRemote = true
                        if (buttonCode == 0) leftBtnHeld = true else rightBtnHeld = true
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                        NativeBridge.nativeSendMouseButton(handle, buttonCode, true)
                    }
                    true
                }
                MotionEvent.ACTION_MOVE -> {
                    val dx = ev.rawX - downRawX
                    val dy = ev.rawY - downRawY
                    if (!draggingButton && hypot(dx.toDouble(), dy.toDouble()) > dp(16)) {
                        draggingButton = true
                        if (pressedRemote && handle != 0L) {
                            pressedRemote = false
                            if (buttonCode == 0) leftBtnHeld = false else rightBtnHeld = false
                            NativeBridge.nativeSendMouseButton(handle, buttonCode, false)
                        }
                    }
                    if (draggingButton) {
                        v.x = (origX + dx).coerceIn(dp(8).toFloat(), (rootLayout.width - v.width - dp(70)).toFloat())
                        v.y = (origY + dy).coerceIn(dp(8).toFloat(), (rootLayout.height - v.height - dp(8)).toFloat())
                    }
                    true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    v.scaleX = 1f
                    v.scaleY = 1f
                    if (pressedRemote && handle != 0L) {
                        pressedRemote = false
                        if (buttonCode == 0) leftBtnHeld = false else rightBtnHeld = false
                        NativeBridge.nativeSendMouseButton(handle, buttonCode, false)
                    }
                    true
                }
                else -> false
            }
        }
    }

    private fun attachScrollWheelHandler(view: FrameLayout) {
        var lastRawY = 0f
        var downRawX = 0f
        var downRawY = 0f
        var origX = 0f
        var origY = 0f
        var movingWidget = false

        view.setOnTouchListener { v, ev ->
            val handle = sessionHandle
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    downRawX = ev.rawX
                    downRawY = ev.rawY
                    lastRawY = ev.rawY
                    origX = v.x
                    origY = v.y
                    movingWidget = false
                    v.scaleX = 0.95f
                    v.scaleY = 0.95f
                    true
                }
                MotionEvent.ACTION_MOVE -> {
                    val totalDx = ev.rawX - downRawX
                    val totalDy = ev.rawY - downRawY
                    if (!movingWidget && abs(totalDx) > dp(24) && abs(totalDx) > abs(totalDy) * 1.5f) {
                        movingWidget = true
                    }
                    if (movingWidget) {
                        v.x = (origX + totalDx).coerceIn(dp(8).toFloat(), (rootLayout.width - v.width - dp(70)).toFloat())
                        v.y = (origY + totalDy).coerceIn(dp(8).toFloat(), (rootLayout.height - v.height - dp(8)).toFloat())
                    } else if (!viewOnly && handle != 0L) {
                        val step = ev.rawY - lastRawY
                        if (abs(step) >= dp(5)) {
                            lastRawY = ev.rawY
                            val delta = (-step / dp(8) * 120f).toInt().coerceIn(-360, 360)
                            if (delta != 0) NativeBridge.nativeSendMouseWheel(handle, 0, delta)
                        }
                    }
                    true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    v.scaleX = 1f
                    v.scaleY = 1f
                    true
                }
                else -> false
            }
        }
    }

    // =========================================================================
    // Right Vertical Slim Action Dock (Crisp 1-line DIP-locked labels)
    // =========================================================================
    private fun buildRightVerticalDock() {
        rightDock = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(UiKit.DOCK_BG)
            setPadding(dp(4), dp(10), dp(4), dp(10))
            layoutParams = FrameLayout.LayoutParams(
                dp(62),
                FrameLayout.LayoutParams.MATCH_PARENT,
                Gravity.END
            )
        }
        rightDock.addView(makeDockButton(R.drawable.ic_sliders, tr("操作", "Menu")) {
            openDrawer(DrawerPage.MAIN)
        })
        rightDock.addView(makeDockButton(R.drawable.ic_keyboard, tr("键盘", "Keys")) {
            if (viewOnly) {
                toast(tr("当前为观看模式，不可输入键盘", "Keyboard disabled in Watch Mode"))
            } else {
                closeDrawer()
                if (keyboardPanel.visibility == View.VISIBLE) {
                    hideKeyboardPanelAnimated()
                } else {
                    showKeyboardPanelAnimated(1)
                }
            }
        })
        rightDock.addView(makeDockButton(R.drawable.ic_desktop, tr("桌面", "Home")) {
            if (!viewOnly && sessionHandle != 0L) KeyMapper.sendCombo(sessionHandle, "win_d")
        })
        rightDock.addView(makeDockButton(R.drawable.ic_windows_all, tr("多窗口", "Tasks")) {
            if (!viewOnly && sessionHandle != 0L) KeyMapper.sendCombo(sessionHandle, "win_tab")
        })
        rightDock.addView(FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(42), dp(28)).apply { topMargin = dp(4) }
            addView(UiKit.iconView(this@ViewerActivity, R.drawable.ic_chevron_right, 16, Color.parseColor("#94A3B8")).apply {
                layoutParams = FrameLayout.LayoutParams(dp(16), dp(16), Gravity.CENTER)
            })
            setOnClickListener {
                dockHidden = true
                updateUiModes()
            }
        })
        rootLayout.addView(rightDock)

        dockExpandPill = FrameLayout(this).apply {
            background = UiKit.roundedBg(this@ViewerActivity, Color.argb(185, 22, 25, 32), 14f, Color.argb(70, 255, 255, 255), 1f)
            layoutParams = FrameLayout.LayoutParams(dp(26), dp(54), Gravity.END or Gravity.CENTER_VERTICAL).apply {
                marginEnd = dp(4)
            }
            addView(UiKit.iconView(this@ViewerActivity, R.drawable.ic_back, 15, Color.WHITE).apply {
                layoutParams = FrameLayout.LayoutParams(dp(15), dp(15), Gravity.CENTER)
            })
            setOnClickListener {
                dockHidden = false
                updateUiModes()
            }
        }
        rootLayout.addView(dockExpandPill)
    }

    private fun makeDockButton(@DrawableRes icon: Int, label: String, onClick: () -> Unit): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setPadding(dp(2), dp(8), dp(2), dp(8))
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f)
            addView(UiKit.iconView(this@ViewerActivity, icon, 21, Color.WHITE))
            addView(UiKit.label(this@ViewerActivity, label, 10.5f, Color.parseColor("#E2E8F0"), gravity = Gravity.CENTER).apply {
                setPadding(0, dp(5), 0, 0)
            })
            UiKit.attachPressAnim(this, 0.90f)
            setOnClickListener { onClick() }
        }
    }

    // =========================================================================
    // Right-Side Dark Control Drawer (Scrollable Quick Row + Clean Alignment)
    // =========================================================================
    private fun buildControlDrawer() {
        drawerBackdrop = FrameLayout(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            setBackgroundColor(Color.argb(75, 0, 0, 0))
            visibility = View.GONE
            isClickable = true
            setOnClickListener { closeDrawer() }
        }

        drawerCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(UiKit.DRAWER_BG)
            isClickable = true
            layoutParams = FrameLayout.LayoutParams(
                dp(312),
                FrameLayout.LayoutParams.MATCH_PARENT,
                Gravity.END
            ).apply { marginEnd = dp(62) }
        }
        drawerBackdrop.addView(drawerCard)
        rootLayout.addView(drawerBackdrop)
    }

    private fun showKeyboardPanelAnimated(tab: Int) {
        releaseInput()
        keyboardPanel.openTab(tab)
        keyboardPanel.visibility = View.VISIBLE
        keyboardPanel.alpha = 0f
        keyboardPanel.translationY = dp(180).toFloat()
        keyboardPanel.animate().cancel()
        keyboardPanel.animate().alpha(1f).translationY(0f).setDuration(220L)
            .setInterpolator(UiKit.EASE_OUT).start()
    }

    private fun hideKeyboardPanelAnimated() {
        if (keyboardPanel.visibility != View.VISIBLE) return
        hideSoftIme()
        keyboardPanel.animate().cancel()
        keyboardPanel.animate().alpha(0f).translationY(dp(160).toFloat()).setDuration(170L)
            .setInterpolator(UiKit.EASE_OUT).withEndAction {
                keyboardPanel.visibility = View.GONE
                keyboardPanel.translationY = 0f
                keyboardPanel.alpha = 1f
            }.start()
    }

    private fun openDrawer(page: DrawerPage) {
        releaseInput()
        hideKeyboardPanelAnimated()
        floatingPad.edit(false)
        drawerPage = page
        val wasClosed = !drawerOpen
        drawerOpen = true
        (drawerCard.layoutParams as FrameLayout.LayoutParams).marginEnd = if (dockHidden) 0 else dp(62)
        renderDrawerPage(if (wasClosed) 0 else 1)
        if (wasClosed) {
            drawerBackdrop.visibility = View.VISIBLE
            drawerBackdrop.alpha = 0f
            drawerCard.translationX = dp(312).toFloat()
            drawerBackdrop.animate().cancel()
            drawerCard.animate().cancel()
            drawerBackdrop.animate().alpha(1f).setDuration(200L).setInterpolator(UiKit.EASE_OUT).start()
            drawerCard.animate().translationX(0f).setDuration(240L).setInterpolator(UiKit.EASE_OUT).start()
        }
    }

    private fun closeDrawer() {
        if (!drawerOpen && drawerBackdrop.visibility != View.VISIBLE) return
        drawerOpen = false
        drawerBackdrop.animate().cancel()
        drawerCard.animate().cancel()
        drawerCard.animate().translationX(dp(312).toFloat()).setDuration(190L)
            .setInterpolator(UiKit.EASE_OUT).start()
        drawerBackdrop.animate().alpha(0f).setDuration(190L)
            .setInterpolator(UiKit.EASE_OUT).withEndAction {
                if (!drawerOpen) {
                    drawerBackdrop.visibility = View.GONE
                    drawerBackdrop.alpha = 1f
                    drawerCard.translationX = 0f
                }
            }.start()
    }

    private fun renderDrawerPage(slideDir: Int = 0) {
        drawerStatsTv = null
        drawerNetSubTv = null
        drawerCard.removeAllViews()
        val scroll = ScrollView(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
            isVerticalScrollBarEnabled = false
        }
        val body = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(14), dp(14), dp(22))
        }

        when (drawerPage) {
            DrawerPage.MAIN -> buildDrawerMain(body)
            DrawerPage.DISPLAY -> buildDrawerDisplay(body)
            DrawerPage.SECURITY -> buildDrawerSecurity(body)
            DrawerPage.MORE -> buildDrawerMore(body)
            DrawerPage.SYSTEM -> buildDrawerSystem(body)
        }
        scroll.addView(body)
        drawerCard.addView(scroll)
        if (slideDir != 0) {
            scroll.alpha = 0f
            scroll.translationX = (slideDir * dp(28)).toFloat()
            scroll.animate().alpha(1f).translationX(0f).setDuration(185L)
                .setInterpolator(UiKit.EASE_OUT).start()
        }
    }

    private fun buildDrawerHeader(parent: LinearLayout, title: String) {
        val bar = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(38)).apply {
                bottomMargin = dp(10)
            }
        }
        bar.addView(FrameLayout(this).apply {
            layoutParams = FrameLayout.LayoutParams(dp(36), dp(36), Gravity.START or Gravity.CENTER_VERTICAL)
            addView(UiKit.iconView(this@ViewerActivity, R.drawable.ic_back, 20, Color.WHITE).apply {
                layoutParams = FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER)
            })
            setOnClickListener {
                drawerPage = DrawerPage.MAIN
                renderDrawerPage(-1)
            }
        })
        bar.addView(UiKit.label(this, title, 15.5f, Color.WHITE, bold = true, gravity = Gravity.CENTER).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER
            )
        })
        parent.addView(bar)
    }

    private fun buildDrawerMain(body: LinearLayout) {
        // Horizontally scrollable quick-action tiles (matching recording 00:01-00:02; zero CJK wrap misalignment!)
        val topScroll = HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = dp(14)
            }
        }
        val topRow = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        topRow.addView(makeQuickTile(R.drawable.ic_exit, tr("退出远控", "Exit"), false) { exitViewerCleanly() })
        topRow.addView(makeQuickTile(R.drawable.ic_rotate, tr("旋转屏幕", "Rotate"), isPortrait) {
            isPortrait = !isPortrait
            requestedOrientation = if (isPortrait) {
                ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
            } else {
                ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            }
            renderDrawerPage()
        })
        topRow.addView(makeQuickTile(
            if (audio.enabled) R.drawable.ic_sound_on else R.drawable.ic_sound_off,
            tr("声音", "Audio"),
            audio.enabled
        ) {
            audio.enabled = !audio.enabled
            if (sessionHandle != 0L) NativeBridge.nativeSetAudio(sessionHandle, audio.enabled)
            renderDrawerPage()
        })
        topRow.addView(makeQuickTile(R.drawable.ic_eye, tr("仅观看", "Watch"), viewOnly) {
            toggleWatchMode()
            renderDrawerPage()
        })
        topRow.addView(makeQuickTile(R.drawable.ic_fit, tr("全屏窗口", "Fill"), fillScreen) {
            fillScreen = !fillScreen
            updateVideoLayout()
            renderDrawerPage()
        })
        topScroll.addView(topRow)
        body.addView(topScroll)

        body.addView(UiKit.label(this, tr("操作", "Input"), 12f, Color.parseColor("#94A3B8")).apply {
            setPadding(dp(2), 0, 0, dp(8))
        })
        val opCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            setPadding(dp(10), dp(10), dp(10), dp(10))
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = dp(12)
            }
        }
        val seg = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            background = UiKit.roundedBg(this@ViewerActivity, Color.parseColor("#1D2028"), 10f)
            setPadding(dp(3), dp(3), dp(3), dp(3))
        }
        seg.addView(makeSegmentBtn(tr("屏幕触控", "Touch"), !trackpadMode) {
            releaseInput()
            trackpadMode = false; cfg.trackpadMode = false; updateUiModes(); renderDrawerPage()
        })
        seg.addView(makeSegmentBtn(tr("鼠标指针", "Trackpad"), trackpadMode) {
            releaseInput()
            trackpadMode = true; cfg.trackpadMode = true; updateUiModes(); renderDrawerPage()
        })
        opCard.addView(seg)
        val padEnabled = mappings.getBoolean("pad_enabled", false)
        opCard.addView(makeDrawerSwitchRow(tr("悬浮按键", "Floating keys"), padEnabled) { checked ->
            releaseInput()
            mappings.edit().putBoolean("pad_enabled", checked).apply()
            updateUiModes()
            renderDrawerPage()
        })
        if (padEnabled) {
            opCard.addView(makeDrawerNavRow(R.drawable.ic_display, tr("编辑悬浮键", "Edit keys"),
                tr("移动 / 改绑", "Move / Bind")) {
                closeDrawer()
                floatingPad.edit(true)
            })
            opCard.addView(makeDrawerNavRow(R.drawable.ic_info, tr("重置按键位置", "Reset positions"),
                tr("当前方向", "Current layout")) { floatingPad.resetPositions() })
        }
        opCard.addView(TextView(this).apply {
            text = tr("轻点左键 · 长按或双指轻点右键 · 指针模式双击按住拖动 · 双指滚动或捏合缩放 · 放大后双指平移",
                "Tap to click · Hold or two-finger tap for right-click · Double tap and drag on trackpad · Scroll or pinch with two fingers · Pan when zoomed")
            textSize = 12f
            setPadding(dp(14), dp(10), dp(14), dp(4))
            setTextColor(Color.parseColor("#94A3B8"))
        })
        for ((key, label) in listOf(
            "three" to tr("三指轻点", "Three-finger tap"),
            "volume_up" to tr("音量加", "Volume up"),
            "volume_down" to tr("音量减", "Volume down")
        )) {
            val selected = shortcuts.indexOf(mapping(key)).coerceAtLeast(0)
            opCard.addView(makeDrawerNavRow(R.drawable.ic_info, label, shortcutNames[selected]) {
                AlertDialog.Builder(this).setTitle(label)
                    .setSingleChoiceItems(shortcutNames.toTypedArray(), selected) { dialog, index ->
                        mappings.edit().putString(key, shortcuts[index]).apply()
                        dialog.dismiss()
                        renderDrawerPage()
                    }.show()
            })
        }
        if (watchZoom > 1f) {
            opCard.addView(makeDrawerNavRow(R.drawable.ic_display, tr("重置缩放", "Reset zoom"), "100%") {
                resetWatchZoom()
                renderDrawerPage()
            })
        }

        opCard.addView(makeDrawerSwitchRow(tr("显示鼠标按键", "Mouse Buttons"), showMouseButtons) { checked ->
            showMouseButtons = checked; cfg.showMouseButtons = checked; updateUiModes()
        }.apply {
            (layoutParams as LinearLayout.LayoutParams).topMargin = dp(6)
        })
        body.addView(opCard)

        val navCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = dp(12)
            }
        }
        navCard.addView(makeDrawerNavRow(R.drawable.ic_display, tr("显示", "Display"), "${targetFps}fps · ${targetKbps / 1000}M") {
            drawerPage = DrawerPage.DISPLAY; renderDrawerPage(1)
        })
        navCard.addView(makeDrawerDivider())
        navCard.addView(makeDrawerNavRow(R.drawable.ic_shield, tr("安全", "Security"), if (privacyEnabled) tr("防窥中", "Privacy On") else "") {
            drawerPage = DrawerPage.SECURITY; renderDrawerPage(1)
        })
        navCard.addView(makeDrawerDivider())
        val moreRow = makeDrawerNavRow(R.drawable.ic_grid_more, tr("更多", "More"), if (liveRttMs > 0) "${liveRttMs} ms" else "") {
            drawerPage = DrawerPage.MORE; renderDrawerPage(1)
        }
        drawerStatsTv = moreRow.findViewWithTag("trailing")
        navCard.addView(moreRow)
        body.addView(navCard)

        val sysCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
        }
        sysCard.addView(makeDrawerNavRow(R.drawable.ic_terminal, tr("系统快捷操作", "System Actions"), "") {
            drawerPage = DrawerPage.SYSTEM; renderDrawerPage(1)
        })
        body.addView(sysCard)
    }

    private fun buildDrawerDisplay(body: LinearLayout) {
        buildDrawerHeader(body, "显示")

        body.addView(UiKit.label(this, "帧率与画质", 12f, Color.parseColor("#94A3B8")).apply {
            setPadding(dp(2), 0, 0, dp(8))
        })

        val fpsCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            setPadding(dp(10), dp(10), dp(10), dp(10))
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = dp(12)
            }
        }
        val fpsRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            background = UiKit.roundedBg(this@ViewerActivity, Color.parseColor("#1D2028"), 10f)
            setPadding(dp(3), dp(3), dp(3), dp(3))
        }
        for (f in listOf(30, 60, 90, 144)) {
            fpsRow.addView(makeSegmentBtn("${f}帧", targetFps == f) {
                targetFps = f; cfg.fps = f; applyLiveStreamParams(); renderDrawerPage()
            })
        }
        fpsCard.addView(fpsRow)

        val qRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(10)
            }
        }
        val presets = listOf("自动" to 6000, "高清" to 12000, "超清" to 20000, "原画" to 30000)
        presets.forEachIndexed { idx, (name, kbps) ->
            val active = targetKbps == kbps
            val tile = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                gravity = Gravity.CENTER
                setPadding(dp(4), dp(8), dp(4), dp(8))
                background = UiKit.roundedBg(this@ViewerActivity, if (active) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD_ALT, 9f)
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = if (idx == presets.lastIndex) 0 else dp(5)
                }
                setOnClickListener {
                    targetKbps = kbps; cfg.kbps = kbps; applyLiveStreamParams(); renderDrawerPage()
                }
            }
            tile.addView(UiKit.label(this, name, 12.5f, Color.WHITE, bold = active, gravity = Gravity.CENTER))
            tile.addView(UiKit.label(this, "${kbps / 1000}M", 10.5f, Color.parseColor("#CBD5E1"), gravity = Gravity.CENTER).apply {
                setPadding(0, dp(3), 0, 0)
            })
            qRow.addView(tile)
        }
        fpsCard.addView(qRow)

        val estMbPerMin = (targetKbps / 8.0 * 60.0 / 1024.0).toInt()
        fpsCard.addView(UiKit.label(this, "预估流量：约 $estMbPerMin MB/分钟 · 编码 $activeCodecLabel", 11f, Color.parseColor("#94A3B8"), maxLines = 2).apply {
            setPadding(dp(2), dp(9), dp(2), dp(2))
        })
        body.addView(fpsCard)

        body.addView(UiKit.label(this, "多显示屏管理", 12f, Color.parseColor("#94A3B8")).apply {
            setPadding(dp(2), 0, 0, dp(8))
        })
        val monCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            setPadding(dp(10), dp(10), dp(10), dp(10))
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = dp(12)
            }
        }
        val dispList = if (displays.isNotEmpty()) displays else listOf(RemoteDisplay(0, "主显示器 1", srcW, srcH))
        val monScroll = HorizontalScrollView(this).apply { isHorizontalScrollBarEnabled = false }
        val monChips = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        for (d in dispList) {
            val active = d.index == activeMonitorIdx
            monChips.addView(UiKit.label(
                this,
                "显示器 ${d.index + 1}",
                12.5f,
                Color.WHITE,
                bold = active,
                gravity = Gravity.CENTER
            ).apply {
                minWidth = dp(82)
                setPadding(dp(12), dp(9), dp(12), dp(9))
                background = UiKit.roundedBg(this@ViewerActivity, if (active) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD_ALT, 9f)
                layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                    marginEnd = dp(6)
                }
                setOnClickListener {
                    activeMonitorIdx = d.index
                    if (sessionHandle != 0L) NativeBridge.nativeSelectMonitor(sessionHandle, d.index)
                    renderDrawerPage()
                }
            })
        }
        monScroll.addView(monChips)
        monCard.addView(monScroll)
        monCard.addView(UiKit.label(this, "当前分辨率：${srcW} × ${srcH}", 12f, Color.parseColor("#CBD5E1")).apply {
            setPadding(dp(2), dp(10), dp(2), dp(2))
        })
        body.addView(monCard)

        val optCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            setPadding(dp(12), dp(6), dp(12), dp(6))
        }
        optCard.addView(makeDrawerSwitchRow("H.265 (HEVC) 优先", preferHevc) { on ->
            preferHevc = on; cfg.preferHevc = on
            if (sessionHandle != 0L) NativeBridge.nativeSetPreferCodec(sessionHandle, on)
        })
        optCard.addView(makeDrawerDivider())
        optCard.addView(makeDrawerSwitchRow("自适应防遮挡", cfg.avoidCutout) { on ->
            cfg.avoidCutout = on; updateVideoLayout()
        })
        body.addView(optCard)
    }

    private fun buildDrawerSecurity(body: LinearLayout) {
        buildDrawerHeader(body, "安全")
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            setPadding(dp(12), dp(6), dp(12), dp(6))
        }
        card.addView(makeDrawerSwitchRow("被控端防窥模式（隐私屏）", privacyEnabled) { on ->
            if (viewOnly) {
                toast("观看模式不可切换隐私屏")
                renderDrawerPage()
            } else if (sessionHandle != 0L) {
                privacyEnabled = on
                NativeBridge.nativeSetPrivacyScreen(sessionHandle, on)
            }
        })
        card.addView(makeDrawerDivider())
        card.addView(makeDrawerSwitchRow("同步剪贴板", cfg.syncClipboard) { on ->
            cfg.syncClipboard = on
            if (on) pushAndroidClipboardToHost()
        })
        card.addView(makeDrawerDivider())
        card.addView(makeDrawerSwitchRow("远程结束后，被控端锁屏", cfg.lockOnExit) { on ->
            cfg.lockOnExit = on
        })
        body.addView(card)
    }

    private fun buildDrawerMore(body: LinearLayout) {
        buildDrawerHeader(body, tr("更多", "More"))

        if (DebugLog.isVpnActive(this)) {
            val vpnCard = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                background = UiKit.roundedBg(
                    this@ViewerActivity,
                    Color.argb(48, 245, 158, 11),
                    12f,
                    Color.argb(140, 245, 158, 11),
                    1f
                )
                setPadding(dp(12), dp(10), dp(12), dp(10))
                layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                    bottomMargin = dp(12)
                }
                setOnClickListener { DebugLog.openVpnSettings(this@ViewerActivity) }
            }
            vpnCard.addView(UiKit.label(
                this,
                tr("检测到 VPN / 代理已开启", "VPN / Proxy Detected"),
                12.5f,
                Color.parseColor("#FCD34D"),
                bold = true
            ))
            vpnCard.addView(UiKit.label(
                this,
                tr("代理可能阻塞 IPv6/P2P 导致延迟波动或断连，点此打开 VPN 设置将 UU Lite 设为绕过。", "Proxy may block IPv6/P2P. Tap to open VPN settings and bypass UU Lite."),
                11f,
                Color.parseColor("#FDE68A"),
                maxLines = 3
            ).apply { setPadding(0, dp(4), 0, 0) })
            body.addView(vpnCard)
        }

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = dp(12)
            }
        }

        // Network status row with crisp right RTT + clean subtitle (ZERO overlap!)
        val netWrap = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(13), dp(14), dp(13))
        }
        val netTop = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        netTop.addView(UiKit.iconView(this, R.drawable.ic_info, 18, Color.parseColor("#E2E8F0")).apply {
            (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(10)
        })
        netTop.addView(UiKit.label(this, tr("网络状态", "Network"), 14f, Color.WHITE).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        })
        val rttPill = UiKit.label(this, "${liveRttMs} ms", 12f, Color.parseColor("#93C5FD"), bold = true)
        drawerStatsTv = rttPill
        netTop.addView(rttPill)
        netWrap.addView(netTop)

        val mbps = String.format("%.1f", liveKbps / 1000.0)
        val connectionNote = activeLink.ifEmpty { tr("纯 P2P", "Pure P2P") }
        val subTv = UiKit.label(
            this,
            "${liveFps} fps · ${mbps} Mbps · $connectionNote · $activeCodecLabel",
            11.5f,
            Color.parseColor("#94A3B8")
        ).apply {
            setPadding(dp(28), dp(6), 0, 0)
        }
        drawerNetSubTv = subTv
        netWrap.addView(subTv)
        card.addView(netWrap)

        card.addView(makeDrawerDivider())
        card.addView(makeDrawerNavRow(R.drawable.ic_shield, tr("连接方式", "Connection"), "P2P") {
            toast(tr("仅使用直连，服务器只负责建连协调", "Direct only. Server coordinates connections."))
        })

        card.addView(makeDrawerDivider())
        card.addView(makeDrawerNavRow(R.drawable.ic_refresh, tr("立即重连当前会话", "Reconnect Session"), "") {
            closeDrawer()
            reconnectAttempts = 0
            scheduleAutoReconnect(tr("正在重新建立加密连接...", "Reconnecting..."), restartEt = peerVirtualIp.isNotEmpty(), delayMs = 100L)
        })
        card.addView(makeDrawerDivider())
        card.addView(makeDrawerNavRow(R.drawable.ic_display, tr("刷新画面关键帧 (IDR)", "Request Keyframe (IDR)"), "") {
            if (sessionHandle != 0L) NativeBridge.nativeRequestKeyframe(sessionHandle)
            toast(tr("已请求刷新画面", "Keyframe requested"))
        })
        card.addView(makeDrawerDivider())
        val hideWrap = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(12), dp(4), dp(12), dp(4))
        }
        hideWrap.addView(makeDrawerSwitchRow(tr("自动隐藏右侧工具栏", "Auto-hide Side Dock"), cfg.autoHideSideBar) { on ->
            cfg.autoHideSideBar = on; dockHidden = on; updateUiModes()
        })
        card.addView(hideWrap)
        body.addView(card)
    }

    private fun buildDrawerSystem(body: LinearLayout) {
        buildDrawerHeader(body, "系统快捷操作")
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiKit.roundedBg(this@ViewerActivity, UiKit.DRAWER_CARD, 14f)
        }
        val actions = listOf(
            Triple(R.drawable.ic_lock, "锁定桌面") {
                if (!viewOnly && sessionHandle != 0L) NativeBridge.nativeSendHostAction(sessionHandle, "lock")
            },
            Triple(R.drawable.ic_restart, "重启电脑") { confirmSessionPower("重启电脑", "reboot") },
            Triple(R.drawable.ic_power, "关机") { confirmSessionPower("关闭电脑", "shutdown") },
            Triple(R.drawable.ic_terminal, "任务管理器") {
                if (!viewOnly && sessionHandle != 0L) KeyMapper.sendCombo(sessionHandle, "taskmgr")
                closeDrawer()
            },
            Triple(R.drawable.ic_shield, "发送 Ctrl + Alt + Del") {
                if (!viewOnly && sessionHandle != 0L) NativeBridge.nativeSendHostAction(sessionHandle, "ctrl_alt_del")
                closeDrawer()
            }
        )
        actions.forEachIndexed { i, (icon, title, fn) ->
            card.addView(makeDrawerNavRow(icon, title, "") {
                if (viewOnly) toast("观看模式不可执行系统操作") else fn()
            })
            if (i < actions.lastIndex) card.addView(makeDrawerDivider())
        }
        body.addView(card)
    }

    private fun makeQuickTile(@DrawableRes icon: Int, label: String, active: Boolean, onClick: () -> Unit): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            layoutParams = LinearLayout.LayoutParams(dp(64), ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                marginEnd = dp(6)
            }
            val box = FrameLayout(this@ViewerActivity).apply {
                background = UiKit.roundedBg(
                    this@ViewerActivity,
                    if (active) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD,
                    12f
                )
                layoutParams = LinearLayout.LayoutParams(dp(46), dp(46))
                addView(UiKit.iconView(this@ViewerActivity, icon, 21, Color.WHITE).apply {
                    layoutParams = FrameLayout.LayoutParams(dp(21), dp(21), Gravity.CENTER)
                })
            }
            addView(box)
            addView(UiKit.label(this@ViewerActivity, label, 10.5f, Color.parseColor("#CBD5E1"), gravity = Gravity.CENTER).apply {
                setPadding(0, dp(6), 0, 0)
            })
            UiKit.attachPressAnim(this, 0.92f)
            setOnClickListener { onClick() }
        }
    }

    private fun makeSegmentBtn(label: String, active: Boolean, onClick: () -> Unit): TextView =
        UiKit.label(
            this,
            label,
            12.5f,
            if (active) Color.WHITE else Color.parseColor("#94A3B8"),
            bold = active,
            gravity = Gravity.CENTER
        ).apply {
            setPadding(dp(4), dp(9), dp(4), dp(9))
            background = UiKit.roundedBg(
                this@ViewerActivity,
                if (active) UiKit.ACCENT_BLUE else Color.TRANSPARENT,
                8f
            )
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            setOnClickListener { onClick() }
        }

    private fun makeDrawerSwitchRow(title: String, initial: Boolean, onChange: (Boolean) -> Unit): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(4), dp(8), dp(2), dp(8))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
            addView(UiKit.label(this@ViewerActivity, title, 13.5f, Color.WHITE, maxLines = 2).apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = dp(10)
                }
            })
            addView(Switch(this@ViewerActivity).apply {
                isChecked = initial
                setOnCheckedChangeListener { _, checked -> onChange(checked) }
            })
        }
    }

    private fun makeDrawerNavRow(@DrawableRes icon: Int, title: String, trailing: String, onClick: () -> Unit): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14), dp(14), dp(12), dp(14))
            addView(UiKit.iconView(this@ViewerActivity, icon, 19, Color.parseColor("#E2E8F0")).apply {
                (layoutParams as LinearLayout.LayoutParams).marginEnd = dp(12)
            })
            addView(UiKit.label(this@ViewerActivity, title, 14f, Color.WHITE).apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = dp(8)
                }
            })
            addView(UiKit.label(this@ViewerActivity, trailing, 11.5f, Color.parseColor("#94A3B8"), gravity = Gravity.END or Gravity.CENTER_VERTICAL).apply {
                tag = "trailing"
                setPadding(0, 0, dp(4), 0)
            })
            addView(UiKit.iconView(this@ViewerActivity, R.drawable.ic_chevron_right, 16, Color.parseColor("#64748B")))
            setOnClickListener { onClick() }
        }
    }

    private fun makeDrawerDivider(): View = View(this).apply {
        setBackgroundColor(UiKit.DRAWER_DIVIDER)
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(1)).apply {
            marginStart = dp(14)
            marginEnd = dp(14)
        }
    }

    // =========================================================================
    // UU-Style Watch Mode Floating White Pill
    // =========================================================================
    private fun buildWatchModeDock() {
        watchBottomWrap = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL
            ).apply { bottomMargin = dp(14) }
        }

        penSubBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(6), dp(10), dp(6))
            background = UiKit.roundedBg(this@ViewerActivity, Color.argb(248, 255, 255, 255), 14f, Color.argb(35, 15, 23, 42), 1f)
            elevation = dp(6).toFloat()
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(8) }
        }
        val swatches = listOf(
            Color.parseColor("#EF4444"),
            Color.parseColor("#F59E0B"),
            Color.parseColor("#1677FF"),
            Color.parseColor("#22C55E"),
            Color.WHITE
        )
        for (col in swatches) {
            penSubBar.addView(View(this).apply {
                background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(col)
                    setStroke(dp(2), Color.parseColor("#334155"))
                }
                layoutParams = LinearLayout.LayoutParams(dp(22), dp(22)).apply { marginEnd = dp(6) }
                setOnClickListener { penColor = col; toast("已切换画笔颜色") }
            })
        }
        penSubBar.addView(makeWatchMiniChip("淡出:开") { tv ->
            penAutoFade = !penAutoFade
            tv.text = if (penAutoFade) "淡出:开" else "淡出:关"
        })
        penSubBar.addView(makeWatchMiniChip("投屏:开") { tv ->
            penSyncRemote = !penSyncRemote
            tv.text = if (penSyncRemote) "投屏:开" else "投屏:关"
        })
        penSubBar.addView(makeWatchMiniChip("撤销") { drawView.undo() })
        penSubBar.addView(makeWatchMiniChip("清空") {
            drawView.clearAll()
            if (penSyncRemote && sessionHandle != 0L) {
                NativeBridge.nativeSendWatchAnnotation(sessionHandle, FloatArray(0), 0, 0, 0, true)
            }
        })

        watchDockPill = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(7), dp(6), dp(7), dp(6))
            background = UiKit.roundedBg(this@ViewerActivity, Color.argb(250, 255, 255, 255), 14f, Color.argb(30, 15, 23, 42), 1f)
            elevation = dp(8).toFloat()
        }
        btnWatchPanIcon = makeWatchIconBtn(R.drawable.ic_hand) { penMode = false; updateUiModes() }
        btnWatchPenIcon = makeWatchIconBtn(R.drawable.ic_pen) { penMode = !penMode; updateUiModes() }
        watchDockPill.addView(btnWatchPanIcon)
        watchDockPill.addView(btnWatchPenIcon)
        watchDockPill.addView(makeWatchVertDivider())
        watchDockPill.addView(makeWatchIconBtn(R.drawable.ic_zoom_out) { adjustWatchZoom(-0.25f) })
        watchDockPill.addView(makeWatchIconBtn(R.drawable.ic_zoom_in) { adjustWatchZoom(+0.25f) })
        watchDockPill.addView(makeWatchIconBtn(R.drawable.ic_fit) { resetWatchZoom() })
        watchDockPill.addView(makeWatchVertDivider())
        watchDockPill.addView(makeWatchIconBtn(R.drawable.ic_close) {
            watchDockCollapsed = true; penMode = false; updateUiModes()
        })

        watchReopenChip = UiKit.label(this, "观看工具", 11.5f, Color.parseColor("#1E293B"), bold = true, gravity = Gravity.CENTER).apply {
            setPadding(dp(12), dp(7), dp(12), dp(7))
            background = UiKit.roundedBg(this@ViewerActivity, Color.argb(238, 255, 255, 255), 14f)
            visibility = View.GONE
            setOnClickListener { watchDockCollapsed = false; updateUiModes() }
        }

        watchBottomWrap.addView(penSubBar)
        watchBottomWrap.addView(watchDockPill)
        watchBottomWrap.addView(watchReopenChip)
        rootLayout.addView(watchBottomWrap)
    }

    private fun makeWatchIconBtn(@DrawableRes resId: Int, onClick: () -> Unit): FrameLayout {
        return FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(38), dp(34)).apply { marginEnd = dp(3) }
            addView(UiKit.iconView(this@ViewerActivity, resId, 20, Color.parseColor("#1E293B")).apply {
                layoutParams = FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER)
            })
            setOnClickListener { onClick() }
        }
    }

    private fun makeWatchVertDivider(): View = View(this).apply {
        setBackgroundColor(Color.parseColor("#E2E8F0"))
        layoutParams = LinearLayout.LayoutParams(dp(1), dp(18)).apply {
            marginStart = dp(4)
            marginEnd = dp(7)
        }
    }

    private fun makeWatchMiniChip(label: String, onClick: (TextView) -> Unit): TextView =
        UiKit.label(this, label, 11.5f, Color.parseColor("#1E293B"), gravity = Gravity.CENTER).apply {
            setPadding(dp(9), dp(5), dp(9), dp(5))
            background = UiKit.roundedBg(this@ViewerActivity, Color.parseColor("#F1F5F9"), 8f)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginStart = dp(5) }
            setOnClickListener { onClick(this) }
        }

    private fun adjustWatchZoom(delta: Float) {
        watchZoom = (watchZoom + delta).coerceIn(1f, 4f)
        clampWatchPan()
        applyWatchTransform()
    }

    private fun resetWatchZoom() {
        watchZoom = 1f; watchPanX = 0f; watchPanY = 0f
        applyWatchTransform()
    }

    private fun clampWatchPan() {
        val maxX = videoHolder.width * (watchZoom - 1f) * 0.5f
        val maxY = videoHolder.height * (watchZoom - 1f) * 0.5f
        watchPanX = watchPanX.coerceIn(-maxX, maxX)
        watchPanY = watchPanY.coerceIn(-maxY, maxY)
    }

    private fun applyWatchTransform() {
        videoHolder.scaleX = watchZoom
        videoHolder.scaleY = watchZoom
        videoHolder.translationX = watchPanX
        videoHolder.translationY = watchPanY
    }

    // =========================================================================
    // Mode Sync & Layout
    // =========================================================================
    private fun updateUiModes() {
        floatingPad.visibility = if (!viewOnly && mappings.getBoolean("pad_enabled", false)) View.VISIBLE else View.GONE
        drawView.showCursor = !viewOnly && trackpadMode
        mouseOverlay.visibility = if (!viewOnly && showMouseButtons) View.VISIBLE else View.GONE
        rightDock.visibility = if (dockHidden) View.GONE else View.VISIBLE
        dockExpandPill.visibility = if (dockHidden) View.VISIBLE else View.GONE
        watchTopBanner.visibility = if (viewOnly) View.VISIBLE else View.GONE

        watchBottomWrap.visibility = if (viewOnly) View.VISIBLE else View.GONE
        val showDock = viewOnly && !watchDockCollapsed
        if (showDock && watchDockPill.visibility != View.VISIBLE) {
            watchDockPill.visibility = View.VISIBLE
            watchDockPill.alpha = 0f
            watchDockPill.translationY = dp(18).toFloat()
            watchDockPill.animate().alpha(1f).translationY(0f).setDuration(210L)
                .setInterpolator(UiKit.EASE_OUT).start()
        } else if (!showDock) {
            watchDockPill.visibility = View.GONE
        }
        watchReopenChip.visibility = if (viewOnly && watchDockCollapsed) View.VISIBLE else View.GONE

        val showPenSub = viewOnly && !watchDockCollapsed && penMode
        if (showPenSub && penSubBar.visibility != View.VISIBLE) {
            penSubBar.visibility = View.VISIBLE
            penSubBar.alpha = 0f
            penSubBar.translationY = dp(12).toFloat()
            penSubBar.animate().alpha(1f).translationY(0f).setDuration(180L)
                .setInterpolator(UiKit.EASE_OUT).start()
        } else if (!showPenSub) {
            penSubBar.visibility = View.GONE
        }

        styleWatchToggle(btnWatchPanIcon, !penMode)
        styleWatchToggle(btnWatchPenIcon, penMode)
    }

    private fun styleWatchToggle(btn: FrameLayout, active: Boolean) {
        btn.background = if (active) UiKit.roundedBg(this, UiKit.ACCENT_BLUE, 9f) else null
        (btn.getChildAt(0) as? ImageView)?.setColorFilter(
            if (active) Color.WHITE else Color.parseColor("#1E293B")
        )
    }

    private fun updateVideoLayout() {
        val fullW = rootLayout.width
        val fullH = rootLayout.height
        if (fullW <= 0 || fullH <= 0 || srcW <= 0 || srcH <= 0) return
        val dockReserve = if (!dockHidden && !fillScreen) dp(62) else 0
        val cutoutPad = if (cfg.avoidCutout && !fillScreen) dp(16) else 0
        val availW = (fullW - dockReserve - cutoutPad).coerceAtLeast(100)
        val availH = fullH
        val (tw, th) = if (fillScreen) {
            fullW to fullH
        } else {
            val srcAspect = srcW.toFloat() / srcH.toFloat()
            val dstAspect = availW.toFloat() / availH.toFloat()
            if (srcAspect >= dstAspect) {
                availW to (availW / srcAspect).toInt().coerceIn(1, availH)
            } else {
                (availH * srcAspect).toInt().coerceIn(1, availW) to availH
            }
        }
        val lp = videoHolder.layoutParams as FrameLayout.LayoutParams
        lp.width = tw
        lp.height = th
        lp.gravity = Gravity.CENTER
        lp.marginEnd = dockReserve / 2
        videoHolder.layoutParams = lp
    }

    // =========================================================================
    // Touch Handling
    // =========================================================================
    // A physical mouse reports absolute coordinates and button state. Route it
    // independently of the touchscreen's long-press and trackpad recognizers.
    private fun handleMouse(ev: MotionEvent): Boolean {
        if (!ev.isFromSource(android.view.InputDevice.SOURCE_MOUSE) || viewOnly ||
            sessionHandle == 0L || drawerOpen || floatingPad.editing) return false
        if (ev.actionMasked == MotionEvent.ACTION_HOVER_EXIT) return false
        val handle = sessionHandle
        val next = if (ev.actionMasked == MotionEvent.ACTION_CANCEL) 0 else ev.buttonState and 31
        val changed = hardwareButtons xor next
        curX = (ev.x / drawView.width.coerceAtLeast(1)).coerceIn(0f, 1f)
        curY = (ev.y / drawView.height.coerceAtLeast(1)).coerceIn(0f, 1f)
        drawView.updateCursor(curX, curY)
        if (changed != 0 || ev.eventTime - lastMoveSendMs >= 8L ||
            ev.actionMasked == MotionEvent.ACTION_SCROLL) {
            NativeBridge.nativeSendMouseMove(handle, curX, curY, changed != 0 || next != 0)
            lastMoveSendMs = ev.eventTime
        }
        for (i in 0..4) {
            val bit = 1 shl i
            if ((changed and bit) != 0) NativeBridge.nativeSendMouseButton(handle, i, (next and bit) != 0)
        }
        hardwareButtons = next
        if (ev.actionMasked == MotionEvent.ACTION_SCROLL) {
            NativeBridge.nativeSendMouseWheel(handle,
                (ev.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120).toInt(),
                (ev.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120).toInt())
        }
        return true
    }

    private fun handleCanvasTouch(ev: MotionEvent): Boolean {
        val w = drawView.width.toFloat().coerceAtLeast(1f)
        val h = drawView.height.toFloat().coerceAtLeast(1f)
        val nx = (ev.x / w).coerceIn(0f, 1f)
        val ny = (ev.y / h).coerceIn(0f, 1f)

        if (viewOnly) {
            if (penMode) {
                when (ev.actionMasked) {
                    MotionEvent.ACTION_DOWN -> drawView.beginStroke(nx, ny, penColor, penWidthDp, if (penAutoFade) 4200L else 0L)
                    MotionEvent.ACTION_MOVE -> drawView.appendStroke(nx, ny)
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                        val done = drawView.finishStroke()
                        if (done != null && penSyncRemote && sessionHandle != 0L) {
                            val flat = FloatArray(done.pts.size * 2)
                            for (i in done.pts.indices) {
                                flat[i * 2] = done.pts[i].first
                                flat[i * 2 + 1] = done.pts[i].second
                            }
                            NativeBridge.nativeSendWatchAnnotation(
                                sessionHandle, flat, done.color,
                                penWidthDp.toInt().coerceIn(2, 16), done.fadeMs.toInt(), false
                            )
                        }
                    }
                }
                return true
            }
            if (ev.pointerCount >= 2) {
                val dist = hypot((ev.getX(0) - ev.getX(1)).toDouble(), (ev.getY(0) - ev.getY(1)).toDouble()).toFloat()
                if (ev.actionMasked == MotionEvent.ACTION_POINTER_DOWN || pinchPrevDist <= 0f) {
                    pinchPrevDist = dist
                } else if (ev.actionMasked == MotionEvent.ACTION_MOVE && dist > 10f) {
                    watchZoom = (watchZoom * (dist / pinchPrevDist)).coerceIn(1f, 4f)
                    pinchPrevDist = dist
                    clampWatchPan()
                    applyWatchTransform()
                }
                return true
            }
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> { pinchPrevDist = 0f; lastTouchX = ev.rawX; lastTouchY = ev.rawY }
                MotionEvent.ACTION_MOVE -> {
                    if (watchZoom > 1.01f) {
                        watchPanX += ev.rawX - lastTouchX
                        watchPanY += ev.rawY - lastTouchY
                        lastTouchX = ev.rawX
                        lastTouchY = ev.rawY
                        clampWatchPan()
                        applyWatchTransform()
                    }
                }
                MotionEvent.ACTION_UP -> pinchPrevDist = 0f
            }
            return true
        }

        val handle = sessionHandle
        if (handle == 0L) return true

        if (ev.actionMasked == MotionEvent.ACTION_CANCEL) {
            releaseInput()
            return true
        }
        if (ev.actionMasked == MotionEvent.ACTION_DOWN) {
            downTimeMs = ev.eventTime
            fingerCount = 1
        }
        if (ev.pointerCount >= 2) {
            cancelLongPress()
            val span = hypot((ev.getX(0) - ev.getX(1)).toDouble(),
                (ev.getY(0) - ev.getY(1)).toDouble()).toFloat() * watchZoom
            // Reconstruct positions in the untransformed parent to avoid zoom feedback.
            val cx = ((ev.getX(0) + ev.getX(1) - w) / 2f) * watchZoom + watchPanX
            val cy = ((ev.getY(0) + ev.getY(1) - h) / 2f) * watchZoom + watchPanY
            when (ev.actionMasked) {
                MotionEvent.ACTION_POINTER_DOWN -> {
                    if (directDragActive || doubleTapHeld) {
                        NativeBridge.nativeSendMouseButton(handle, 0, false)
                        directDragActive = false
                        doubleTapHeld = false
                        movedBeyondSlop = true
                    }
                    twoFingerGesture = true
                    fingerCount = maxOf(fingerCount, ev.pointerCount)
                    twoFingerLastX = cx
                    twoFingerLastY = cy
                    initialSpan = span.coerceAtLeast(1f)
                    initialZoom = watchZoom
                    pinching = false
                }
                MotionEvent.ACTION_MOVE -> {
                    val dx = cx - twoFingerLastX
                    val dy = cy - twoFingerLastY
                    if (abs(span - initialSpan) > dp(14)) pinching = true
                    if (pinching || abs(dx) > dp(5) || abs(dy) > dp(5)) movedBeyondSlop = true
                    if (fingerCount == 2 && movedBeyondSlop) {
                        if (pinching || watchZoom > 1.01f) {
                            val next = if (pinching) (initialZoom * span / initialSpan).coerceIn(1f, 4f) else watchZoom
                            val ratio = next / watchZoom
                            watchPanX = cx - (twoFingerLastX - watchPanX) * ratio
                            watchPanY = cy - (twoFingerLastY - watchPanY) * ratio
                            watchZoom = next
                            clampWatchPan()
                            applyWatchTransform()
                        } else {
                            val wheel = (dy / dp(10) * 120f).toInt().coerceIn(-360, 360)
                            if (wheel != 0) NativeBridge.nativeSendMouseWheel(handle, 0, wheel)
                        }
                        twoFingerLastX = cx
                        twoFingerLastY = cy
                    }
                }
                MotionEvent.ACTION_POINTER_UP -> if (ev.pointerCount == 2 &&
                    !movedBeyondSlop && ev.eventTime - downTimeMs < 350) {
                    if (fingerCount == 3) runMapping("three")
                    if (fingerCount == 2) rightClick(handle)
                    movedBeyondSlop = true
                }
            }
            return true
        }
        if (twoFingerGesture && ev.actionMasked != MotionEvent.ACTION_DOWN) {
            if (ev.actionMasked == MotionEvent.ACTION_UP) twoFingerGesture = false
            return true
        }

        if (trackpadMode) {
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    twoFingerGesture = false; movedBeyondSlop = false
                    downTouchX = ev.x; downTouchY = ev.y
                    lastTouchX = ev.x; lastTouchY = ev.y
                    downTimeMs = ev.eventTime
                    doubleTapHeld = !leftBtnHeld && lastPadTap >= 0 &&
                        ev.eventTime - lastPadTap <= android.view.ViewConfiguration.getDoubleTapTimeout() &&
                        hypot((ev.x - lastPadX).toDouble(), (ev.y - lastPadY).toDouble()) < dp(40)
                    lastPadTap = -1L
                    if (doubleTapHeld) {
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                        NativeBridge.nativeSendMouseButton(handle, 0, true)
                    } else if (!leftBtnHeld) scheduleRightClick(handle)
                }
                MotionEvent.ACTION_MOVE -> {
                    if (twoFingerGesture) return true
                    val dx = ev.x - lastTouchX
                    val dy = ev.y - lastTouchY
                    lastTouchX = ev.x; lastTouchY = ev.y
                    if (hypot((ev.x - downTouchX).toDouble(), (ev.y - downTouchY).toDouble()) > dp(6)) {
                        movedBeyondSlop = true
                    }
                    curX = (curX + (dx / w) * 1.35f).coerceIn(0f, 1f)
                    curY = (curY + (dy / h) * 1.35f).coerceIn(0f, 1f)
                    drawView.updateCursor(curX, curY)
                    val now = ev.eventTime
                    if (now - lastMoveSendMs >= 8L) {
                        lastMoveSendMs = now
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, leftBtnHeld || doubleTapHeld)
                    }
                }
                MotionEvent.ACTION_UP -> {
                    cancelLongPress()
                    if (doubleTapHeld) {
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                        NativeBridge.nativeSendMouseButton(handle, 0, false)
                        doubleTapHeld = false
                    } else if (!twoFingerGesture && !movedBeyondSlop && !leftBtnHeld && (ev.eventTime - downTimeMs) < 480L) {
                        lastPadTap = ev.eventTime
                        lastPadX = ev.x
                        lastPadY = ev.y
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                        NativeBridge.nativeSendMouseButton(handle, 0, true)
                        NativeBridge.nativeSendMouseButton(handle, 0, false)
                    } else {
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, leftBtnHeld)
                    }
                    twoFingerGesture = false
                }
            }
        } else {
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    twoFingerGesture = false; movedBeyondSlop = false; directDragActive = false
                    curX = nx; curY = ny
                    downTouchX = ev.x; downTouchY = ev.y
                    NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                    scheduleRightClick(handle)
                }
                MotionEvent.ACTION_MOVE -> {
                    if (twoFingerGesture) return true
                    curX = nx; curY = ny
                    if (!movedBeyondSlop && hypot((ev.x - downTouchX).toDouble(), (ev.y - downTouchY).toDouble()) > dp(8)) {
                        movedBeyondSlop = true
                        cancelLongPress()
                        directDragActive = true
                        NativeBridge.nativeSendMouseButton(handle, 0, true)
                    }
                    if (directDragActive && ev.eventTime - lastMoveSendMs >= 8L) {
                        lastMoveSendMs = ev.eventTime
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                    }
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    cancelLongPress()
                    if (!twoFingerGesture) {
                        curX = nx; curY = ny
                        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
                        if (directDragActive) {
                            directDragActive = false
                            NativeBridge.nativeSendMouseButton(handle, 0, false)
                        } else if (!movedBeyondSlop) {
                            NativeBridge.nativeSendMouseButton(handle, 0, true)
                            NativeBridge.nativeSendMouseButton(handle, 0, false)
                        }
                    }
                    twoFingerGesture = false
                }
            }
        }
        return true
    }

    private fun scheduleRightClick(handle: Long) {
        cancelLongPress()
        val pending = Runnable {
            if (sessionHandle == handle && !viewOnly && !movedBeyondSlop && !twoFingerGesture && !leftBtnHeld) {
                movedBeyondSlop = true
                rightClick(handle)
            }
        }
        longPressRunnable = pending
        uiHandler.postDelayed(pending, 480L)
    }

    private fun rightClick(handle: Long) {
        NativeBridge.nativeSendMouseMove(handle, curX, curY, true)
        NativeBridge.nativeSendMouseButton(handle, 1, true)
        NativeBridge.nativeSendMouseButton(handle, 1, false)
    }

    private fun mapping(key: String): String =
        mappings.getString(key, if (key == "three") "win_tab" else "off") ?: "off"

    private fun runMapping(key: String) {
        if (viewOnly || sessionHandle == 0L) return
        val action = mapping(key)
        if (action == "ctrl_v") pushAndroidClipboardToHost()
        if (action != "off") KeyMapper.sendCombo(sessionHandle, action)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val handle = sessionHandle
        if (viewOnly || handle == 0L || drawerOpen || !::floatingPad.isInitialized || floatingPad.editing ||
            (event.action != KeyEvent.ACTION_DOWN && event.action != KeyEvent.ACTION_UP)) {
            return super.dispatchKeyEvent(event)
        }
        val key = when (event.keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> "volume_up"
            KeyEvent.KEYCODE_VOLUME_DOWN -> "volume_down"
            else -> null
        }
        if (key != null && mapping(key) != "off") {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) runMapping(key)
            return true
        }
        if (event.deviceId < 0 || event.flags and KeyEvent.FLAG_SOFT_KEYBOARD != 0) {
            return super.dispatchKeyEvent(event)
        }
        val win = KeyMapper.mapAndroidKeyCode(event.keyCode) ?: return super.dispatchKeyEvent(event)
        val down = event.action == KeyEvent.ACTION_DOWN
        dispatchRemoteKey(event.keyCode, win, down)
        return true
    }

    private fun dispatchRemoteKey(source: Int, key: KeyMapper.WinKey, down: Boolean) {
        if (down) {
            val repeated = heldKeys.containsKey(source)
            heldKeys[source] = key
            if (!repeated && heldKeys.values.count { it == key } > 1) return
        } else if (heldKeys.remove(source) == null || heldKeys.containsValue(key)) return
        NativeBridge.nativeSendKey(sessionHandle, key.vk, key.scan, down)
    }

    private fun releaseInput() {
        cancelLongPress()
        if (::floatingPad.isInitialized) floatingPad.releaseAll()
        val handle = sessionHandle
        if (handle != 0L) {
            for (wk in heldKeys.values.toList().asReversed()) NativeBridge.nativeSendKey(handle, wk.vk, wk.scan, false)
            for (i in 0..4) if ((hardwareButtons and (1 shl i)) != 0) NativeBridge.nativeSendMouseButton(handle, i, false)
            if (leftBtnHeld || directDragActive || doubleTapHeld) NativeBridge.nativeSendMouseButton(handle, 0, false)
            if (rightBtnHeld) NativeBridge.nativeSendMouseButton(handle, 1, false)
        }
        hardwareButtons = 0
        lastPadTap = -1L
        doubleTapHeld = false
        heldKeys.clear()
        directDragActive = false
        leftBtnHeld = false
        rightBtnHeld = false
        twoFingerGesture = false
        movedBeyondSlop = true
    }

    override fun onPause() {
        releaseInput()
        super.onPause()
    }

    private fun cancelLongPress() {
        longPressRunnable?.let { uiHandler.removeCallbacks(it) }
        longPressRunnable = null
    }

    private fun toggleWatchMode() {
        releaseInput()
        if (sessionHandle == 0L) return
        if (!viewOnly) {
            viewOnly = true
            resetWatchZoom()
            NativeBridge.nativeSetControlMode(sessionHandle, false)
            updateUiModes()
        } else {
            NativeBridge.nativeSetControlMode(sessionHandle, true)
        }
    }

    private fun applyLiveStreamParams() {
        if (sessionHandle != 0L) {
            NativeBridge.nativeSetStreamParams(sessionHandle, targetFps, targetKbps)
        }
    }

    private fun showSoftIme() {
        imeInput.requestFocus()
        val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        imm.showSoftInput(imeInput, InputMethodManager.SHOW_IMPLICIT)
    }

    private fun hideSoftIme() {
        val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        imm.hideSoftInputFromWindow(imeInput.windowToken, 0)
    }

    private fun pushAndroidClipboardToHost() {
        if (!cfg.syncClipboard || viewOnly || sessionHandle == 0L) return
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
        val txt = cm.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (txt.isNotEmpty() && txt != lastSyncedClip) {
            lastSyncedClip = txt
            NativeBridge.nativeSendClipboard(sessionHandle, txt)
        }
    }

    private fun confirmSessionPower(title: String, action: String) {
        AlertDialog.Builder(this)
            .setTitle(title)
            .setMessage("确定要对「$peerName」执行${title}吗？")
            .setPositiveButton("确定") { _, _ ->
                if (sessionHandle != 0L) NativeBridge.nativeSendHostAction(sessionHandle, action)
                toast("已发送${title}指令")
                closeDrawer()
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun exitViewerCleanly() {
        userClosing = true
        pendingReconnectRunnable?.let { uiHandler.removeCallbacks(it) }
        if (cfg.lockOnExit && !viewOnly && sessionHandle != 0L) {
            NativeBridge.nativeSendHostAction(sessionHandle, "lock")
        }
        finish()
        @Suppress("DEPRECATION")
        overridePendingTransition(android.R.anim.fade_in, android.R.anim.fade_out)
    }

    private fun startSession(wantViewOnly: Boolean) {
        stopSession()
        val gen = ++sessionGen
        viewOnly = wantViewOnly
        resetWatchZoom()
        updateUiModes()
        val (pAddr, fbAddr) = computeEffectiveRoutes()
        val effFps = targetFps
        val effKbps = targetKbps
        DebugLog.log(
            "VIEWER",
            "startSession gen=$gen peer=$peerName vo=$viewOnly directOnly=true p='$pAddr' fb='$fbAddr'"
        )
        statusBanner.visibility = View.VISIBLE
        statusBanner.text = if (viewOnly) tr("正在以观看模式连接 $peerName...", "Connecting to $peerName (Watch)...")
            else tr("正在连接 $peerName...", "Connecting to $peerName...")
        val guardedCb = object : NativeBridge.SessionCallback {
            private fun active(): Boolean = !userClosing && gen == sessionGen
            override fun onStatus(state: String, detail: String) {
                if (active()) this@ViewerActivity.onStatus(state, detail)
            }
            override fun onWelcome(hostName: String, width: Int, height: Int, fps: Int, codec: Int, linkMode: String) {
                if (active()) this@ViewerActivity.onWelcome(hostName, width, height, fps, codec, linkMode)
            }
            override fun onDisplayList(displaysJson: String, activeIndex: Int) {
                if (active()) this@ViewerActivity.onDisplayList(displaysJson, activeIndex)
            }
            override fun onControlModeResult(controlling: Boolean, holder: String) {
                if (active()) this@ViewerActivity.onControlModeResult(controlling, holder)
            }
            override fun onStats(rttMs: Int, fps: Int, kbps: Int) {
                if (active()) this@ViewerActivity.onStats(rttMs, fps, kbps)
            }
            override fun onClipboardText(text: String) {
                if (active()) this@ViewerActivity.onClipboardText(text)
            }
            override fun onPrivacyState(enabled: Boolean, error: String) {
                if (active()) this@ViewerActivity.onPrivacyState(enabled, error)
            }
            override fun onVideoFrame(codec: Int, width: Int, height: Int, keyframe: Boolean, data: ByteArray) {
                if (active()) this@ViewerActivity.onVideoFrame(codec, width, height, keyframe, data)
            }
            override fun onAudioPcm(sampleRate: Int, pcm: ShortArray) {
                if (active()) this@ViewerActivity.onAudioPcm(sampleRate, pcm)
            }
        }
        sessionHandle = NativeBridge.nativeConnect(
            pAddr,
            fbAddr,
            roomSecret,
            cfg.deviceName(),
            cfg.deviceId(),
            viewOnly,
            effFps,
            effKbps,
            preferHevc,
            guardedCb
        )
    }

    private fun stopSession() {
        releaseInput()
        sessionGen++
        val h = sessionHandle
        sessionHandle = 0L
        if (h != 0L) NativeBridge.nativeDisconnect(h)
    }

    override fun onResume() {
        super.onResume()
        enterImmersive()
        pushAndroidClipboardToHost()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        mouseButtonsPositioned = false
        rootLayout.post {
            updateVideoLayout()
            positionDefaultMouseButtons()
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        decoder.attachSurface(holder.surface)
        if (sessionHandle != 0L) NativeBridge.nativeRequestKeyframe(sessionHandle)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        decoder.attachSurface(holder.surface)
        uiHandler.post { updateVideoLayout() }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        decoder.attachSurface(null)
    }

    // =========================================================================
    // NativeBridge Callbacks
    // =========================================================================
    override fun onStatus(state: String, detail: String) {
        uiHandler.post {
            if (userClosing) return@post
            when (state) {
                "REJECTED" -> {
                    when {
                        detail.contains("HOST_DISCONNECTED") -> {
                            val clean = detail.substringAfter("HOST_DISCONNECTED|", "对方已主动断开远程连接")
                            AlertDialog.Builder(this)
                                .setTitle("对方已断开连接")
                                .setMessage("$clean\n已停止自动重连。")
                                .setPositiveButton("重新连接") { _, _ ->
                                    reconnectAttempts = 0
                                    startSession(viewOnly)
                                }
                                .setNegativeButton("退出") { _, _ -> exitViewerCleanly() }
                                .setCancelable(false)
                                .show()
                        }
                        detail.contains("PIN_REQUIRED") -> promptPinAndReconnect()
                        detail.contains("CONTROLLER_BUSY") || detail.contains("正在被") -> {
                            AlertDialog.Builder(this)
                                .setTitle("电脑正被其他设备控制中")
                                .setMessage(detail.replace("CONTROLLER_BUSY:", "").replace("CONTROLLER_BUSY|", ""))
                                .setPositiveButton("改为观看模式加入") { _, _ -> startSession(true) }
                                .setNegativeButton("退出") { _, _ -> exitViewerCleanly() }
                                .setCancelable(false)
                                .show()
                        }
                        else -> {
                            AlertDialog.Builder(this)
                                .setTitle("连接被拒绝")
                                .setMessage(detail)
                                .setNegativeButton("退出") { _, _ -> exitViewerCleanly() }
                                .setCancelable(false)
                                .show()
                        }
                    }
                }
                "ERROR" -> {
                    DebugLog.log("VIEWER", "onStatus ERROR attempts=$reconnectAttempts link=$activeLink detail=$detail")
                    reconnectAttempts++
                    if (reconnectAttempts <= 6) {
                        val needRestartEt = peerVirtualIp.isNotEmpty() && !AndroidEtManager.isRunning()
                        val delayMs = 700L * reconnectAttempts.coerceAtMost(3)
                        val msg = if (DebugLog.isVpnActive(this)) {
                            tr("检测到 VPN，正在重试直连（第 $reconnectAttempts 次）", "VPN detected. Retrying P2P #$reconnectAttempts")
                        } else {
                            tr("正在重试直连（第 $reconnectAttempts 次）", "Retrying P2P #$reconnectAttempts")
                        }
                        scheduleAutoReconnect(msg, restartEt = needRestartEt, delayMs = delayMs)
                    } else {
                        statusBanner.visibility = View.VISIBLE
                        statusBanner.text = if (DebugLog.isVpnActive(this)) {
                            tr("纯 P2P 直连失败（检测到手机开启了 VPN/代理，请在代理软件中绕过 UU Lite 后重试）", "Pure P2P failed (VPN/Proxy active — bypass UU Lite in VPN app and retry)")
                        } else {
                            tr("连接中断：$detail（点右侧「操作→更多」可重连）", "Disconnected: $detail (Open Menu → More to reconnect)")
                        }
                    }
                }
                "CONNECTING" -> {
                    statusBanner.visibility = View.VISIBLE
                    statusBanner.text = detail
                }
            }
        }
    }

    private fun promptPinAndReconnect() {
        val et = EditText(this).apply {
            hint = "请输入被控电脑设置的访问密码"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
        }
        val box = FrameLayout(this).apply {
            setPadding(dp(20), dp(10), dp(20), dp(4))
            addView(et)
        }
        AlertDialog.Builder(this)
            .setTitle("需要访问密码")
            .setView(box)
            .setPositiveButton("连接") { _, _ ->
                val pin = et.text.toString().trim()
                cfg.accessPin = pin
                roomSecret = if (pin.isEmpty()) baseSecret else "$baseSecret|$pin"
                startSession(viewOnly)
            }
            .setNegativeButton("取消") { _, _ -> exitViewerCleanly() }
            .setCancelable(false)
            .show()
    }

    override fun onWelcome(hostName: String, width: Int, height: Int, fps: Int, codec: Int, linkMode: String) {
        srcW = width.coerceAtLeast(2)
        srcH = height.coerceAtLeast(2)
        val displayLink = linkMode
        activeLink = displayLink
        DebugLog.log("VIEWER", "onWelcome host=$hostName ${width}x${height}@${fps} codec=$codec link=$displayLink (raw=$linkMode)")
        activeCodecLabel = when (codec) {
            1 -> "H.265"
            0 -> "H.264"
            else -> "Tile"
        }
        connectedAtMs = SystemClock.elapsedRealtime()
        uiHandler.post {
            if (hostName.isNotEmpty()) peerName = hostName
            statusBanner.visibility = View.GONE
            updateVideoLayout()
            pushAndroidClipboardToHost()
        }
    }

    override fun onDisplayList(displaysJson: String, activeIndex: Int) {
        uiHandler.post {
            // The display chooser sets activeMonitorIdx optimistically. Clear only when
            // the host has actually changed displays, not on a click or a repeated list.
            val previous = confirmedMonitorIdx
            confirmedMonitorIdx = activeIndex
            if (previous != null && previous != activeIndex) {
                drawView.clearAll()
            }
            activeMonitorIdx = activeIndex
            displays.clear()
            try {
                val arr = JSONArray(displaysJson)
                for (i in 0 until arr.length()) {
                    val o = arr.getJSONObject(i)
                    displays.add(
                        RemoteDisplay(
                            index = o.optInt("index", i),
                            name = o.optString("name", "显示器 ${i + 1}"),
                            width = o.optInt("width", srcW),
                            height = o.optInt("height", srcH)
                        )
                    )
                }
            } catch (_: Throwable) {
            }
            if (drawerOpen && drawerPage == DrawerPage.DISPLAY) {
                renderDrawerPage()
            }
        }
    }

    override fun onControlModeResult(controlling: Boolean, holder: String) {
        uiHandler.post {
            if (!controlling) releaseInput()
            viewOnly = !controlling
            if (controlling) {
                penMode = false
                drawView.clearAll()
                resetWatchZoom()
                toast("已切换为远程控制模式")
            } else if (holder.isNotEmpty()) {
                toast("主机正由「$holder」控制中，保持观看模式")
            } else {
                toast("已切换为观看模式")
            }
            updateUiModes()
            if (drawerOpen) renderDrawerPage()
        }
    }

    override fun onStats(rttMs: Int, fps: Int, kbps: Int) {
        liveRttMs = rttMs
        liveFps = fps
        liveKbps = kbps
        if (fps > 0 && connectedAtMs > 0L && SystemClock.elapsedRealtime() - connectedAtMs >= 10_000L) {
            reconnectAttempts = 0
        }
        val tv = drawerStatsTv
        val sub = drawerNetSubTv
        if (tv == null && sub == null) return
        uiHandler.post {
            if (!drawerOpen) return@post
            tv?.text = if (rttMs > 0) "${rttMs} ms" else "--"
            if (sub != null) {
                val mbps = String.format("%.1f", kbps / 1000.0)
                val connectionNote = activeLink.ifEmpty { "检测中" }
                sub.text = "${fps} fps · ${mbps} Mbps · $connectionNote · $activeCodecLabel"
            }
        }
    }

    override fun onClipboardText(text: String) {
        if (!cfg.syncClipboard || text.isEmpty() || text == lastSyncedClip) return
        lastSyncedClip = text
        uiHandler.post {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            cm?.setPrimaryClip(ClipData.newPlainText("UU Lite", text))
        }
    }

    override fun onPrivacyState(enabled: Boolean, error: String) {
        uiHandler.post {
            privacyEnabled = enabled
            if (error.isNotEmpty()) toast(error)
            if (drawerOpen && drawerPage == DrawerPage.SECURITY) renderDrawerPage()
        }
    }

    override fun onVideoFrame(codec: Int, width: Int, height: Int, keyframe: Boolean, data: ByteArray) {
        if (width != srcW || height != srcH) {
            srcW = width
            srcH = height
            uiHandler.post { updateVideoLayout() }
        }
        decoder.decodeFrame(codec, width, height, keyframe, data)
    }

    override fun onAudioPcm(sampleRate: Int, pcm: ShortArray) {
        audio.writePcm(sampleRate, pcm)
    }

    override fun onDestroy() {
        userClosing = true
        pendingReconnectRunnable?.let { uiHandler.removeCallbacks(it) }
        unregisterSessionNetworkWatcher()
        cancelLongPress()
        stopSession()
        decoder.release()
        audio.release()
        super.onDestroy()
    }

    private fun toast(msg: String) {
        Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
    }
}
