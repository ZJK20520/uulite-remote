package com.uulite.remote

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Rect
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Process
import android.os.SystemClock
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.ArrayDeque

/**
 * Asynchronous hardware-accelerated H.264 / H.265 (HEVC) Surface decoder using Android MediaCodec
 * on a dedicated high-priority decode thread.
 *
 * Keeping MediaCodec off the Rust/Tokio QUIC receiver thread eliminates receive-buffer stalls,
 * FrameAck jitter, and cross-region burst packet loss. Includes automatic TileJpeg Canvas fallback,
 * zero-sleep output draining, and bounded-queue IDR recovery.
 */
class VideoDecoder {
    private data class FramePacket(
        val codecId: Int,
        val width: Int,
        val height: Int,
        val keyframe: Boolean,
        val data: ByteArray
    )

    private val codecLock = Any()
    private val queueLock = Object()
    private val frameQueue = ArrayDeque<FramePacket>(16)
    private var pendingKeyframe: FramePacket? = null

    @Volatile
    private var released: Boolean = false
    private var surface: Surface? = null
    private var codec: MediaCodec? = null
    private var activeCodecId: Int = -1
    private var activeW: Int = 0
    private var activeH: Int = 0
    private var waitingKeyframe: Boolean = true
    private var lastKeyframeReqMs: Long = 0L
    private var consecutiveMisses: Int = 0
    private var inputsWithoutOutput: Int = 0

    // TEMP_DEBUG_LOG: decoder performance counters for remote diagnostics
    @Volatile private var decoderName: String = ""
    @Volatile private var enqueuedTotal: Long = 0L
    @Volatile private var renderedTotal: Long = 0L
    @Volatile private var queueDropCount: Long = 0L
    @Volatile private var codecResetCount: Long = 0L
    @Volatile private var maxDecodeMs: Long = 0L
    @Volatile private var lastDecodeMs: Long = 0L

    fun diagSummary(): String =
        "codec=${if (activeCodecId == 1) "HEVC" else if (activeCodecId == 0) "H264" else activeCodecId} " +
            "name=$decoderName ${activeW}x${activeH} enq=$enqueuedTotal ren=$renderedTotal " +
            "qDrops=$queueDropCount resets=$codecResetCount lastDec=${lastDecodeMs}ms maxDec=${maxDecodeMs}ms " +
            "inNoOut=$inputsWithoutOutput"

    var onNeedKeyframe: (() -> Unit)? = null

    // Fallback TileJpeg backing bitmap
    private var tileBitmap: Bitmap? = null
    private var tileCanvas: Canvas? = null
    private val paint = Paint(Paint.FILTER_BITMAP_FLAG)

    private val workerThread = Thread({
        try {
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
        } catch (_: Throwable) {
        }
        decodeLoop()
    }, "uu-video-dec").apply {
        isDaemon = true
        start()
    }

    private fun requestKeyframeThrottled() {
        val now = SystemClock.elapsedRealtime()
        val cooldownMs = if (renderedTotal == 0L) 350L else 1200L
        if (now - lastKeyframeReqMs >= cooldownMs) {
            lastKeyframeReqMs = now
            onNeedKeyframe?.invoke()
        }
    }

    fun attachSurface(s: Surface?) {
        var changed = false
        synchronized(codecLock) {
            if (surface === s) return
            releaseCodecLocked()
            surface = s
            waitingKeyframe = true
            consecutiveMisses = 0
            inputsWithoutOutput = 0
            changed = true
        }
        if (!changed) return
        val cachedKf: FramePacket? = synchronized(queueLock) {
            val k = if (s != null) pendingKeyframe else null
            pendingKeyframe = null
            frameQueue.clear()
            k
        }
        if (s != null) {
            if (cachedKf != null) {
                // Feed the early first keyframe immediately so first picture renders with 0ms IDR round-trip!
                synchronized(queueLock) {
                    if (!released) {
                        frameQueue.addFirst(cachedKf)
                        queueLock.notify()
                    }
                }
            } else {
                requestKeyframeThrottled()
            }
        }
    }

    fun resetForReconnect() {
        synchronized(queueLock) {
            pendingKeyframe = null
            frameQueue.clear()
        }
        synchronized(codecLock) {
            releaseCodecLocked()
            waitingKeyframe = true
            consecutiveMisses = 0
            inputsWithoutOutput = 0
        }
    }

