package com.uulite.remote

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack

/**
 * Low-latency stereo 48 kHz PCM audio player fed by Rust IMA-ADPCM (`UA`) datagrams.
 */
class AudioRenderer {
    private val lock = Any()
    private var track: AudioTrack? = null
    private var sampleRate: Int = 0
    @Volatile
    var enabled: Boolean = true

    fun writePcm(sr: Int, pcm: ShortArray) {
        if (!enabled || pcm.isEmpty()) return
        synchronized(lock) {
            if (track == null || sampleRate != sr) {
                releaseLocked()
                initLocked(sr)
            }
            val t = track ?: return
            try {
                t.write(pcm, 0, pcm.size, AudioTrack.WRITE_NON_BLOCKING)
            } catch (_: Throwable) {
            }
        }
    }

    private fun initLocked(sr: Int) {
        try {
            val minBuf = AudioTrack.getMinBufferSize(
                sr,
                AudioFormat.CHANNEL_OUT_STEREO,
                AudioFormat.ENCODING_PCM_16BIT
            ).coerceAtLeast(sr / 25 * 4)
            val t = AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(sr)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                        .build()
                )
                .setBufferSizeInBytes(minBuf * 2)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .build()
            t.play()
            track = t
            sampleRate = sr
        } catch (_: Throwable) {
            releaseLocked()
        }
    }

    private fun releaseLocked() {
        val t = track
        track = null
        sampleRate = 0
        if (t != null) {
            try {
                t.stop()
            } catch (_: Throwable) {
            }
            try {
                t.release()
            } catch (_: Throwable) {
            }
        }
    }

    fun release() {
        synchronized(lock) {
            releaseLocked()
        }
    }
}
