package com.uulite.remote

import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView

/**
 * UU-style 3-tab bottom keyboard drawer with crisp DIP-locked, single-line CJK-aligned keycaps.
 */
class PcKeyboardPanel(
    private val ctx: Context,
    private val onSendCombo: (String) -> Unit,
    private val onSendKey: (KeyMapper.WinKey, Boolean, Boolean, Boolean, Boolean) -> Unit,
    private val onShowIme: () -> Unit,
    private val onHideIme: () -> Unit,
    private val onClose: () -> Unit
) : LinearLayout(ctx) {

    private var activeTab = 1 // 0=输入法, 1=快捷键, 2=电脑键盘
    private var pcPage = 0 // 0=QWERTY, 1=F1-F12 & Symbols/Arrows
    private var comboHoldMode = false
    private var modCtrl = false
    private var modShift = false
    private var modAlt = false
    private var modWin = false

    private val tabBtns = mutableListOf<TextView>()
    private val bodyHost = FrameLayout(ctx)

    init {
        orientation = VERTICAL
        setBackgroundColor(Color.parseColor("#F517191F"))
        isClickable = true
        buildHeader()
        addView(bodyHost, LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        renderTab()
    }

    private fun dp(v: Int): Int = UiKit.dp(ctx, v)

    fun openTab(tab: Int) {
        activeTab = tab.coerceIn(0, 2)
        renderTab()
    }

    private fun buildHeader() {
        val bar = FrameLayout(ctx).apply {
            setBackgroundColor(Color.parseColor("#FF20232B"))
            setPadding(dp(12), dp(9), dp(12), dp(9))
            layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        }
        val tabsRow = LinearLayout(ctx).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER
            )
        }
        val labels = listOf("输入法", "快捷键", "电脑键盘")
        labels.forEachIndexed { idx, label ->
            val tv = UiKit.label(ctx, label, 13.5f, Color.parseColor("#94A3B8"), gravity = Gravity.CENTER).apply {
                setPadding(dp(18), dp(4), dp(18), dp(4))
                setOnClickListener {
                    activeTab = idx
                    renderTab()
                }
            }
            tabBtns.add(tv)
            tabsRow.addView(tv)
        }
        bar.addView(tabsRow)

        val closeBtn = FrameLayout(ctx).apply {
            background = UiKit.roundedBg(ctx, Color.parseColor("#E2E8F0"), 13f)
            layoutParams = FrameLayout.LayoutParams(dp(26), dp(26), Gravity.END or Gravity.CENTER_VERTICAL)
            addView(UiKit.iconView(ctx, R.drawable.ic_close, 14, Color.parseColor("#111827")).apply {
                layoutParams = FrameLayout.LayoutParams(dp(14), dp(14), Gravity.CENTER)
            })
            setOnClickListener {
                onHideIme()
                onClose()
            }
        }
        bar.addView(closeBtn)
        addView(bar)
    }

    private fun renderTab() {
        tabBtns.forEachIndexed { i, tv ->
            val on = i == activeTab
            tv.setTextColor(if (on) Color.WHITE else Color.parseColor("#94A3B8"))
            tv.setTypeface(null, if (on) Typeface.BOLD else Typeface.NORMAL)
        }
        bodyHost.removeAllViews()
        val nextView: View = when (activeTab) {
            0 -> {
                onShowIme()
                UiKit.label(
                    ctx,
                    "已呼出系统输入法 · 支持英文按键与中文输入自动粘贴",
                    12f,
                    Color.parseColor("#94A3B8"),
                    gravity = Gravity.CENTER
                ).apply {
                    setPadding(dp(12), dp(12), dp(12), dp(12))
                    setOnClickListener { onShowIme() }
                }
            }
            1 -> {
                onHideIme()
                buildShortcutsGrid()
            }
            else -> {
                onHideIme()
                buildPcKeyboard()
            }
        }
        nextView.alpha = 0f
        nextView.translationY = dp(8).toFloat()
        bodyHost.addView(nextView)
        nextView.animate().alpha(1f).translationY(0f).setDuration(150L)
            .setInterpolator(UiKit.EASE_OUT).start()
    }

    private fun buildShortcutsGrid(): View {
        val hScroll = HorizontalScrollView(ctx).apply {
            isHorizontalScrollBarEnabled = false
            setPadding(dp(10), dp(10), dp(10), dp(12))
        }
        val rows = LinearLayout(ctx).apply { orientation = VERTICAL }

        val row1 = listOf(
            Triple("Caps Lock", "大小写锁定", "caps"),
            Triple("Ctrl+C", "复制", "ctrl_c"),
            Triple("Ctrl+V", "粘贴", "ctrl_v"),
            Triple("Ctrl+X", "剪切", "ctrl_x"),
            Triple("Ctrl+A", "全选", "ctrl_a"),
            Triple("Alt+Tab", "切换程序", "alt_tab"),
            Triple("Esc", "退出", "esc")
        )
        val row2 = listOf(
            Triple("Ctrl+Z", "撤销", "ctrl_z"),
            Triple("Ctrl+S", "保存", "ctrl_s"),
            Triple("Win", "开始", "win"),
            Triple("Win+D", "显示桌面", "win_d"),
            Triple("Win+Tab", "切换窗口", "win_tab"),
            Triple("Win+L", "锁定屏幕", "win_l"),
            Triple("Alt+F4", "关闭窗口", "alt_f4")
        )
        for (list in listOf(row1, row2)) {
            val r = LinearLayout(ctx).apply {
                orientation = HORIZONTAL
                layoutParams = LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                    bottomMargin = dp(8)
                }
            }
            for ((title, sub, combo) in list) {
                val tile = LinearLayout(ctx).apply {
                    orientation = VERTICAL
                    gravity = Gravity.CENTER
                    background = UiKit.roundedBg(ctx, UiKit.DRAWER_CARD, 10f)
                    setPadding(dp(8), dp(8), dp(8), dp(8))
                    layoutParams = LayoutParams(dp(104), dp(60)).apply { marginEnd = dp(8) }
                    setOnClickListener { onSendCombo(combo) }
                }
                tile.addView(UiKit.label(ctx, title, 13f, Color.WHITE, bold = true, gravity = Gravity.CENTER))
                tile.addView(UiKit.label(ctx, sub, 11f, Color.parseColor("#CBD5E1"), gravity = Gravity.CENTER).apply {
                    setPadding(0, dp(4), 0, 0)
                })
                UiKit.attachPressAnim(tile, 0.94f)
                r.addView(tile)
            }
            rows.addView(r)
        }
        hScroll.addView(rows)
        return hScroll
    }

    private fun buildPcKeyboard(): View {
        val col = LinearLayout(ctx).apply {
            orientation = VERTICAL
            setPadding(dp(6), dp(6), dp(6), dp(8))
        }

        val modRow = LinearLayout(ctx).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(34)).apply {
                bottomMargin = dp(6)
            }
        }
        modRow.addView(makeKeyCap(
            if (comboHoldMode) "组合键:开" else "组合键:关",
            1.5f,
            if (comboHoldMode) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD_ALT
        ) {
            comboHoldMode = !comboHoldMode
            if (!comboHoldMode) clearModifiers()
            renderTab()
        })
        modRow.addView(makeKeyCap("Ctrl", 1f, if (modCtrl) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD) {
            modCtrl = !modCtrl; renderTab()
        })
        modRow.addView(makeKeyCap("Shift", 1f, if (modShift) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD) {
            modShift = !modShift; renderTab()
        })
        modRow.addView(makeKeyCap("Alt", 1f, if (modAlt) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD) {
            modAlt = !modAlt; renderTab()
        })
        modRow.addView(makeKeyCap("Win", 1f, if (modWin) UiKit.ACCENT_BLUE else UiKit.DRAWER_CARD, last = true) {
            modWin = !modWin; renderTab()
        })
        col.addView(modRow)

        if (pcPage == 0) {
            val rows = listOf(
                listOf("1", "2", "3", "4", "5", "6", "7", "8", "9", "0"),
                listOf("Q", "W", "E", "R", "T", "Y", "U", "I", "O", "P"),
                listOf("A", "S", "D", "F", "G", "H", "J", "K", "L", "Bksp"),
                listOf("Z", "X", "C", "V", "B", "N", "M", "Space", "Enter")
            )
            for (rKeys in rows) {
                val r = LinearLayout(ctx).apply {
                    orientation = HORIZONTAL
                    layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(36)).apply {
                        bottomMargin = dp(5)
                    }
                }
                rKeys.forEachIndexed { idx, k ->
                    val label = when (k) {
                        "Bksp" -> "⌫"
                        "Space" -> "Space"
                        "Enter" -> "Enter"
                        else -> k
                    }
                    val weight = when (k) {
                        "Space" -> 2.1f
                        "Enter", "Bksp" -> 1.4f
                        else -> 1f
                    }
                    val bg = if (k == "Enter" || k == "Bksp") UiKit.DRAWER_CARD_ALT else UiKit.DRAWER_CARD
                    r.addView(makeKeyCap(label, weight, bg, last = idx == rKeys.lastIndex) { triggerPcKey(k) })
                }
                col.addView(r)
            }
        } else {
            val rows = listOf(
                listOf("-", "=", "[", "]", "\\", ";", "'", ",", ".", "/"),
                listOf("F1", "F2", "F3", "F4", "PrtScr", "ScrLk", "Pause", "Esc", "Tab", "`"),
                listOf("F5", "F6", "F7", "F8", "Ins", "Home", "PgUp", "Caps", "Up", "Bksp"),
                listOf("F9", "F10", "F11", "F12", "Del", "End", "PgDn", "Left", "Down", "Right")
            )
            for (rKeys in rows) {
                val r = LinearLayout(ctx).apply {
                    orientation = HORIZONTAL
                    layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(36)).apply {
                        bottomMargin = dp(5)
                    }
                }
                rKeys.forEachIndexed { idx, k ->
                    val label = when (k) {
                        "Up" -> "▲"
                        "Down" -> "▼"
                        "Left" -> "◀"
                        "Right" -> "▶"
                        "Bksp" -> "⌫"
                        "PrtScr" -> "PrtSc"
                        else -> k
                    }
                    r.addView(makeKeyCap(label, 1f, UiKit.DRAWER_CARD, last = idx == rKeys.lastIndex) { triggerPcKey(k) })
                }
                col.addView(r)
            }
        }

        val pagerRow = LinearLayout(ctx).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            setPadding(0, dp(3), 0, dp(2))
        }
        pagerRow.addView(UiKit.label(
            ctx, "字母主键", 11.5f,
            if (pcPage == 0) Color.WHITE else Color.parseColor("#94A3B8"),
            bold = pcPage == 0,
            gravity = Gravity.CENTER
        ).apply {
            setPadding(dp(14), dp(5), dp(14), dp(5))
            background = UiKit.roundedBg(ctx, if (pcPage == 0) UiKit.ACCENT_BLUE else Color.TRANSPARENT, 10f)
            setOnClickListener { pcPage = 0; renderTab() }
        })
        pagerRow.addView(UiKit.label(
            ctx, "功能键 / 符号 / 方向", 11.5f,
            if (pcPage == 1) Color.WHITE else Color.parseColor("#94A3B8"),
            bold = pcPage == 1,
            gravity = Gravity.CENTER
        ).apply {
            setPadding(dp(14), dp(5), dp(14), dp(5))
            background = UiKit.roundedBg(ctx, if (pcPage == 1) UiKit.ACCENT_BLUE else Color.TRANSPARENT, 10f)
            layoutParams = LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                marginStart = dp(8)
            }
            setOnClickListener { pcPage = 1; renderTab() }
        })
        col.addView(pagerRow)
        return col
    }

    private fun makeKeyCap(label: String, weight: Float, bg: Int, last: Boolean = false, onClick: () -> Unit): TextView =
        TextView(ctx).apply {
            text = label
            val sz = when {
                label.length >= 5 -> 9.5f
                label.length >= 3 -> 10.5f
                else -> 12f
            }
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, sz)
            setTextColor(Color.WHITE)
            includeFontPadding = false
            isSingleLine = true
            setTypeface(null, Typeface.BOLD)
            gravity = Gravity.CENTER
            setPadding(dp(2), 0, dp(2), 0)
            background = UiKit.roundedBg(ctx, bg, 7f)
            layoutParams = LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, weight).apply {
                marginEnd = if (last) 0 else dp(4)
            }
            UiKit.attachPressAnim(this, 0.92f)
            setOnClickListener { onClick() }
        }

    private fun triggerPcKey(token: String) {
        val wk = if (token.length == 1 && token[0] in 'A'..'Z') {
            KeyMapper.mapChar(token[0].lowercaseChar())
        } else {
            KeyMapper.mapSpecialName(token)
        } ?: return
        onSendKey(wk, modCtrl, modShift, modAlt, modWin)
        if (!comboHoldMode && (modCtrl || modShift || modAlt || modWin)) {
            clearModifiers()
            renderTab()
        }
    }

    private fun clearModifiers() {
        modCtrl = false
        modShift = false
        modAlt = false
        modWin = false
    }
}