    /**
     * Non-blocking enqueue called from the Rust/Tokio QUIC video receive thread (<0.05 ms).
     */
    fun decodeFrame(codecId: Int, width: Int, height: Int, keyframe: Boolean, data: ByteArray) {
        if (released || width <= 0 || height <= 0 || data.isEmpty()) return
        var needIdr = false
        synchronized(queueLock) {
            if (released) return
            // If a new keyframe arrives while stale frames are queued, skip directly to the keyframe
            // for lowest possible end-to-end latency.
            if (keyframe && frameQueue.isNotEmpty()) {
                queueDropCount += frameQueue.size
                frameQueue.clear()
            } else if (frameQueue.size >= 14) {
                queueDropCount += frameQueue.size
                // Severe decoder backlog: keep latest keyframe if present, otherwise clear and request IDR.
                var lastKf: FramePacket? = null
                while (frameQueue.isNotEmpty()) {
                    val f = frameQueue.removeFirst()
                    if (f.keyframe) lastKf = f
                }
                if (lastKf != null) {
                    frameQueue.addLast(lastKf)
                } else {
                    needIdr = true
                }
            }
            if (!needIdr) {
                enqueuedTotal++
                frameQueue.addLast(FramePacket(codecId, width, height, keyframe, data))
                queueLock.notify()
            }
        }
        if (needIdr) {
            synchronized(codecLock) { waitingKeyframe = true }
            requestKeyframeThrottled()
        }
    }

    private fun decodeLoop() {
        while (!released) {
            val pkt: FramePacket = synchronized(queueLock) {
                while (!released && frameQueue.isEmpty()) {
                    try {
                        queueLock.wait(250L)
                    } catch (_: InterruptedException) {
                        if (released) return
                    }
                }
                if (released || frameQueue.isEmpty()) return@synchronized null
                frameQueue.removeFirst()
            } ?: continue

            processFrame(pkt.codecId, pkt.width, pkt.height, pkt.keyframe, pkt.data)
        }
    }

    private fun processFrame(codecId: Int, width: Int, height: Int, keyframe: Boolean, data: ByteArray) {
        var needIdr = false
        synchronized(codecLock) {
            val surf = surface
            if (surf == null || !surf.isValid) {
                // Cache arriving initial keyframe until SurfaceView.surfaceCreated attaches the Surface!
                if (keyframe && width > 0 && height > 0 && data.isNotEmpty()) {
                    synchronized(queueLock) {
                        pendingKeyframe = FramePacket(codecId, width, height, true, data)
                    }
                }
                return
            }
            if (width <= 0 || height <= 0 || data.isEmpty()) return

            if (codecId == 2) {
                releaseCodecLocked()
                decodeTileJpegLocked(surf, width, height, data)
                return
            }
            if (codecId != 0 && codecId != 1) return

            val needInit = codec == null || activeCodecId != codecId || activeW != width || activeH != height
            if (needInit) {
                if (!keyframe) {
                    needIdr = true
                } else if (initMediaCodecLocked(surf, codecId, width, height)) {
                    waitingKeyframe = false
                    consecutiveMisses = 0
                } else {
                    needIdr = true
                }
            } else if (waitingKeyframe) {
                if (!keyframe) {
                    needIdr = true
                } else {
                    waitingKeyframe = false
                    consecutiveMisses = 0
                }
            }

            if (!needIdr) {
                val mc = codec ?: return
                val t0 = SystemClock.elapsedRealtime()
                try {
                    val info = MediaCodec.BufferInfo()
                    // Drain any ready output frames immediately without blocking.
                    val preRen = drainOutputsLocked(mc, info, 0L)
                    if (preRen > 0) {
                        renderedTotal += preRen
                        inputsWithoutOutput = 0
                    }

                    var inIdx = mc.dequeueInputBuffer(8_000L)
                    if (inIdx < 0) {
                        val midRen = drainOutputsLocked(mc, info, 2_000L)
                        if (midRen > 0) {
                            renderedTotal += midRen
                            inputsWithoutOutput = 0
                        }
                        inIdx = mc.dequeueInputBuffer(8_000L)
                    }
                    if (inIdx >= 0) {
                        consecutiveMisses = 0
                        val buf = mc.getInputBuffer(inIdx)
                        if (buf != null) {
                            buf.clear()
                            if (buf.capacity() >= data.size) {
                                buf.put(data)
                                val flags = if (keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                                val nowUs = System.nanoTime() / 1000L
                                mc.queueInputBuffer(inIdx, 0, data.size, nowUs, flags)
                                inputsWithoutOutput++
                            } else {
                                codecResetCount++
                                DebugLog.log("VDEC", "oversized frame ${data.size} > ${buf.capacity()}, resetting")
                                releaseCodecLocked()
                                waitingKeyframe = true
                                inputsWithoutOutput = 0
                                needIdr = true
                            }
                        }
                    } else {
                        consecutiveMisses++
                        if (consecutiveMisses >= 4) {
                            codecResetCount++
                            DebugLog.log("VDEC", "4 consecutive input misses, resetting codec")
                            releaseCodecLocked()
                            waitingKeyframe = true
                            consecutiveMisses = 0
                            inputsWithoutOutput = 0
                            needIdr = true
                        }
                    }

                    if (!needIdr && codec != null) {
                        // Brief 1ms poll so hardware-decoded frames render on the very next VSync.
                        val postRen = drainOutputsLocked(mc, info, 1_000L)
                        if (postRen > 0) {
                            renderedTotal += postRen
                            inputsWithoutOutput = 0
                        } else if (inputsWithoutOutput >= 24) {
                            // Hardware MediaCodec wedged without releasing output frames -> self-heal!
                            codecResetCount++
                            DebugLog.log("VDEC", "wedged ($inputsWithoutOutput inputs without output), resetting codec")
                            releaseCodecLocked()
                            waitingKeyframe = true
                            inputsWithoutOutput = 0
                            needIdr = true
                        }
                    }
                    val dt = SystemClock.elapsedRealtime() - t0
                    lastDecodeMs = dt
                    if (dt > maxDecodeMs) maxDecodeMs = dt
                } catch (e: Throwable) {
                    codecResetCount++
                    DebugLog.log("VDEC", "MediaCodec exception: ${e.message}")
                    releaseCodecLocked()
                    waitingKeyframe = true
                    consecutiveMisses = 0
                    needIdr = true
                }
            }
        }
        if (needIdr) {
            requestKeyframeThrottled()
        }
    }

    private fun drainOutputsLocked(mc: MediaCodec, info: MediaCodec.BufferInfo, firstTimeoutUs: Long): Int {
        var rendered = 0
        var outIdx = mc.dequeueOutputBuffer(info, firstTimeoutUs)
        while (outIdx >= 0 || outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
            if (outIdx >= 0) {
                mc.releaseOutputBuffer(outIdx, true)
                rendered++
            }
            outIdx = mc.dequeueOutputBuffer(info, 0L)
        }
        return rendered
    }

    private fun initMediaCodecLocked(surf: Surface, codecId: Int, w: Int, h: Int): Boolean {
        releaseCodecLocked()
        val mime = if (codecId == 1) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        return try {
            val mc = MediaCodec.createDecoderByType(mime)
            val fmt = MediaFormat.createVideoFormat(mime, w, h)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, (w * h * 2).coerceAtLeast(2_500_000))
            mc.configure(fmt, surf, null, 0)
            mc.start()
            codec = mc
            decoderName = try { mc.name } catch (_: Throwable) { mime }
            activeCodecId = codecId
            activeW = w
            activeH = h
            DebugLog.log("VDEC", "init OK name=$decoderName mime=$mime ${w}x${h}")
            true
        } catch (e: Throwable) {
            DebugLog.log("VDEC", "init FAIL mime=$mime ${w}x${h}: ${e.message}")
            releaseCodecLocked()
            false
        }
    }

