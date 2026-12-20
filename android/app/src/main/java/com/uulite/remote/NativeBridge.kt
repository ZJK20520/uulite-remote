package com.uulite.remote

object NativeBridge {
    init {
        System.loadLibrary("uulite_android")
    }

    interface SessionCallback {
        fun onStatus(state: String, detail: String)
        fun onWelcome(hostName: String, width: Int, height: Int, fps: Int, codec: Int, linkMode: String)
        fun onDisplayList(displaysJson: String, activeIndex: Int)
        fun onControlModeResult(controlling: Boolean, holder: String)
        fun onStats(rttMs: Int, fps: Int, kbps: Int)
        fun onVideoFrame(codec: Int, width: Int, height: Int, keyframe: Boolean, data: ByteArray)
        fun onAudioPcm(sampleRate: Int, pcm: ShortArray)
        fun onClipboardText(text: String) {}
        fun onPrivacyState(enabled: Boolean, error: String) {}
    }

    external fun nativeDiscoverLan(room: String, secret: String, timeoutMs: Int): String
    external fun nativeFetchPeers(
        serverUrl: String,
        room: String,
        secret: String,
        deviceName: String,
        deviceId: String,
        checkPrivate: Boolean
    ): String
    external fun nativeParseShareUri(raw: String): String
    external fun nativeFetchWallpaper(
        primaryAddr: String,
        fallbackAddr: String,
        roomSecret: String
    ): ByteArray?
    external fun nativeFetchHostInfo(
        primaryAddr: String,
        fallbackAddr: String,
        roomSecret: String
    ): String
    external fun nativeRunHostAction(
        primaryAddr: String,
        fallbackAddr: String,
        roomSecret: String,
        clientName: String,
        clientId: String,
        action: String
    ): String
    external fun nativeSendWol(macAddr: String): Boolean
    external fun nativeClearRouteCache()

    external fun nativeConnect(
        primaryAddr: String,
        fallbackAddr: String,
        roomSecret: String,
        clientName: String,
        clientId: String,
        viewOnly: Boolean,
        fps: Int,
        kbps: Int,
        preferHevc: Boolean,
        callback: SessionCallback
    ): Long

    external fun nativeSendMouseMove(handle: Long, nx: Float, ny: Float, reliable: Boolean)
    external fun nativeSendMouseButton(handle: Long, button: Int, down: Boolean)
    external fun nativeSendMouseWheel(handle: Long, dx: Int, dy: Int)
    external fun nativeSendKey(handle: Long, vk: Int, scan: Int, down: Boolean)
    external fun nativeSelectMonitor(handle: Long, index: Int)
    external fun nativeSetStreamParams(handle: Long, fps: Int, kbps: Int)
    external fun nativeSetControlMode(handle: Long, wantControl: Boolean)
    external fun nativeRequestKeyframe(handle: Long)
    external fun nativeSendHostAction(handle: Long, action: String)
    external fun nativeSetPrivacyScreen(handle: Long, enabled: Boolean)
    external fun nativeSetAudio(handle: Long, enabled: Boolean)
    external fun nativeSetPreferCodec(handle: Long, preferHevc: Boolean)
    external fun nativeSendClipboard(handle: Long, text: String)
    external fun nativeSendWatchAnnotation(
        handle: Long,
        coords: FloatArray,
        color: Int,
        width: Int,
        fadeMs: Int,
        clear: Boolean
    )
    external fun nativeDisconnect(handle: Long)
}
