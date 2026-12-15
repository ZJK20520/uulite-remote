package com.uulite.remote

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.os.SystemClock
import android.util.AttributeSet
import android.view.View

/**
 * Transparent overlay over the remote desktop SurfaceView that renders:
 *   1. Crisp virtual cursor indicator when using Trackpad mode on mobile.
 *   2. Smooth Watch-Mode freehand pen annotations (with auto-fade & undo/clear).
 */
class WatchDrawView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null
) : View(context, attrs) {

    data class Stroke(
        val pts: MutableList<Pair<Float, Float>>,
        val color: Int,
        val widthPx: Float,
        val fadeMs: Long,
        var createdMs: Long
    )

    private val strokes = mutableListOf<Stroke>()
    private var activeStroke: Stroke? = null
    private val path = Path()
    private val strokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
    }
    private val haloPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
        color = Color.argb(90, 15, 23, 42)
    }

    // Virtual cursor indicator (Trackpad mode)
    var showCursor: Boolean = false
        set(value) {
            field = value
            invalidate()
        }
    var cursorNormX: Float = 0.5f
    var cursorNormY: Float = 0.5f
    private val cursorFill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        color = Color.WHITE
    }
    private val cursorRing = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 4f
        color = Color.parseColor("#3272FA")
    }

    fun updateCursor(nx: Float, ny: Float) {
        cursorNormX = nx.coerceIn(0f, 1f)
        cursorNormY = ny.coerceIn(0f, 1f)
        if (showCursor) invalidate()
    }

    fun beginStroke(nx: Float, ny: Float, color: Int, widthDp: Float, fadeMs: Long) {
        val px = widthDp * resources.displayMetrics.density
        activeStroke = Stroke(
            pts = mutableListOf(nx.coerceIn(0f, 1f) to ny.coerceIn(0f, 1f)),
            color = color,
            widthPx = px,
            fadeMs = fadeMs,
            createdMs = SystemClock.uptimeMillis()
        )
        invalidate()
    }

    fun appendStroke(nx: Float, ny: Float) {
        val s = activeStroke ?: return
        val last = s.pts.lastOrNull()
        if (last != null) {
            val dx = nx - last.first
            val dy = ny - last.second
            if (dx * dx + dy * dy < 0.000006f) return
        }
        if (s.pts.size < 480) {
            s.pts.add(nx.coerceIn(0f, 1f) to ny.coerceIn(0f, 1f))
            invalidate()
        }
    }

    fun finishStroke(): Stroke? {
        val done = activeStroke ?: return null
        activeStroke = null
        done.createdMs = SystemClock.uptimeMillis()
        strokes.add(done)
        if (strokes.size > 80) strokes.removeAt(0)
        invalidate()
        return done
    }

    fun undo() {
        if (strokes.isNotEmpty()) {
            strokes.removeAt(strokes.lastIndex)
            invalidate()
        }
    }

    fun clearAll() {
        strokes.clear()
        activeStroke = null
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val w = width.toFloat().coerceAtLeast(1f)
        val h = height.toFloat().coerceAtLeast(1f)
        val now = SystemClock.uptimeMillis()

        val it = strokes.iterator()
        var hasFading = false
        while (it.hasNext()) {
            val s = it.next()
            if (s.fadeMs > 0 && now - s.createdMs >= s.fadeMs) {
                it.remove()
                continue
            }
            if (s.fadeMs > 0) hasFading = true
            val alpha = computeAlpha(now - s.createdMs, s.fadeMs)
            drawStroke(canvas, s, w, h, alpha)
        }
        activeStroke?.let { drawStroke(canvas, it, w, h, 1f) }

        if (showCursor) {
            val cx = cursorNormX * w
            val cy = cursorNormY * h
            val r = 7f * resources.displayMetrics.density
            canvas.drawCircle(cx, cy, r, cursorFill)
            canvas.drawCircle(cx, cy, r, cursorRing)
        }

        if (hasFading) {
            postInvalidateOnAnimation()
        }
    }

    private fun computeAlpha(elapsedMs: Long, fadeMs: Long): Float {
        if (fadeMs <= 0) return 1f
        if (elapsedMs >= fadeMs) return 0f
        val tail = (fadeMs / 3).coerceIn(400L, 1500L).coerceAtMost(fadeMs)
        val hold = fadeMs - tail
        return if (elapsedMs <= hold) 1f else (1f - (elapsedMs - hold).toFloat() / tail.toFloat()).coerceIn(0f, 1f)
    }

    private fun drawStroke(canvas: Canvas, s: Stroke, w: Float, h: Float, alpha: Float) {
        if (s.pts.isEmpty() || alpha <= 0.01f) return
        path.reset()
        val p0 = s.pts[0]
        path.moveTo(p0.first * w, p0.second * h)
        if (s.pts.size == 1) {
            path.lineTo(p0.first * w + 0.5f, p0.second * h + 0.5f)
        } else {
            for (i in 1 until s.pts.size - 1) {
                val pi = s.pts[i]
                val pn = s.pts[i + 1]
                path.quadTo(
                    pi.first * w,
                    pi.second * h,
                    (pi.first + pn.first) * 0.5f * w,
                    (pi.second + pn.second) * 0.5f * h
                )
            }
            val last = s.pts.last()
            path.lineTo(last.first * w, last.second * h)
        }
        haloPaint.strokeWidth = s.widthPx + 4f
        haloPaint.alpha = (95f * alpha).toInt()
        canvas.drawPath(path, haloPaint)

        strokePaint.color = s.color
        strokePaint.strokeWidth = s.widthPx
        strokePaint.alpha = (255f * alpha).toInt()
        canvas.drawPath(path, strokePaint)
    }
}
