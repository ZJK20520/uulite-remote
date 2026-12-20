package com.uulite.remote

import android.app.AlertDialog
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.widget.FrameLayout
import android.widget.TextView

/** Transparent outside the keys during control. Editing never sends remote input. */
class FloatingKeyPad(
    context: Context,
    private val tr: (String, String) -> String,
    private val send: (Int, KeyMapper.WinKey, Boolean) -> Unit
) : FrameLayout(context) {
    private val prefs = context.getSharedPreferences("remote_input", Context.MODE_PRIVATE)
    private fun dp(n: Int) = UiKit.dp(context, n)
    private val defaults = listOf("W", "A", "S", "D", "Shift", "Space")
    private val labels = defaults.mapIndexed { i, value -> prefs.getString("pad_$i", value) ?: value }.toMutableList()
    private val choices = listOf("Shift", "Ctrl", "Alt", "Space", "Esc", "Tab", "Enter",
        "Up", "Down", "Left", "Right", "Bksp", "Del") + ('A'..'Z').map { it.toString() } +
        ('0'..'9').map { it.toString() } + (1..12).map { "F$it" }
    private val held = mutableMapOf<Int, KeyMapper.WinKey>()
    private val sizePx = dp(48)
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    private val buttons = mutableListOf<TextView>()
    private val done = TextView(context)
    var editing = false
        private set

    init {
        isMotionEventSplittingEnabled = true
        for (i in labels.indices) {
            val button = TextView(context).apply {
                gravity = Gravity.CENTER
                textSize = 13f
                text = labels[i]
                setTextColor(Color.WHITE)
                setOnClickListener { if (editing) pick(i) }
            }
            buttons.add(button)
            addView(button, LayoutParams(sizePx, sizePx))
            bind(button, i)
            paint(i)
        }
        done.apply {
            text = tr("拖动移位 · 点键改绑  |  完成", "Drag to move · Tap to bind  |  Done")
            textSize = 13f
            gravity = Gravity.CENTER
            setPadding(dp(14), 0, dp(14), 0)
            setTextColor(Color.WHITE)
            background = GradientDrawable().apply {
                setColor(Color.rgb(23, 90, 187))
                cornerRadius = dp(20).toFloat()
            }
            setOnClickListener { edit(false) }
            visibility = View.GONE
        }
        addView(done, LayoutParams(LayoutParams.WRAP_CONTENT, dp(40), Gravity.TOP or Gravity.CENTER_HORIZONTAL)
            .apply { topMargin = dp(8) })
    }

    private fun win(label: String): KeyMapper.WinKey? = when (label) {
        "Shift" -> KeyMapper.WinKey(KeyMapper.VK_SHIFT, KeyMapper.SCAN_SHIFT)
        "Ctrl" -> KeyMapper.WinKey(KeyMapper.VK_CTRL, KeyMapper.SCAN_CTRL)
        "Alt" -> KeyMapper.WinKey(KeyMapper.VK_ALT, KeyMapper.SCAN_ALT)
        else -> KeyMapper.mapSpecialName(if (label.length == 1) label.lowercase() else label)
    }

    private fun paint(i: Int) {
        buttons[i].background = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(when {
                editing -> 0xDE2158AB.toInt()
                held.containsKey(i) -> 0xEA1E87D8.toInt()
                else -> 0x95303B4C.toInt()
            })
            setStroke(dp(1), if (editing || i in held) Color.WHITE else 0x91FFFFFF.toInt())
        }
    }

    fun edit(enabled: Boolean) {
        releaseAll()
        editing = enabled
        isClickable = enabled
        done.visibility = if (enabled) View.VISIBLE else View.GONE
        setBackgroundColor(if (enabled) 0x43000000 else Color.TRANSPARENT)
        buttons.indices.forEach { paint(it) }
    }

    private fun pick(i: Int) {
        AlertDialog.Builder(context).setTitle(tr("修改按键", "Assign key"))
            .setSingleChoiceItems(choices.toTypedArray(), choices.indexOf(labels[i])) { dialog, index ->
                val name = choices[index]
                val other = labels.indexOf(name)
                val editor = prefs.edit()
                if (other >= 0 && other != i) {
                    labels[other] = labels[i]
                    buttons[other].text = labels[other]
                    editor.putString("pad_$other", labels[other])
                }
                labels[i] = name
                buttons[i].text = name
                editor.putString("pad_$i", name).apply()
                dialog.dismiss()
            }.show()
    }

    private fun end(i: Int) {
        val key = held.remove(i) ?: return
        send(i, key, false)
        paint(i)
    }

    fun releaseAll() { held.keys.toList().asReversed().forEach { end(it) } }

    // Store fractions of the usable canvas separately for portrait and landscape.
    private val axis get() = if (width >= height) "wide" else "tall"
    private val maxX get() = (width - sizePx - dp(56)).coerceAtLeast(1)
    private val topY get() = dp(54).coerceAtMost((height - sizePx).coerceAtLeast(0))
    private val rangeY get() = (height - sizePx - topY - dp(6)).coerceAtLeast(1)

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        releaseAll()
        layoutKeys()
    }

    fun resetPositions() {
        val editor = prefs.edit()
        for (i in buttons.indices) editor.remove("${axis}_x$i").remove("${axis}_y$i")
        editor.apply()
        layoutKeys()
    }

    private fun layoutKeys() {
        val step = dp(54)
        val bottom = (rangeY - dp(16)).coerceAtLeast(0)
        val x = listOf(dp(14)+step, dp(14), dp(14)+step, dp(14)+2*step, maxX-dp(16), maxX-dp(16))
        val y = listOf(bottom-step, bottom, bottom, bottom, bottom-step, bottom)
        for ((i, v) in buttons.withIndex()) {
            v.x = prefs.getFloat("${axis}_x$i", x[i].toFloat()/maxX).coerceIn(0f, 1f) * maxX
            v.y = topY + prefs.getFloat("${axis}_y$i", y[i].toFloat()/rangeY).coerceIn(0f, 1f) * rangeY
        }
    }

    private fun bind(button: TextView, i: Int) {
        var downX = 0f
        var downY = 0f
        var startX = 0f
        var startY = 0f
        var dragged = false
        var configuring = false
        button.setOnTouchListener { v, ev ->
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    configuring = editing
                    dragged = false
                    if (configuring) {
                        downX = ev.rawX
                        downY = ev.rawY
                        startX = v.x
                        startY = v.y
                    } else {
                        win(labels[i])?.let { key ->
                            held[i] = key
                            send(i, key, true)
                            paint(i)
                        }
                    }
                }
                MotionEvent.ACTION_MOVE -> if (configuring && editing) {
                    val dx = ev.rawX - downX
                    val dy = ev.rawY - downY
                    if (dragged || dx*dx + dy*dy > slop*slop) {
                        dragged = true
                        v.x = (startX + dx).coerceIn(0f, maxX.toFloat())
                        v.y = (startY + dy).coerceIn(topY.toFloat(), (topY + rangeY).toFloat())
                    }
                }
                MotionEvent.ACTION_UP -> {
                    if (configuring && editing) {
                        if (dragged) prefs.edit().putFloat("${axis}_x$i", v.x/maxX)
                            .putFloat("${axis}_y$i", (v.y-topY)/rangeY).apply()
                        else v.performClick()
                    } else end(i)
                }
                MotionEvent.ACTION_CANCEL -> end(i)
            }
            true
        }
    }
}