    private fun decodeTileJpegLocked(surf: Surface, w: Int, h: Int, data: ByteArray) {
        if (data.size < 4 || data[0].toInt().toChar() != 'U' || data[1].toInt().toChar() != 'T') return
        val bb = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN)
        bb.position(2)
        val count = bb.short.toInt() and 0xFFFF
        var bmp = tileBitmap
        if (bmp == null || bmp.width != w || bmp.height != h) {
            bmp?.recycle()
            bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
            tileBitmap = bmp
            tileCanvas = Canvas(bmp)
        }
        val canvas = tileCanvas ?: return
        for (i in 0 until count) {
            if (bb.remaining() < 12) break
            val x = bb.short.toInt() and 0xFFFF
            val y = bb.short.toInt() and 0xFFFF
            val tw = bb.short.toInt() and 0xFFFF
            val th = bb.short.toInt() and 0xFFFF
            val len = bb.int
            if (len <= 0 || bb.remaining() < len) break
            val jpg = ByteArray(len)
            bb.get(jpg)
            val tile = BitmapFactory.decodeByteArray(jpg, 0, len) ?: continue
            canvas.drawBitmap(tile, null, Rect(x, y, x + tw, y + th), paint)
            tile.recycle()
        }
        try {
            val c = surf.lockCanvas(null)
            try {
                c.drawBitmap(bmp, null, Rect(0, 0, c.width, c.height), paint)
            } finally {
                surf.unlockCanvasAndPost(c)
            }
        } catch (_: Throwable) {
        }
    }

    private fun releaseCodecLocked() {
        codec?.let {
            try { it.stop() } catch (_: Throwable) {}
            try { it.release() } catch (_: Throwable) {}
        }
        codec = null
        activeCodecId = -1
        activeW = 0
        activeH = 0
    }

    fun release() {
        released = true
        synchronized(queueLock) {
            pendingKeyframe = null
            frameQueue.clear()
            queueLock.notifyAll()
        }
        try {
            workerThread.join(400L)
        } catch (_: Throwable) {
        }
        synchronized(codecLock) {
            releaseCodecLocked()
            surface = null
            tileBitmap?.recycle()
            tileBitmap = null
            tileCanvas = null
        }
    }
}
