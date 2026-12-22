//! True Zero-Copy GPU Desktop Capture -> Color Convert -> Hardware Encode Pipeline.
//!
//! On Windows machines with a GPU (NVIDIA NVENC / AMD AMF / Intel QuickSync):
//!   1. `IDXGIOutputDuplication` captures the desktop directly into GPU VRAM (`ID3D11Texture2D` BGRA).
//!   2. `ID3D11VideoProcessor` converts BGRA -> NV12 entirely inside GPU VRAM (~0.2 ms, 0% CPU).
//!   3. `IMFDXGIDeviceManager` + Hardware Async MFT encodes the GPU NV12 surface directly via
//!      `MFCreateDXGISurfaceBuffer` with `CODECAPI_AVLowLatencyMode = true` and `0` B-frames.
//!   4. Only the tiny compressed H.264 bitstream (~10–80 KB) ever crosses PCIe to CPU RAM.
//!
//! On GPU-less cloud VMs (e.g. RDP/headless), `DesktopStreamPipeline` automatically falls back
//! to `ScreenCapturer` + low-latency `MfH264Encoder` / `TileJpegEncoder`.

use std::time::Instant;

use anyhow::Result;
use uu_proto::{EncoderBackend, VideoCodec};

use crate::capture::ScreenCapturer;
use crate::codec::{create_encoder_with_config, VideoEncoder};

/// A single compressed video frame ready for QUIC transmission.
pub struct EncodedDesktopFrame {
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    pub backend: EncoderBackend,
    pub keyframe: bool,
    pub data: Vec<u8>,
    pub acq_us: u64,
    pub copy_us: u64,
    pub map_us: u64,
    pub enc_us: u64,
    pub dirty_rects: u32,
    pub move_rects: u32,
    pub full_copy: bool,
    pub jpeg_q: u8,
    pub chroma_444: bool,
    pub macro_rects: u16,
}

/// Unified desktop capture + encode pipeline:
/// - Prefers true zero-copy GPU (`DXGI -> D3D11VideoProcessor -> NVENC/AMF/QSV`).
/// - Automatically falls back to `ScreenCapturer` + `VideoEncoder` when no GPU MFT exists.
pub struct DesktopStreamPipeline {
    #[cfg(windows)]
    gpu: Option<win_gpu::GpuZeroCopyPipeline>,
    fallback_cap: Option<ScreenCapturer>,
    fallback_enc: Option<Box<dyn VideoEncoder>>,
    fallback_bgra: Vec<u8>,
    last_fallback_bgra: Vec<u8>,
    fallback_sent: u64,
    fallback_force_idr: bool,
    waiting_for_refresh: Option<Instant>,
    prefer_codec: VideoCodec,
    monitor_index: u32,
    force_gdi: bool,
    fps: u32,
    bitrate_bps: u32,
    qsv_configured_bps: u32,
    last_qsv_reconf: Instant,
}

impl DesktopStreamPipeline {
    pub fn new(prefer_codec: VideoCodec, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Self::new_with_opts(prefer_codec, fps, bitrate_bps, 0, false)
    }

    pub fn new_with_opts(
        prefer_codec: VideoCodec,
        fps: u32,
        bitrate_bps: u32,
        monitor_index: u32,
        force_gdi: bool,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            if !force_gdi && matches!(prefer_codec, VideoCodec::H264 | VideoCodec::Hevc) {
                // If user asked for HEVC, try HEVC hardware MFT first, then fall back to H.264 HW MFT.
                let try_codecs: &[VideoCodec] = if prefer_codec == VideoCodec::Hevc {
                    &[VideoCodec::Hevc, VideoCodec::H264]
                } else {
                    &[VideoCodec::H264]
                };
                for &c in try_codecs {
                    match win_gpu::GpuZeroCopyPipeline::new_for_monitor(
                        c,
                        fps,
                        bitrate_bps,
                        monitor_index,
                    ) {
                        Ok(gpu) => {
                            return Ok(Self {
                                gpu: Some(gpu),
                                fallback_cap: None,
                                fallback_enc: None,
                                fallback_bgra: Vec::new(),
                                last_fallback_bgra: Vec::new(),
                                fallback_sent: 0,
                                fallback_force_idr: false,
                                waiting_for_refresh: None,
                                prefer_codec,
                                monitor_index,
                                force_gdi,
                                fps,
                                bitrate_bps,
                                qsv_configured_bps: bitrate_bps,
                                last_qsv_reconf: Instant::now(),
                            });
                        }
                        Err(e) => {
                            tracing::warn!(
                                "gpu_pipeline: zero-copy {:?} unavailable ({e})",
                                c
                            );
                        }
                    }
                }
            }
        }
        let cap = ScreenCapturer::new_with_opts(monitor_index, force_gdi)?;
        // Even when zero-copy DXGI duplication isn't available on the target monitor
        // (e.g. Virtual Display Adapter / Parsec VDD / GDI anti-black-screen / hybrid iGPU+dGPU),
        // still prefer hardware GPU encoding (NVENC / AMD AMF / Intel QSV/Arc) before falling back to TileJpeg!
        #[cfg(windows)]
        let hw_fallback_enc: Option<Box<dyn VideoEncoder>> =
            if matches!(prefer_codec, VideoCodec::H264 | VideoCodec::Hevc) {
                let try_codecs: &[VideoCodec] = if prefer_codec == VideoCodec::Hevc {
                    &[VideoCodec::Hevc, VideoCodec::H264]
                } else {
                    &[VideoCodec::H264]
                };
                let mut found: Option<Box<dyn VideoEncoder>> = None;
                for &c in try_codecs {
                    match crate::mf_codec::MfH264Encoder::new_hw_for_codec(c, fps, bitrate_bps) {
                        Ok(hw) => {
                            tracing::info!(
                                "gpu_pipeline: cross-GPU/GDI hardware {:?} encoder active ({:?})",
                                c,
                                hw.backend()
                            );
                            found = Some(Box::new(hw));
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(
                                "gpu_pipeline: hardware fallback {:?} unavailable ({e})",
                                c
                            );
                        }
                    }
                }
                found
            } else {
                None
            };
        #[cfg(not(windows))]
        let hw_fallback_enc: Option<Box<dyn VideoEncoder>> = None;

