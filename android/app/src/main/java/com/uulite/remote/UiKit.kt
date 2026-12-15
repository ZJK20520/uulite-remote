package com.uulite.remote

import android.content.Context
import android.graphics.Color
import android.graphics.Outline
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewOutlineProvider
import android.view.animation.OvershootInterpolator
import android.view.animation.PathInterpolator
import android.widget.ImageView
import android.widget.TextView
import androidx.annotation.DrawableRes

object UiKit {
    const val ACCENT_BLUE = 0xFF1677FF.toInt()
    const val TEXT_DARK = 0xFF111827.toInt()
    const val TEXT_SUB = 0xFF64748B.toInt()
    const val TEXT_MUTED = 0xFF94A3B8.toInt()
    const val BG_LIGHT = 0xFFF4F6FA.toInt()
    const val DIVIDER_LIGHT = 0xFFEEF2F7.toInt()
    const val ONLINE_GREEN = 0xFF22C55E.toInt()
    const val DANGER_RED = 0xFFEF4444.toInt()
    const val BADGE_AMBER = 0xFFA16207.toInt()

    // Dark viewer drawer palette (matching screen recording)
    const val DRAWER_BG = 0xF51A1D24.toInt()
    const val DRAWER_CARD = 0xFF262A33.toInt()
    const val DRAWER_CARD_ALT = 0xFF323744.toInt()
    const val DRAWER_DIVIDER = 0x22FFFFFF
    const val DOCK_BG = 0xE0161920.toInt()

    val EASE_OUT = PathInterpolator(0.22f, 1f, 0.36f, 1f)
    val SPRING_POP = OvershootInterpolator(1.25f)

    fun dp(ctx: Context, v: Int): Int = (v * ctx.resources.displayMetrics.density).toInt()
    fun dpF(ctx: Context, v: Float): Float = v * ctx.resources.displayMetrics.density

    /** Tactile iOS/HyperOS-style press-scale animation (never consumes clicks). */
    fun attachPressAnim(view: View, pressedScale: Float = 0.965f) {
        view.setOnTouchListener { v, ev ->
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.animate().cancel()
                    v.animate().scaleX(pressedScale).scaleY(pressedScale).setDuration(85L)
                        .setInterpolator(EASE_OUT).start()
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    v.animate().cancel()
                    v.animate().scaleX(1f).scaleY(1f).setDuration(160L)
                        .setInterpolator(SPRING_POP).start()
                }
            }
            false
        }
    }

    /**
     * Creates a crisp CJK-aligned TextView with `includeFontPadding = false` (fixes Android vertical
     * misalignment inside pills/badges/buttons) and DIP-locked sizing so large OS font scales never
     * overflow compact controls.
     */
    fun label(
        ctx: Context,
        text: String,
        sizeDp: Float,
        color: Int,
        bold: Boolean = false,
        maxLines: Int = 1,
        gravity: Int = Gravity.START or Gravity.CENTER_VERTICAL
    ): TextView = TextView(ctx).apply {
        this.text = text
        setTextSize(TypedValue.COMPLEX_UNIT_DIP, sizeDp)
        setTextColor(color)
        includeFontPadding = false
        setTypeface(null, if (bold) Typeface.BOLD else Typeface.NORMAL)
        this.gravity = gravity
        if (maxLines > 0) {
            this.maxLines = maxLines
            if (maxLines == 1) {
                isSingleLine = true
                ellipsize = TextUtils.TruncateAt.END
            }
        }
    }

    fun roundedBg(
        ctx: Context,
        color: Int,
        radiusDp: Float = 16f,
        strokeColor: Int = 0,
        strokeDp: Float = 1f
    ): GradientDrawable = GradientDrawable().apply {
        shape = GradientDrawable.RECTANGLE
        cornerRadius = dpF(ctx, radiusDp)
        setColor(color)
        if (strokeColor != 0) {
            setStroke(dpF(ctx, strokeDp).toInt().coerceAtLeast(1), strokeColor)
        }
    }

    fun cardBg(ctx: Context, cfg: ConfigStore, radiusDp: Float = 16f): GradientDrawable {
        return when (cfg.wallpaperStyle) {
            "liquid" -> roundedBg(
                ctx,
                Color.argb(cfg.glassAlpha, 255, 255, 255),
                radiusDp,
                Color.argb(185, 255, 255, 255),
                1f
            )
            "wallpaper" -> roundedBg(
                ctx,
                Color.argb(236, 255, 255, 255),
                radiusDp,
                Color.argb(110, 255, 255, 255),
                1f
            )
            else -> roundedBg(ctx, Color.WHITE, radiusDp)
        }
    }

    fun iconView(ctx: Context, @DrawableRes resId: Int, sizeDp: Int, tint: Int): ImageView =
        ImageView(ctx).apply {
            setImageResource(resId)
            setColorFilter(tint)
            scaleType = ImageView.ScaleType.FIT_CENTER
            layoutParams = android.widget.LinearLayout.LayoutParams(dp(ctx, sizeDp), dp(ctx, sizeDp))
        }

    fun clipRounded(view: View, radiusPx: Float) {
        view.outlineProvider = object : ViewOutlineProvider() {
            override fun getOutline(v: View, outline: Outline) {
                outline.setRoundRect(0, 0, v.width, v.height, radiusPx)
            }
        }
        view.clipToOutline = true
    }

    fun win11FallbackDrawable(): Drawable = GradientDrawable(
        GradientDrawable.Orientation.TL_BR,
        intArrayOf(
            Color.parseColor("#38BDF8"),
            Color.parseColor("#2563EB"),
            Color.parseColor("#1E3A8A")
        )
    )

    fun presetWallpaperDrawable(name: String): Drawable {
        val colors = when (name) {
            "sunset" -> intArrayOf(
                Color.parseColor("#FDE68A"),
                Color.parseColor("#F472B6"),
                Color.parseColor("#7C3AED")
            )
            "mist" -> intArrayOf(
                Color.parseColor("#E0F2FE"),
                Color.parseColor("#93C5FD"),
                Color.parseColor("#6366F1")
            )
            "bamboo" -> intArrayOf(
                Color.parseColor("#CCFBF1"),
                Color.parseColor("#34D399"),
                Color.parseColor("#0F766E")
            )
            else -> intArrayOf(
                Color.parseColor("#DBEAFE"),
                Color.parseColor("#818CF8"),
                Color.parseColor("#38BDF8")
            )
        }
        return GradientDrawable(GradientDrawable.Orientation.TL_BR, colors)
    }
}