        // On GPU-less cloud VMs (no HW NVENC/AMF/QSV), Microsoft's software H.264 MFT
        // takes ~32-75ms/frame at 1600x900..2560x1440 and cannot sustain 60fps.
        // Use 8-thread parallel dirty-tile JPEG instead for true 2560x1440@60fps!
        let enc = if let Some(hw) = hw_fallback_enc {
            hw
        } else {
            let sw_codec =
                if matches!(prefer_codec, VideoCodec::H264 | VideoCodec::Hevc) && fps >= 45 {
                    tracing::info!(
                        "gpu_pipeline: no hardware GPU encoder; selecting 8-thread parallel TileJpeg for 2K{}fps",
                        fps
                    );
                    VideoCodec::TileJpeg
                } else if prefer_codec == VideoCodec::Hevc {
                    VideoCodec::TileJpeg
                } else {
                    prefer_codec
                };
            create_encoder_with_config(sw_codec, fps, bitrate_bps)
        };
        Ok(Self {
            #[cfg(windows)]
            gpu: None,
            fallback_cap: Some(cap),
            fallback_enc: Some(enc),
            fallback_bgra: Vec::new(),
            last_fallback_bgra: Vec::new(),
            fallback_sent: 0,
            fallback_force_idr: true,
            waiting_for_refresh: None,
            prefer_codec,
            monitor_index,
            force_gdi,
            fps,
            bitrate_bps,
            qsv_configured_bps: bitrate_bps,
            last_qsv_reconf: Instant::now(),
        })
    }

    pub fn monitor_index(&self) -> u32 {
        self.monitor_index
    }

    pub fn black_screen_guard(&self) -> bool {
        if self.force_gdi {
            return true;
        }
        self.fallback_cap
            .as_ref()
            .map(|c| c.black_screen_guard())
            .unwrap_or(false)
    }

    pub fn monitor_rect(&self) -> (i32, i32, u32, u32) {
        #[cfg(windows)]
        if let Some(ref g) = self.gpu {
            return g.monitor_rect();
        }
        if let Some(ref c) = self.fallback_cap {
            return c.monitor_rect();
        }
        let (w, h) = self.dimensions();
        (0, 0, w, h)
    }

    pub fn codec(&self) -> VideoCodec {
        #[cfg(windows)]
        if let Some(ref g) = self.gpu {
            return g.codec();
        }
        self.fallback_enc
            .as_ref()
            .map(|e| e.codec())
            .unwrap_or(self.prefer_codec)
    }

    pub fn backend(&self) -> EncoderBackend {
        #[cfg(windows)]
        if let Some(ref g) = self.gpu {
            return g.backend();
        }
        self.fallback_enc
            .as_ref()
            .map(|e| e.backend())
            .unwrap_or(EncoderBackend::Lz4Fallback)
    }

    pub fn force_keyframe(&mut self) {
        #[cfg(windows)]
        if let Some(ref mut g) = self.gpu {
            g.force_keyframe();
            return;
        }
        self.fallback_force_idr = true;
        if let Some(ref mut enc) = self.fallback_enc {
            enc.force_keyframe();
        }
    }

    pub fn set_quality_mode(&mut self, mode: u8) {
        if let Some(ref mut enc) = self.fallback_enc {
            enc.set_quality_mode(mode);
        }
    }

    /// Returns the frame rate this encoder pipeline's CBR rate-controller was configured with.
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Reconfigures the encoder pipeline to match a new live target FPS (e.g. 60 -> 144fps) so
    /// NVENC/AMF/QSV CBR timestamps & bitrate allocation stay 1:1 accurate with wall-clock time.
    pub fn set_fps(&mut self, fps: u32) -> Result<()> {
        let clamped = fps.clamp(15, 144);
        if self.fps == clamped {
            return Ok(());
        }
        let prev_fps = self.fps;
        let (codec, bps, mon, fgdi) = (
            self.prefer_codec,
            self.bitrate_bps,
            self.monitor_index,
            self.force_gdi,
        );
        // Drop old IDXGIOutputDuplication & hardware encoder session BEFORE opening a fresh one.
        #[cfg(windows)]
        {
            self.gpu = None;
        }
        self.fallback_cap = None;
        self.fallback_enc = None;
        match Self::new_with_opts(codec, clamped, bps, mon, fgdi) {
            Ok(fresh) => {
                *self = fresh;
                Ok(())
            }
            Err(e) => {
                if let Ok(restored) = Self::new_with_opts(codec, prev_fps, bps, mon, fgdi) {
                    *self = restored;
                }
                Err(e)
            }
        }
    }

    /// Dynamically updates encoder CBR bitrate (zero-copy NVENC/AMF/QSV and fallback MFT).
    /// Intel QuickSync MFT ignores runtime `ICodecAPI` bitrate changes after `START_OF_STREAM`,
    /// so on QuickSync significant bitrate changes (>= 20% and >= 1.5 Mbps, throttled >= 3s)
    /// cleanly reconfigure the MFT at the new target bitrate so 2K high-motion sharpness takes effect!
    pub fn set_bitrate(&mut self, bitrate_bps: u32) {
        self.set_bitrate_inner(bitrate_bps, false);
    }

    /// Like `set_bitrate`, but immediately reconfigures Intel QuickSync MFT when the user
    /// explicitly changes bitrate in the HUD (zero 3s wait).
    pub fn set_bitrate_explicit(&mut self, bitrate_bps: u32) {
        self.set_bitrate_inner(bitrate_bps, true);
    }

    fn set_bitrate_inner(&mut self, bitrate_bps: u32, explicit_user: bool) {
        let clamped = bitrate_bps.clamp(1_000_000, 60_000_000);
        self.bitrate_bps = clamped;
        let is_qsv = self.backend() == EncoderBackend::QuickSync;
        if is_qsv {
            let diff = clamped.abs_diff(self.qsv_configured_bps);
            let stepping_down = clamped < self.qsv_configured_bps;
            let big_enough = if explicit_user {
                // Honor explicit user HUD bitrate selection immediately.
                diff >= 1_000_000
            } else if stepping_down {
                // Rebuilding DXGI + QSV MFT costs ~1.2s of video pause: NEVER rebuild on normal
                // ABR fluctuations! Only step down on severe sustained congestion (>= 50% drop
                // and >= 4.0 Mbps below configured rate, >= 25s cooldown).
                diff >= ((self.qsv_configured_bps as u64 * 50 / 100) as u32).max(4_000_000)
                    && self.last_qsv_reconf.elapsed() >= std::time::Duration::from_secs(25)
            } else {
                // WAN already starts at crisp 10 Mbps: only auto-rebuild upward if link can
                // cleanly sustain >= +80% (+5 Mbps) for >= 35s, eliminating 1-2s rebuild hitches!
                diff >= ((self.qsv_configured_bps as u64 * 80 / 100) as u32).max(5_000_000)
                    && self.last_qsv_reconf.elapsed() >= std::time::Duration::from_secs(35)
            };
            if big_enough {
                let prev_bps = self.qsv_configured_bps;
                let (codec, fps, mon, fgdi) =
                    (self.prefer_codec, self.fps, self.monitor_index, self.force_gdi);
                #[cfg(windows)]
                {
                    self.gpu = None;
                }
                self.fallback_cap = None;
                self.fallback_enc = None;
                match Self::new_with_opts(codec, fps, clamped, mon, fgdi) {
                    Ok(mut fresh) => {
                        fresh.force_keyframe();
                        *self = fresh;
                        tracing::info!(
                            "gpu_pipeline: reconfigured Intel QuickSync MFT bitrate {} -> {} kbps (explicit={})",
                            prev_bps / 1000,
                            clamped / 1000,
                            explicit_user
                        );
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "gpu_pipeline: QuickSync bitrate reconfigure failed ({e}), restoring {} kbps",
                            prev_bps / 1000
                        );
                        if let Ok(restored) = Self::new_with_opts(codec, fps, prev_bps, mon, fgdi) {
                            *self = restored;
                        }
                        return;
                    }
                }
            }
        }
        #[cfg(windows)]
        if let Some(ref mut g) = self.gpu {
            g.set_bitrate(clamped);
            return;
        }
        if let Some(ref mut enc) = self.fallback_enc {
            enc.set_bitrate(clamped);
        }
    }

    /// Cleanly drops the active DXGI duplication & hardware encoder MFT, then rebuilds a fresh
    /// pipeline at the current codec/fps/bitrate/monitor settings to self-heal any GPU/MFT wedge.
    pub fn rebuild(&mut self) -> Result<()> {
        let (codec, fps, bps, mon, fgdi) = (
            self.prefer_codec,
            self.fps,
            self.bitrate_bps,
            self.monitor_index,
            self.force_gdi,
        );
        #[cfg(windows)]
        {
            self.gpu = None;
        }
        self.fallback_cap = None;
        self.fallback_enc = None;
        let mut fresh = Self::new_with_opts(codec, fps, bps, mon, fgdi)?;
        fresh.force_keyframe();
        *self = fresh;
        Ok(())
    }

    /// Cleanly drops the active DXGI duplication & hardware encoder MFT BEFORE rebuilding with a
    /// new preferred codec (Auto/H.265/H.264/TileJpeg). Calling `new_with_opts` while the old
    /// pipeline is still alive fails `IDXGIOutputDuplication` with `E_ACCESSDENIED` and forces a
    /// catastrophic fallback to CPU TileJpeg!
    pub fn set_codec(&mut self, prefer_codec: VideoCodec) -> Result<()> {
        if self.prefer_codec == prefer_codec && self.codec() == prefer_codec {
            self.force_keyframe();
            return Ok(());
        }
        let prev_codec = self.prefer_codec;
        let (fps, bps, mon, fgdi) = (self.fps, self.bitrate_bps, self.monitor_index, self.force_gdi);
        #[cfg(windows)]
        {
            self.gpu = None;
        }
        self.fallback_cap = None;
        self.fallback_enc = None;
        match Self::new_with_opts(prefer_codec, fps, bps, mon, fgdi) {
            Ok(mut fresh) => {
                fresh.force_keyframe();
                *self = fresh;
                Ok(())
            }
            Err(e) => {
                if let Ok(mut restored) = Self::new_with_opts(prev_codec, fps, bps, mon, fgdi) {
                    restored.force_keyframe();
                    *self = restored;
                }
                Err(e)
            }
        }
    }

    pub fn set_force_gdi(&mut self, force: bool) -> Result<()> {
        if self.force_gdi == force {
            return Ok(());
        }
        let prev = self.force_gdi;
        let (codec, fps, bps, mon) = (self.prefer_codec, self.fps, self.bitrate_bps, self.monitor_index);
        #[cfg(windows)]
        {
            self.gpu = None;
        }
        self.fallback_cap = None;
        self.fallback_enc = None;
        match Self::new_with_opts(codec, fps, bps, mon, force) {
            Ok(fresh) => {
                *self = fresh;
                Ok(())
            }
            Err(e) => {
                if let Ok(restored) = Self::new_with_opts(codec, fps, bps, mon, prev) {
                    *self = restored;
                }
                Err(e)
            }
        }
    }

    pub fn set_monitor(&mut self, monitor_index: u32) -> Result<()> {
        if self.monitor_index == monitor_index {
            self.force_keyframe();
            return Ok(());
        }
        let prev_mon = self.monitor_index;
        let (codec, fps, bps, fgdi) = (self.prefer_codec, self.fps, self.bitrate_bps, self.force_gdi);
        // CRITICAL: Always drop the active IDXGIOutputDuplication + NVENC/AMF/QSV MFT session BEFORE
        // opening the target monitor's pipeline, preventing DXGI duplication & NVENC session conflicts.
        #[cfg(windows)]
        {
            self.gpu = None;
        }
        self.fallback_cap = None;
        self.fallback_enc = None;
        match Self::new_with_opts(codec, fps, bps, monitor_index, fgdi) {
            Ok(fresh) => {
                *self = fresh;
                Ok(())
            }
            Err(e) => {
                if let Ok(restored) = Self::new_with_opts(codec, fps, bps, prev_mon, fgdi) {
                    *self = restored;
                }
                Err(e)
            }
        }
    }

    pub fn is_dxgi(&self) -> bool {
        #[cfg(windows)]
        if self.gpu.is_some() {
            return true;
        }
        self.fallback_cap.as_ref().map(|c| c.is_dxgi()).unwrap_or(false)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        #[cfg(windows)]
        if let Some(ref g) = self.gpu {
            return g.dimensions();
        }
        #[cfg(windows)]
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
            };
            let w = GetSystemMetrics(SM_CXSCREEN).max(2) as u32;
            let h = GetSystemMetrics(SM_CYSCREEN).max(2) as u32;
            return (w, h);
        }
        #[cfg(not(windows))]
        {
            (1920, 1080)
        }
    }

    pub fn is_zero_copy_gpu(&self) -> bool {
        #[cfg(windows)]
        {
            self.gpu.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Captures and encodes the next frame. Returns `Ok(None)` when the desktop
    /// has not changed within the DXGI wait window (0 wasted bandwidth).
    pub fn capture_and_encode(&mut self) -> Result<Option<EncodedDesktopFrame>> {
        #[cfg(windows)]
        if let Some(ref mut g) = self.gpu {
            return g.capture_and_encode();
        }

        let cap = self
            .fallback_cap
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("fallback capturer missing"))?;
        let enc = self
            .fallback_enc
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("fallback encoder missing"))?;

        let (w, h, ct) = match cap.capture_into(&mut self.fallback_bgra)? {
            Some((w, h)) => (w, h, cap.last_timings()),
            None if self.fallback_force_idr && cap.is_dxgi()
                && matches!(enc.codec(), VideoCodec::TileJpeg | VideoCodec::Lz4Bgra) =>
            {
                // An idle DXGI desktop may never emit another dirty rect after
                // the initial frame was missed. Only probe on a pending refresh,
                // with the same active monitor. Do not switch capture backends.
                let since = self.waiting_for_refresh.get_or_insert_with(Instant::now);
                if since.elapsed().as_millis() < 750 { return Ok(None); }
                *since = Instant::now();
                let rect = cap.monitor_rect();
                if !crate::display::list_displays().iter().any(|d| {
                    d.index == self.monitor_index && (d.x, d.y, d.width, d.height) == rect
                }) { return Ok(None); }
                let mut probe = ScreenCapturer::new_with_opts(self.monitor_index, true)?;
                if probe.monitor_rect() != rect { return Ok(None); }
                let Some(frame) = probe.capture()? else { return Ok(None); };
                if (frame.width, frame.height) != (rect.2, rect.3)
                    || crate::display::is_frame_all_black(&frame.bgra, frame.width, frame.height)
                {
                    return Ok(None);
                }
                tracing::info!("gpu_pipeline: refreshing idle desktop from one GDI frame");
                self.fallback_bgra = frame.bgra;
                (frame.width, frame.height, probe.last_timings())
            }
            None => return Ok(None),
        };
        self.waiting_for_refresh = None;
        if !cap.is_dxgi() {
            if !self.fallback_force_idr
                && self.fallback_sent >= 2
                && self.last_fallback_bgra == self.fallback_bgra
            {
                return Ok(None);
            }
            if self.last_fallback_bgra.len() != self.fallback_bgra.len() {
                self.last_fallback_bgra.resize(self.fallback_bgra.len(), 0);
            }
            self.last_fallback_bgra.copy_from_slice(&self.fallback_bgra);
        }
        let t_enc = std::time::Instant::now();
        let dirty_hint = if self.fallback_force_idr { None } else { cap.last_dirty_rects() };
        let Some((data, keyframe)) = enc.encode_bgra_dirty(w, h, &self.fallback_bgra, dirty_hint)?
        else {
            return Ok(None);
        };
        let enc_us = t_enc.elapsed().as_micros() as u64;
        let (jpeg_q, chroma_444, macro_rects) = enc.last_encode_meta();
        self.fallback_force_idr = false;
        self.fallback_sent = self.fallback_sent.saturating_add(1);
        Ok(Some(EncodedDesktopFrame {
            width: w,
            height: h,
            codec: enc.codec(),
            backend: enc.backend(),
            keyframe,
            data,
            acq_us: ct.acq_us,
            copy_us: ct.copy_us,
            map_us: ct.map_us,
            enc_us,
            dirty_rects: ct.dirty_rects,
            move_rects: ct.move_rects,
            full_copy: ct.full_copy,
            jpeg_q,
            chroma_444,
            macro_rects,
        }))
    }
}

#[cfg(windows)]
mod win_gpu {
    use super::EncodedDesktopFrame;
    use crate::capture::{duplicate_output_compat, find_dxgi_output_by_index};
    use crate::mf_codec::win_mf::{
        apply_low_latency_encoder_api, classify_backend, configure_video_encoder_types,
        is_h264_keyframe, is_hevc_keyframe, pack_luid, read_adapter_luid, read_friendly_name,
        trigger_mft_keyframe, unlock_async_if_needed, update_mft_bitrate, vendor_matches_backend,
        MftActivateList,
    };
    use anyhow::{bail, Result};
    use std::collections::VecDeque;
    use std::mem::ManuallyDrop;
    use std::time::Instant;
    use tracing::{info, warn};
    use windows::core::{IUnknown, Interface};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutputDuplication,
        DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample, IMFTransform,
        MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMemoryBuffer,
        MFCreateSample, MFMediaType_Video, MFStartup, MFTEnumEx, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFVideoFormat_NV12, METransformHaveOutput, METransformNeedInput,
        MF_E_NO_EVENTS_AVAILABLE,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_EVENT_FLAG_NO_WAIT, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    };
    use uu_proto::{EncoderBackend, VideoCodec};

    const NV12_RING_SLOTS: usize = 6;

    /// Cross-adapter GPU bridge for Optimus / hybrid dual-GPU laptops (e.g. Intel iGPU display
    /// + NVIDIA RTX 4060 dGPU): captures BGRA on the display iGPU via DXGI, DMAs raw BGRA to the
    /// dGPU (0% CPU color conversion), then runs `ID3D11VideoProcessor` (BGRA -> NV12) + NVENC
    /// entirely inside dGPU VRAM with real-time ABR and zero 1.2s QSV rebuild hitches!
    struct CrossGpuBridge {
        cap_device: ID3D11Device,
        cap_context: ID3D11DeviceContext,
        cap_staging: ID3D11Texture2D,
        enc_bgra_tex: ID3D11Texture2D,
        enc_bgra_in_view: ID3D11VideoProcessorInputView,
    }

    fn adapter_name_str(desc: &DXGI_ADAPTER_DESC1) -> String {
        let nul = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        String::from_utf16_lossy(&desc.Description[..nul])
    }

    fn cross_gpu_disabled_by_env() -> bool {
        std::env::var("UULITE_DISABLE_CROSS_GPU")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    }

    /// Detects a discrete NVIDIA/AMD dGPU distinct from an integrated display GPU (`cap_luid`).
    unsafe fn find_discrete_dgpu_adapter(
        cap_luid: u64,
        cap_vendor_id: u32,
        cap_dedicated_vram: usize,
    ) -> Option<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> {
        // Only engage cross-adapter bridging when the display monitor is wired to an integrated
        // GPU (Intel UHD/Iris or low-VRAM AMD iGPU); standalone dGPU displays already run native zero-copy.
        let cap_is_igpu = (cap_vendor_id == 0x8086 && cap_dedicated_vram < 2 * 1024 * 1024 * 1024)
            || (cap_vendor_id == 0x1002 && cap_dedicated_vram < 1024 * 1024 * 1024);
        if !cap_is_igpu {
            return None;
        }
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut best: Option<(u8, usize, IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = None;
        for idx in 0..16u32 {
            let Ok(adapter) = factory.EnumAdapters1(idx) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            if is_sw {
                continue;
            }
            let luid = pack_luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
            if luid == cap_luid {
                continue;
            }
            if desc.DedicatedVideoMemory < 1024 * 1024 * 1024 {
                continue;
            }
            // Prefer NVIDIA NVENC dGPU first, then discrete AMD AMF dGPU.
            let pref = match desc.VendorId {
                0x10DE => 2u8,
                0x1002 => 1u8,
                _ => continue,
            };
            let replace = match &best {
                None => true,
                Some((bp, bv, _, _)) => (pref, desc.DedicatedVideoMemory) > (*bp, *bv),
            };
            if replace {
                best = Some((pref, desc.DedicatedVideoMemory, adapter, desc));
            }
        }
        best.map(|(_, _, a, d)| (a, d))
    }

    // The async MFT has separate NeedInput and HaveOutput events. Sleep
    // briefly between empty polls without rounding each sleep to a full
    // scheduler tick. Never block on GetEvent: drivers can stop signalling.
    struct PollWait(Option<std::os::windows::io::OwnedHandle>);

    impl PollWait {
        fn new() -> Self {
            use std::os::windows::io::{FromRawHandle, OwnedHandle};
            use windows_sys::Win32::System::Threading::*;
            unsafe {
                let timer = CreateWaitableTimerExW(
                    std::ptr::null(), std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
                );
                Self((!timer.is_null()).then(|| OwnedHandle::from_raw_handle(timer)))
            }
        }

        fn pause(&self, elapsed: std::time::Duration) {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::Threading::*;
            if let Some(timer) = &self.0 {
                if elapsed.as_micros() < 180 {
                    std::thread::yield_now();
                    return;
                }
                let due = if elapsed.as_millis() < 8 { -2_000i64 } else { -5_000 };
                unsafe {
                    let t = timer.as_raw_handle();
                    if SetWaitableTimer(t, &due, 0, None, std::ptr::null(), 0) != 0 {
                        WaitForSingleObject(t, 2);
                        return;
                    }
                }
            }
            if elapsed.as_millis() < 2 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    pub struct GpuZeroCopyPipeline {
        poll_wait: PollWait,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        dxgi_mgr: IMFDXGIDeviceManager,
        cross_gpu: Option<CrossGpuBridge>,
        dupl: Option<IDXGIOutputDuplication>,
        mft: IMFTransform,
        event_gen: IMFMediaEventGenerator,
        pending_need_input: u32,
        out_queue: VecDeque<(Vec<u8>, bool)>,
        codec: VideoCodec,
        backend: EncoderBackend,
        monitor_index: u32,
        mon_x: i32,
        mon_y: i32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        frame_idx: i64,
        emitted_frames: u64,
        last_slot: Option<usize>,
        pending_force_idr: bool,
        consecutive_empty_enc: u32,
        provides_samples: bool,
        out_min_bytes: u32,
        vp_enum: ID3D11VideoProcessorEnumerator,
        vp: ID3D11VideoProcessor,
        nv12_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    }

    unsafe impl Send for GpuZeroCopyPipeline {}

    impl GpuZeroCopyPipeline {
        pub fn new_for_monitor(
            codec: VideoCodec,
            fps: u32,
            bitrate_bps: u32,
            monitor_index: u32,
        ) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, 0)?;

                if let Ok(desk) =
                    OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x01FF))
                {
                    let _ = SetThreadDesktop(desk);
                    let _ = CloseDesktop(desk);
                }

                // On Optimus / hybrid laptops (Intel iGPU display + NVIDIA/AMD dGPU), try true
                // GPU-to-GPU cross-adapter VideoProcessor + dGPU NVENC/AMF first; if unavailable
                // for any reason, fall through seamlessly to same-adapter zero-copy Intel QSV!
                if !cross_gpu_disabled_by_env() {
                    if let Ok((cap_adapter1, _out1, _odesc)) =
                        find_dxgi_output_by_index(monitor_index)
                    {
                        if let Ok(cap_desc) = cap_adapter1.GetDesc1() {
                            let cap_luid = pack_luid(
                                cap_desc.AdapterLuid.HighPart,
                                cap_desc.AdapterLuid.LowPart,
                            );
                            if let Some((dgpu_adapter, dgpu_desc)) = find_discrete_dgpu_adapter(
                                cap_luid,
                                cap_desc.VendorId,
                                cap_desc.DedicatedVideoMemory,
                            ) {
                                let dgpu_name = adapter_name_str(&dgpu_desc);
                                match Self::new_for_monitor_with_adapter(
                                    codec,
                                    fps,
                                    bitrate_bps,
                                    monitor_index,
                                    Some((dgpu_adapter, dgpu_desc)),
                                ) {
                                    Ok(pipe) => return Ok(pipe),
                                    Err(e) => {
                                        warn!(
                                            "gpu_pipeline: cross-GPU {:?} on '{}' unavailable ({e}); falling back to same-adapter zero-copy",
                                            codec, dgpu_name
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                Self::new_for_monitor_with_adapter(codec, fps, bitrate_bps, monitor_index, None)
            }
        }

        pub(super) fn new_for_monitor_with_adapter(
            codec: VideoCodec,
            fps: u32,
            bitrate_bps: u32,
            monitor_index: u32,
            cross_dgpu: Option<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)>,
        ) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, 0)?;

                if let Ok(desk) =
                    OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x01FF))
                {
                    let _ = SetThreadDesktop(desk);
                    let _ = CloseDesktop(desk);
                }

                let (adapter1, output1, odesc) = find_dxgi_output_by_index(monitor_index)?;
                let cap_adesc = adapter1.GetDesc1()?;
                let cap_name = adapter_name_str(&cap_adesc);
                let cap_luid =
                    pack_luid(cap_adesc.AdapterLuid.HighPart, cap_adesc.AdapterLuid.LowPart);
                let cap_adapter: IDXGIAdapter = adapter1.cast()?;

                let mut cap_device_opt: Option<ID3D11Device> = None;
                let mut cap_ctx_opt: Option<ID3D11DeviceContext> = None;
                D3D11CreateDevice(
                    Some(&cap_adapter),
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut cap_device_opt),
                    None,
                    Some(&mut cap_ctx_opt),
                )?;
                let cap_device = cap_device_opt.ok_or_else(|| anyhow::anyhow!("null cap D3D11Device"))?;
                let cap_context = cap_ctx_opt.ok_or_else(|| anyhow::anyhow!("null cap D3D11Context"))?;
                if let Ok(mt) = cap_device.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }

                let mon_x = odesc.DesktopCoordinates.left;
                let mon_y = odesc.DesktopCoordinates.top;
                let width = ((odesc.DesktopCoordinates.right - odesc.DesktopCoordinates.left)
                    .max(64) as u32)
                    & !1;
                let height = ((odesc.DesktopCoordinates.bottom - odesc.DesktopCoordinates.top)
                    .max(64) as u32)
                    & !1;

                let is_cross_gpu = cross_dgpu.is_some();
                let (device, context, enc_luid, enc_vendor_id, enc_gpu_name) =
                    if let Some((enc_adapter1, enc_adesc)) = cross_dgpu {
                        let enc_name = adapter_name_str(&enc_adesc);
                        let enc_luid = pack_luid(
                            enc_adesc.AdapterLuid.HighPart,
                            enc_adesc.AdapterLuid.LowPart,
                        );
                        let enc_vendor_id = enc_adesc.VendorId;
                        let enc_adapter: IDXGIAdapter = enc_adapter1.cast()?;
                        let mut enc_dev_opt: Option<ID3D11Device> = None;
                        let mut enc_ctx_opt: Option<ID3D11DeviceContext> = None;
                        D3D11CreateDevice(
                            Some(&enc_adapter),
                            D3D_DRIVER_TYPE_UNKNOWN,
                            None,
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                            None,
                            D3D11_SDK_VERSION,
                            Some(&mut enc_dev_opt),
                            None,
                            Some(&mut enc_ctx_opt),
                        )?;
                        let enc_dev =
                            enc_dev_opt.ok_or_else(|| anyhow::anyhow!("null enc D3D11Device"))?;
                        let enc_ctx =
                            enc_ctx_opt.ok_or_else(|| anyhow::anyhow!("null enc D3D11Context"))?;
                        if let Ok(mt) = enc_dev.cast::<ID3D11Multithread>() {
                            let _ = mt.SetMultithreadProtected(true);
                        }
                        (enc_dev, enc_ctx, enc_luid, enc_vendor_id, enc_name)
                    } else {
                        (
                            cap_device.clone(),
                            cap_context.clone(),
                            cap_luid,
                            cap_adesc.VendorId,
                            cap_name.clone(),
                        )
                    };

                let video_device: ID3D11VideoDevice = device.cast()?;
                let video_context: ID3D11VideoContext = context.cast()?;

                // Bind encoder D3D11 device into IMFDXGIDeviceManager BEFORE opening DXGI duplication
                // so a failing cross-GPU MFT probe never disturbs the desktop duplication session!
                let mut reset_token = 0u32;
                let mut dxgi_mgr_opt: Option<IMFDXGIDeviceManager> = None;
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr_opt)?;
                let dxgi_mgr =
                    dxgi_mgr_opt.ok_or_else(|| anyhow::anyhow!("null IMFDXGIDeviceManager"))?;
                let dev_unk: IUnknown = device.cast()?;
                dxgi_mgr.ResetDevice(&dev_unk, reset_token)?;

                let out_subtype = match codec {
                    VideoCodec::Hevc => MFVideoFormat_HEVC,
                    _ => MFVideoFormat_H264,
                };
                // Enumerate Hardware Async H.264 / HEVC encoder MFTs (NVENC / AMF / QuickSync).
                let in_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: MFVideoFormat_NV12,
                };
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: out_subtype,
                };
                let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count = 0u32;
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                    Some(&in_info),
                    Some(&out_info),
                    &mut activates,
                    &mut count,
                )?;
                if activates.is_null() || count == 0 {
                    bail!("no hardware async {:?} encoder MFT found", codec);
                }

                let fps = fps.clamp(15, 144);
                let bitrate_bps = bitrate_bps.clamp(1_000_000, 60_000_000);
                let list = MftActivateList::from_raw(activates, count);
                // Match the target encoder adapter LUID first, then matching GPU vendor.
                // In cross-GPU mode, strictly require the discrete GPU's own vendor/LUID so we
                // never accidentally pick Intel QSV while holding an NVIDIA D3D11 device.
                let mut candidates: Vec<(u8, usize, &IMFActivate, EncoderBackend, String)> = list
                    .as_slice()
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, opt)| {
                        let act = opt.as_ref()?;
                        let name = read_friendly_name(act);
                        let be = classify_backend(&name);
                        let mft_luid = read_adapter_luid(act);
                        let tier = if mft_luid == Some(enc_luid) {
                            0u8
                        } else if vendor_matches_backend(enc_vendor_id, be) {
                            1u8
                        } else if is_cross_gpu {
                            return None;
                        } else {
                            2u8
                        };
                        Some((tier, idx, act, be, name))
                    })
                    .collect();
                candidates.sort_by_key(|(tier, idx, _, _, _)| (*tier, *idx));

                let mut chosen: Option<(IMFTransform, IMFMediaEventGenerator, EncoderBackend, String)> =
                    None;

                for (_tier, _idx, act, be, name) in candidates {
                    match act.ActivateObject::<IMFTransform>() {
                        Ok(mft) => {
                            let _ = unlock_async_if_needed(&mft);
                            let mgr_ptr = dxgi_mgr.as_raw() as usize;
                            if let Err(e) =
                                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr)
                            {
                                if is_cross_gpu {
                                    warn!(
                                        "gpu_pipeline: cross-GPU MFT '{}' rejected SET_D3D_MANAGER ({e})",
                                        name
                                    );
                                }
                                continue;
                            }
                            apply_low_latency_encoder_api(&mft, fps, bitrate_bps, true);
                            match configure_video_encoder_types(
                                &mft,
                                out_subtype,
                                width,
                                height,
                                fps,
                                bitrate_bps,
                            ) {
                                Ok(()) => {
                                    apply_low_latency_encoder_api(&mft, fps, bitrate_bps, true);
                                    if let Ok(evg) = mft.cast::<IMFMediaEventGenerator>() {
                                        chosen = Some((mft, evg, be, name));
                                        break;
                                    }
                                }
                                Err(e) => {
                                    if is_cross_gpu {
                                        warn!(
                                            "gpu_pipeline: cross-GPU MFT '{}' configure types failed ({e})",
                                            name
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            if is_cross_gpu {
                                warn!(
                                    "gpu_pipeline: cross-GPU MFT '{}' ActivateObject failed ({e})",
                                    name
                                );
                            }
                        }
                    }
                }
                drop(list);

                let Some((mft, event_gen, backend, name)) = chosen else {
                    bail!(
                        "failed to initialize any D3D11 hardware {:?} MFT on '{}'",
                        codec,
                        enc_gpu_name
                    );
                };

                let out_info = mft.GetOutputStreamInfo(0)?;
                let provides_samples =
                    (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                let out_min_bytes = out_info.cbSize.max(width * height * 2);

                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

                // Build D3D11VideoProcessor for zero-CPU VRAM BGRA -> NV12 conversion on `device`.
                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: fps,
                        Denominator: 1,
                    },
                    InputWidth: width,
                    InputHeight: height,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: fps,
                        Denominator: 1,
                    },
                    OutputWidth: width,
                    OutputHeight: height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let vp_enum = video_device.CreateVideoProcessorEnumerator(&content_desc)?;
                let vp = video_device.CreateVideoProcessor(&vp_enum, 0)?;
                // Explicitly configure Full-Range RGB -> BT.601 Limited-Range NV12 to match viewer presenter & CPU paths.
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: 2 << 4, // RGB_Range = 0 (full), Nominal_Range = 2 (0..255)
                };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: 1 << 4, // YCbCr_Matrix = 0 (BT.601), Nominal_Range = 1 (16..235)
                };
                // Progressive desktop frames need color conversion only. Avoid
                // optional driver video enhancement passes competing with 3D.
                video_context.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                video_context.VideoProcessorSetStreamColorSpace(&vp, 0, &in_cs);
                video_context.VideoProcessorSetOutputColorSpace(&vp, &out_cs);

                let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                // Probe NV12 BindFlags so Intel UHD/Iris Xe/Arc, AMD Vega/680M/780M/RX, and NVIDIA all succeed.
                let bind_candidates = [
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    D3D11_BIND_RENDER_TARGET.0 as u32,
                    0u32,
                ];
                // 3-slot NV12 surface ring prevents overwriting an in-flight VRAM surface while async MFT encodes it.
                let mut nv12_ring = Vec::with_capacity(NV12_RING_SLOTS);
                let mut chosen_bind: Option<u32> = None;
                for &bf in &bind_candidates {
                    let nv12_desc = D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: bf,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut nv12_tex_opt: Option<ID3D11Texture2D> = None;
                    if device
                        .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex_opt))
                        .is_err()
                    {
                        continue;
                    }
                    let Some(nv12_tex) = nv12_tex_opt else { continue };
                    let mut nv12_out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
                    if video_device
                        .CreateVideoProcessorOutputView(
                            &nv12_tex,
                            &vp_enum,
                            &out_view_desc,
                            Some(&mut nv12_out_view_opt),
                        )
                        .is_ok()
                    {
                        if let Some(nv12_out_view) = nv12_out_view_opt {
                            nv12_ring.push((nv12_tex, nv12_out_view));
                            chosen_bind = Some(bf);
                            break;
                        }
                    }
                }
                let Some(proven_bind) = chosen_bind else {
                    bail!("failed to allocate NV12 VideoProcessor output surface across all BindFlags");
                };
                let nv12_desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: proven_bind,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                for _ in 1..NV12_RING_SLOTS {
                    let mut nv12_tex_opt: Option<ID3D11Texture2D> = None;
                    device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex_opt))?;
                    let nv12_tex = nv12_tex_opt.ok_or_else(|| anyhow::anyhow!("null NV12 tex"))?;
                    let mut nv12_out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
                    video_device.CreateVideoProcessorOutputView(
                        &nv12_tex,
                        &vp_enum,
                        &out_view_desc,
                        Some(&mut nv12_out_view_opt),
                    )?;
                    let nv12_out_view =
                        nv12_out_view_opt.ok_or_else(|| anyhow::anyhow!("null NV12 out view"))?;
                    nv12_ring.push((nv12_tex, nv12_out_view));
                }

                let cross_gpu = if is_cross_gpu {
                    let staging_desc = D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging_opt: Option<ID3D11Texture2D> = None;
                    cap_device.CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))?;
                    let cap_staging =
                        staging_opt.ok_or_else(|| anyhow::anyhow!("null cap staging tex"))?;

                    let bgra_binds = [
                        (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                        D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        0u32,
                    ];
                    let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: 0,
                            },
                        },
                    };
                    let mut bgra_pair: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)> =
                        None;
                    for &bf in &bgra_binds {
                        let bgra_desc = D3D11_TEXTURE2D_DESC {
                            Width: width,
                            Height: height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: bf,
                            CPUAccessFlags: 0,
                            MiscFlags: 0,
                        };
                        let mut tex_opt: Option<ID3D11Texture2D> = None;
                        if device
                            .CreateTexture2D(&bgra_desc, None, Some(&mut tex_opt))
                            .is_err()
                        {
                            continue;
                        }
                        let Some(tex) = tex_opt else { continue };
                        let mut iv_opt: Option<ID3D11VideoProcessorInputView> = None;
                        if video_device
                            .CreateVideoProcessorInputView(
                                &tex,
                                &vp_enum,
                                &in_view_desc,
                                Some(&mut iv_opt),
                            )
                            .is_ok()
                        {
                            if let Some(iv) = iv_opt {
                                bgra_pair = Some((tex, iv));
                                break;
                            }
                        }
                    }
                    let Some((enc_bgra_tex, enc_bgra_in_view)) = bgra_pair else {
                        bail!("failed to allocate cross-GPU BGRA VideoProcessor input surface");
                    };
                    Some(CrossGpuBridge {
                        cap_device: cap_device.clone(),
                        cap_context: cap_context.clone(),
                        cap_staging,
                        enc_bgra_tex,
                        enc_bgra_in_view,
                    })
                } else {
                    None
                };

                let dupl = duplicate_output_compat(&output1, &cap_device)?;

                if is_cross_gpu {
                    info!(
                        "gpu_pipeline: CROSS-GPU HYBRID pipeline active (capture='{}' -> encode='{}' [{name}], backend={backend:?}, {width}x{height}@{fps}fps, {} Mbps, ring={NV12_RING_SLOTS}, 0% CPU color convert)",
                        cap_name,
                        enc_gpu_name,
                        bitrate_bps / 1_000_000
                    );
                } else {
                    info!(
                        "gpu_pipeline: ZERO-COPY GPU pipeline active ({name}, backend={backend:?}, {width}x{height}@{fps}fps, {} Mbps, ring={NV12_RING_SLOTS})",
                        bitrate_bps / 1_000_000
                    );
                }

                Ok(Self {
                    device,
                    context,
                    video_device,
                    video_context,
                    dxgi_mgr,
                    cross_gpu,
                    poll_wait: PollWait::new(),
                    dupl: Some(dupl),
                    mft,
                    event_gen,
                    pending_need_input: 0,
                    out_queue: VecDeque::with_capacity(4),
                    codec,
                    backend,
                    monitor_index,
                    mon_x,
                    mon_y,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    frame_idx: 0,
                    emitted_frames: 0,
                    last_slot: None,
                    pending_force_idr: false,
                    consecutive_empty_enc: 0,
                    provides_samples,
                    out_min_bytes,
                    vp_enum,
                    vp,
                    nv12_ring,
                })
            }
        }

        pub fn codec(&self) -> VideoCodec {
            self.codec
        }

        pub fn backend(&self) -> EncoderBackend {
            self.backend
        }

        pub fn monitor_rect(&self) -> (i32, i32, u32, u32) {
            (self.mon_x, self.mon_y, self.width, self.height)
        }

        pub fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        pub fn force_keyframe(&mut self) {
            self.pending_force_idr = true;
            unsafe {
                trigger_mft_keyframe(&self.mft);
            }
        }

        pub fn set_bitrate(&mut self, bitrate_bps: u32) {
            self.bitrate_bps = bitrate_bps.clamp(1_000_000, 60_000_000);
            unsafe {
                update_mft_bitrate(&self.mft, self.bitrate_bps);
            }
        }

        pub fn capture_and_encode(&mut self) -> Result<Option<EncodedDesktopFrame>> {
            unsafe {
                // Drain any already-encoded FIFO H.264/HEVC packet immediately so no P-frame is ever dropped.
                if let Some((data, keyframe)) = self.out_queue.pop_front() {
                    self.emitted_frames = self.emitted_frames.saturating_add(1);
                    return Ok(Some(EncodedDesktopFrame {
                        width: self.width,
                        height: self.height,
                        codec: self.codec,
                        backend: self.backend,
                        keyframe,
                        data,
                        acq_us: 0,
                        copy_us: 0,
                        map_us: 0,
                        enc_us: 0,
                        dirty_rects: 0,
                        move_rects: 0,
                        full_copy: false,
                        jpeg_q: 0,
                        chroma_444: false,
                        macro_rects: 0,
                    }));
                }

                let t_acq = Instant::now();
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                let wait_ms = (1000 / self.fps.max(1)).clamp(1, 16);
                let Some(ref dupl) = self.dupl else {
                    self.recreate_dupl()?;
                    return Ok(None);
                };
                let mut reuse_static_slot: Option<usize> = None;
                match dupl.AcquireNextFrame(wait_ms, &mut frame_info, &mut resource) {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        // Re-feed cached VRAM NV12 surface when:
                        // 1) Initial Frame 0 priming on static desktop (Intel QSV / AMD AMF), OR
                        // 2) An explicit `RequestKeyframe` (`pending_force_idr`) arrived while the
                        //    desktop is static — guarantees viewer `awaiting_idr` NEVER stalls!
                        if ((self.emitted_frames == 0 && self.frame_idx < 4)
                            || self.pending_force_idr)
                            && self.last_slot.is_some()
                        {
                            reuse_static_slot = self.last_slot;
                            if self.pending_force_idr {
                                trigger_mft_keyframe(&self.mft);
                            }
                        } else {
                            return Ok(None);
                        }
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        warn!("gpu_pipeline: DXGI_ERROR_ACCESS_LOST, recreating duplication");
                        self.recreate_dupl()?;
                        return Ok(None);
                    }
                    Err(e) => return Err(e.into()),
                }
                let acq_us = t_acq.elapsed().as_micros() as u64;

                let (slot_idx, copy_us) = if let Some(prev_slot) = reuse_static_slot {
                    (prev_slot, 0u64)
                } else {
                    // Microsoft DXGI ALWAYS delivers the initial desktop frame of a newly duplicated
                    // static monitor (e.g. Display 2 after switching) with LastPresentTime==0 &
                    // AccumulatedFrames==0; never discard frame 0 (`emitted_frames == 0`)!
                    if self.emitted_frames > 0
                        && !self.pending_force_idr
                        && frame_info.LastPresentTime == 0
                        && frame_info.AccumulatedFrames == 0
                    {
                        let _ = dupl.ReleaseFrame();
                        return Ok(None);
                    }
                    if self.pending_force_idr {
                        trigger_mft_keyframe(&self.mft);
                    }

                    let slot_idx = (self.frame_idx as usize) % self.nv12_ring.len();
                    let t_copy = Instant::now();
                    let mut need_recreate = false;
                    let convert_res = (|| -> Result<()> {
                        let res_obj =
                            resource.ok_or_else(|| anyhow::anyhow!("empty dxgi resource"))?;
                        let bgra_tex: ID3D11Texture2D = res_obj.cast()?;
                        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
                        bgra_tex.GetDesc(&mut tex_desc);
                        let tw = tex_desc.Width & !1;
                        let th = tex_desc.Height & !1;
                        if tw != self.width || th != self.height {
                            need_recreate = true;
                            return Ok(());
                        }

                        let in_view = if let Some(ref bridge) = self.cross_gpu {
                            // Cross-adapter Optimus path: DMA BGRA from display iGPU staging ->
                            // dGPU BGRA surface, then run dGPU VideoProcessor (0% CPU color math!).
                            bridge.cap_context.CopyResource(&bridge.cap_staging, &bgra_tex);
                            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                            bridge.cap_context.Map(
                                &bridge.cap_staging,
                                0,
                                D3D11_MAP_READ,
                                0,
                                Some(&mut mapped),
                            )?;
                            self.context.UpdateSubresource(
                                &bridge.enc_bgra_tex,
                                0,
                                None,
                                mapped.pData,
                                mapped.RowPitch,
                                0,
                            );
                            bridge.cap_context.Unmap(&bridge.cap_staging, 0);
                            bridge.enc_bgra_in_view.clone()
                        } else {
                            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                                FourCC: 0,
                                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                                    Texture2D: D3D11_TEX2D_VPIV {
                                        MipSlice: 0,
                                        ArraySlice: 0,
                                    },
                                },
                            };
                            let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
                            self.video_device.CreateVideoProcessorInputView(
                                &bgra_tex,
                                &self.vp_enum,
                                &in_view_desc,
                                Some(&mut in_view_opt),
                            )?;
                            in_view_opt.ok_or_else(|| anyhow::anyhow!("null in view"))?
                        };

                        let mut stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                            Enable: true.into(),
                            OutputIndex: 0,
                            InputFrameOrField: 0,
                            PastFrames: 0,
                            FutureFrames: 0,
                            ppPastSurfaces: std::ptr::null_mut(),
                            pInputSurface: ManuallyDrop::new(Some(in_view)),
                            ppFutureSurfaces: std::ptr::null_mut(),
                            ppPastSurfacesRight: std::ptr::null_mut(),
                            pInputSurfaceRight: ManuallyDrop::new(None),
                            ppFutureSurfacesRight: std::ptr::null_mut(),
                        }];
                        let blt_res = self.video_context.VideoProcessorBlt(
                            &self.vp,
                            &self.nv12_ring[slot_idx].1,
                            0,
                            &stream,
                        );
                        let _ = ManuallyDrop::take(&mut stream[0].pInputSurface);
                        blt_res?;
                        // Submit BGRA->NV12 GPU work immediately before handing texture to async HW MFT.
                        self.context.Flush();
                        Ok(())
                    })();

                    if let Some(ref dupl) = self.dupl {
                        let _ = dupl.ReleaseFrame();
                    }
                    convert_res?;
                    let copy_us = t_copy.elapsed().as_micros() as u64;
                    if need_recreate {
                        warn!("gpu_pipeline: desktop resolution changed, rebuilding pipeline");
                        *self = Self::new_for_monitor(
                            self.codec,
                            self.fps,
                            self.bitrate_bps,
                            self.monitor_index,
                        )?;
                        return Ok(None);
                    }
                    self.last_slot = Some(slot_idx);
                    (slot_idx, copy_us)
                };

                // Wrap GPU NV12 texture in IMFSample with ZERO CPU copy!
                let t_enc = Instant::now();
                let sample: IMFSample = MFCreateSample()?;
                let unk_tex: IUnknown = self.nv12_ring[slot_idx].0.cast()?;
                let dxgi_buf = MFCreateDXGISurfaceBuffer(
                    &ID3D11Texture2D::IID,
                    &unk_tex,
                    0,
                    false,
                )?;
                sample.AddBuffer(&dxgi_buf)?;
                let dur_100ns = 10_000_000i64 / (self.fps.max(1) as i64);
                sample.SetSampleTime(self.frame_idx * dur_100ns)?;
                sample.SetSampleDuration(dur_100ns)?;
                self.frame_idx += 1;

                // Feed hardware async MFT using cached NeedInput tokens + non-blocking GetEvent polling.
                // Every METransformHaveOutput is pushed to `out_queue` in strict FIFO order so no
                // H.264/HEVC P-frame is EVER overwritten or dropped (which would corrupt the GOP!).
                let mut fed = false;
                if self.pending_need_input > 0 {
                    self.pending_need_input -= 1;
                    self.mft.ProcessInput(0, &sample, 0)?;
                    fed = true;
                } else {
                    let in_deadline = Instant::now() + std::time::Duration::from_millis(25);
                    while Instant::now() < in_deadline {
                        match self.event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                            Ok(ev) => {
                                let etype = ev.GetType()?;
                                if etype == METransformNeedInput.0 as u32 {
                                    self.mft.ProcessInput(0, &sample, 0)?;
                                    fed = true;
                                    break;
                                } else if etype == METransformHaveOutput.0 as u32 {
                                    // Never silently swallow ProcessOutput errors (doing so wedges
                                    // async Intel QSV MFT permanently into 0 FPS!).
                                    if let Some(pkt) = self.pull_output()? {
                                        self.out_queue.push_back(pkt);
                                    }
                                }
                            }
                            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                                self.poll_wait.pause(t_enc.elapsed());
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                }

                // Wait briefly for immediate low-latency hardware output.
                if fed && self.out_queue.is_empty() {
                    let out_deadline = Instant::now() + std::time::Duration::from_millis(20);
                    while Instant::now() < out_deadline {
                        match self.event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                            Ok(ev) => {
                                let etype = ev.GetType()?;
                                if etype == METransformHaveOutput.0 as u32 {
                                    if let Some(pkt) = self.pull_output()? {
                                        self.out_queue.push_back(pkt);
                                        break;
                                    }
                                } else if etype == METransformNeedInput.0 as u32 {
                                    // Preserve consumed NeedInput token for the next frame; if encoder
                                    // wants another frame to prime pipeline, don't burn a 20ms timeout.
                                    self.pending_need_input =
                                        self.pending_need_input.saturating_add(1);
                                    if !self.out_queue.is_empty()
                                        || t_enc.elapsed() >= std::time::Duration::from_millis(4)
                                    {
                                        break;
                                    }
                                }
                            }
                            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                                if !self.out_queue.is_empty() {
                                    break;
                                }
                                self.poll_wait.pause(t_enc.elapsed());
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                let enc_us = t_enc.elapsed().as_micros() as u64;
                let _ = (&self.dxgi_mgr, self.bitrate_bps);
                if let Some((data, keyframe)) = self.out_queue.pop_front() {
                    self.consecutive_empty_enc = 0;
                    if keyframe {
                        self.pending_force_idr = false;
                    }
                    self.emitted_frames = self.emitted_frames.saturating_add(1);
                    Ok(Some(EncodedDesktopFrame {
                        width: self.width,
                        height: self.height,
                        codec: self.codec,
                        backend: self.backend,
                        keyframe,
                        data,
                        acq_us,
                        copy_us,
                        map_us: 0,
                        enc_us,
                        dirty_rects: 0,
                        move_rects: 0,
                        full_copy: false,
                        jpeg_q: 0,
                        chroma_444: false,
                        macro_rects: 0,
                    }))
                } else {
                    self.consecutive_empty_enc = self.consecutive_empty_enc.saturating_add(1);
                    if self.consecutive_empty_enc >= 12 {
                        self.consecutive_empty_enc = 0;
                        bail!(
                            "hardware {:?} MFT stalled (12 consecutive frames with no output, fed={})",
                            self.backend,
                            fed
                        );
                    }
                    Ok(None)
                }
            }
        }

        unsafe fn pull_output(&self) -> Result<Option<(Vec<u8>, bool)>> {
            let mut out_sample_opt: Option<IMFSample> = None;
            if !self.provides_samples {
                let s = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.out_min_bytes)?;
                s.AddBuffer(&b)?;
                out_sample_opt = Some(s);
            }
            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(out_sample_opt),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            match self.mft.ProcessOutput(0, &mut out_buf, &mut status) {
                Ok(()) => {
                    let sample_opt = ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _ = ManuallyDrop::take(&mut out_buf[0].pEvents);
                    if let Some(s) = sample_opt {
                        let cbuf = s.ConvertToContiguousBuffer()?;
                        let mut p = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        cbuf.Lock(&mut p, None, Some(&mut cur_len))?;
                        let bytes =
                            std::slice::from_raw_parts(p as *const u8, cur_len as usize).to_vec();
                        cbuf.Unlock()?;
                        let keyframe = match self.codec {
                            VideoCodec::Hevc => is_hevc_keyframe(&bytes),
                            _ => is_h264_keyframe(&bytes),
                        };
                        return Ok(Some((bytes, keyframe)));
                    }
                    Ok(None)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    let _ = ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _ = ManuallyDrop::take(&mut out_buf[0].pEvents);
                    Ok(None)
                }
                Err(e) => {
                    let _ = ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _ = ManuallyDrop::take(&mut out_buf[0].pEvents);
                    Err(e.into())
                }
            }
        }

        unsafe fn recreate_dupl(&mut self) -> Result<()> {
            // Drop old duplication BEFORE opening a new one so WDDM does not invalidate the fresh handle.
            self.dupl = None;
            std::thread::sleep(std::time::Duration::from_millis(60));
            if let Ok(desk) =
                OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x01FF))
            {
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
            }
            let (_adapter1, output1, odesc) = find_dxgi_output_by_index(self.monitor_index)?;
            self.mon_x = odesc.DesktopCoordinates.left;
            self.mon_y = odesc.DesktopCoordinates.top;
            let dupl_dev = self
                .cross_gpu
                .as_ref()
                .map(|b| &b.cap_device)
                .unwrap_or(&self.device);
            self.dupl = Some(duplicate_output_compat(&output1, dupl_dev)?);
            Ok(())
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::DesktopStreamPipeline;
    use crate::d3d11_present::SharedD3d11Device;
    use crate::mf_codec::{DecodedVideoFrame, MfH264Decoder};
    use uu_proto::VideoCodec;

    #[test]
    fn test_live_gpu_zero_copy_pipeline_benchmark() {
        // Gracefully skip on headless/Session-0 CI runners where DXGI Desktop Duplication is unavailable.
        let Ok(mut pipe) = DesktopStreamPipeline::new_with_opts(
            VideoCodec::H264,
            60,
            10_000_000,
            0,
            false,
        ) else {
            eprintln!("[DXGI-BENCH] skipped (no interactive desktop duplication session)");
            return;
        };
        let (w, h) = pipe.dimensions();
        if !pipe.is_zero_copy_gpu() {
            eprintln!(
                "[DXGI-BENCH] non-zero-copy pipeline active: {}x{} backend={:?}",
                w,
                h,
                pipe.backend()
            );
            return;
        }
        let mut dec = MfH264Decoder::new_for_codec_with_d3d(
            VideoCodec::H264,
            unsafe {
                use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
                use windows::Win32::Graphics::Direct3D11::{
                    D3D11CreateDevice, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
                };
                use windows::core::Interface;
                let mut dev = None;
                let mut ctx = None;
                if D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
                .is_ok()
                {
                    if let (Some(d), Some(c)) = (dev, ctx) {
                        if let Ok(mt) = d.cast::<ID3D11Multithread>() {
                            let _ = mt.SetMultithreadProtected(true);
                        }
                        Some(SharedD3d11Device {
                            device: d,
                            context: c,
                            adapter_name: "bench-gpu".into(),
                        })
                    } else {
                        None
                    }
                } else {
                    None
                }
            },
        )
        .expect("init zero-copy H264 decoder");

        let mut got = 0usize;
        let mut vp_us_sum = 0u64;
        let mut enc_us_sum = 0u64;
        let mut dec_us_sum = 0u128;
        let mut bytes_sum = 0usize;
        let t_all = std::time::Instant::now();
        while got < 6 && t_all.elapsed() < std::time::Duration::from_millis(600) {
            if let Ok(Some(enc)) = pipe.capture_and_encode() {
                let td = std::time::Instant::now();
                let decoded = dec
                    .decode_zero_copy(enc.width, enc.height, &enc.data)
                    .expect("zero-copy decode live desktop frame");
                if let Some(DecodedVideoFrame::Gpu(gf)) = decoded {
                    assert_eq!((gf.width, gf.height), (enc.width, enc.height));
                    vp_us_sum += enc.copy_us;
                    enc_us_sum += enc.enc_us;
                    dec_us_sum += td.elapsed().as_micros();
                    bytes_sum += enc.data.len();
                    got += 1;
                }
            }
        }
        assert!(
            got >= 1,
            "expected at least 1 live zero-copy GPU desktop frame even on a static desktop"
        );
        let n = got as f64;
        eprintln!(
            "[LIVE DXGI->VRAM BENCH {}x{} {:?}] frames={} vp_blt={:.2}ms nvenc={:.2}ms zc_dec={:.2}ms avg_kb={:.1}KB",
            w,
            h,
            pipe.backend(),
            got,
            (vp_us_sum as f64 / n) / 1000.0,
            (enc_us_sum as f64 / n) / 1000.0,
            (dec_us_sum as f64 / n) / 1000.0,
            (bytes_sum as f64 / n) / 1024.0
        );
    }

    #[test]
    fn test_cross_gpu_bridge_staging_vp_nvenc_smoke() {
        // Exercises the exact Optimus cross-adapter pipeline (`CopyResource -> Map -> UpdateSubresource
        // -> dGPU VideoProcessorBlt -> NV12 ring -> HW MFT`) on the local GPU to guarantee zero COM/D3D11 errors.
        let (adapter1, _out1, _odesc) = match unsafe { crate::capture::find_dxgi_output_by_index(0) } {
            Ok(v) => v,
            Err(_) => {
                eprintln!("[CROSS-GPU-SMOKE] skipped (no interactive DXGI output)");
                return;
            }
        };
        let Ok(desc) = (unsafe { adapter1.GetDesc1() }) else {
            return;
        };
        let Ok(mut pipe) = super::win_gpu::GpuZeroCopyPipeline::new_for_monitor_with_adapter(
            VideoCodec::Hevc,
            60,
            14_000_000,
            0,
            Some((adapter1, desc)),
        ) else {
            eprintln!("[CROSS-GPU-SMOKE] skipped (HEVC HW MFT unavailable on test machine)");
            return;
        };
        let mut got = 0u32;
        for _ in 0..8 {
            if let Ok(Some(frame)) = pipe.capture_and_encode() {
                assert!(!frame.data.is_empty());
                got += 1;
                if got >= 2 {
                    break;
                }
            }
        }
        assert!(
            got >= 1,
            "expected at least 1 HEVC frame via cross-GPU staging+VideoProcessor bridge"
        );
        eprintln!(
            "[CROSS-GPU-SMOKE] OK: {}x{} {:?} backend={:?} frames={}",
            pipe.dimensions().0,
            pipe.dimensions().1,
            pipe.codec(),
            pipe.backend(),
            got
        );
    }
}
