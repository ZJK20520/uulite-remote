//! Windows Media Foundation Hardware/Software H.264 Encoder & Decoder.
//! Supports BOTH Asynchronous Hardware MFTs (NVIDIA NVENC, AMD AMF, Intel QSV)
//! and Synchronous Software MFTs (Microsoft H.264 Video Encoder/Decoder), with
//! `ICodecAPI` low-latency configuration (0 B-frames, immediate output).

use anyhow::{bail, Result};
use uu_proto::{EncoderBackend, VideoCodec};

use crate::codec::{VideoDecoder, VideoEncoder};

/// Fast fixed-point BGRA -> NV12 (BT.601) converter.
pub fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 {
        out.clear();
        return;
    }
    let y_size = w * h;
    let uv_size = y_size / 2;
    out.resize(y_size + uv_size, 0);
    let (y_plane, uv_plane) = out.split_at_mut(y_size);
    let src_stride = width * 4;

    // Parallelize across up to 8 even-row bands for 60fps 2K software H.264.
    let bands = if h >= 256 {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(4, 8))
            .unwrap_or(4)
    } else {
        1
    };
    let rows_per_band = ((h / bands) + 1) & !1;

    std::thread::scope(|scope| {
        let mut y_rem = y_plane;
        let mut uv_rem = uv_plane;
        let mut start_row = 0usize;
        while start_row < h {
            let end_row = (start_row + rows_per_band).min(h);
            let band_rows = end_row - start_row;
            let (y_band, y_next) = y_rem.split_at_mut(band_rows * w);
            let (uv_band, uv_next) = uv_rem.split_at_mut((band_rows / 2) * w);
            y_rem = y_next;
            uv_rem = uv_next;
            let src_band = &bgra[start_row * src_stride..end_row * src_stride];

            scope.spawn(move || {
                for r_idx in 0..band_rows {
                    let src_line = &src_band[r_idx * src_stride..r_idx * src_stride + w * 4];
                    let y_line = &mut y_band[r_idx * w..(r_idx + 1) * w];
                    if (r_idx & 1) == 0 {
                        let uv_line = &mut uv_band[(r_idx / 2) * w..(r_idx / 2 + 1) * w];
                        for (pair_idx, px_pair) in src_line.chunks_exact(8).enumerate() {
                            let b0 = px_pair[0] as i32;
                            let g0 = px_pair[1] as i32;
                            let r0 = px_pair[2] as i32;
                            let b1 = px_pair[4] as i32;
                            let g1 = px_pair[5] as i32;
                            let r1 = px_pair[6] as i32;
                            let col = pair_idx * 2;
                            y_line[col] = (((66 * r0 + 129 * g0 + 25 * b0 + 128) >> 8) + 16) as u8;
                            y_line[col + 1] =
                                (((66 * r1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16) as u8;
                            let ra = (r0 + r1 + 1) >> 1;
                            let ga = (g0 + g1 + 1) >> 1;
                            let ba = (b0 + b1 + 1) >> 1;
                            uv_line[col] =
                                (((-38 * ra - 74 * ga + 112 * ba + 128) >> 8) + 128) as u8;
                            uv_line[col + 1] =
                                (((112 * ra - 94 * ga - 18 * ba + 128) >> 8) + 128) as u8;
                        }
                    } else {
                        for (col, px) in src_line.chunks_exact(4).enumerate() {
                            let b = px[0] as i32;
                            let g = px[1] as i32;
                            let r = px[2] as i32;
                            y_line[col] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                        }
                    }
                }
            });

            start_row = end_row;
        }
    });
}

/// Fast fixed-point NV12 -> BGRA (BT.601) converter with explicit row stride.
pub fn nv12_to_bgra_strided(
    nv12: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    out: &mut Vec<u8>,
) {
    if width == 0 || height == 0 {
        out.clear();
        return;
    }
    let stride = stride.max(width);
    let y_size = stride * height;
    if nv12.len() < y_size + stride * (height / 2) {
        return;
    }
    out.resize(width * height * 4, 255);
    let (y_plane, uv_plane) = nv12.split_at(y_size);
    let dst_stride = width * 4;

    let bands = if height >= 256 {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4)
    } else {
        1
    };
    let rows_per_band = ((height + bands - 1) / bands).max(1);

    std::thread::scope(|scope| {
        let mut dst_rem = out.as_mut_slice();
        let mut start_row = 0usize;
        while start_row < height {
            let end_row = (start_row + rows_per_band).min(height);
            let band_rows = end_row - start_row;
            let (dst_band, dst_next) = dst_rem.split_at_mut(band_rows * dst_stride);
            dst_rem = dst_next;

            scope.spawn(move || {
                for r_idx in 0..band_rows {
                    let row = start_row + r_idx;
                    let y_row = row * stride;
                    let uv_row = (row / 2) * stride;
                    let dst_row = r_idx * dst_stride;
                    for col in 0..width {
                        let y = y_plane[y_row + col] as i32 - 16;
                        let uv_idx = uv_row + (col & !1);
                        let u = uv_plane[uv_idx] as i32 - 128;
                        let v = uv_plane[uv_idx + 1] as i32 - 128;

                        let c = 298 * y.max(0);
                        let r = ((c + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                        let g = ((c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                        let b = ((c + 516 * u + 128) >> 8).clamp(0, 255) as u8;

                        let d = dst_row + col * 4;
                        dst_band[d] = b;
                        dst_band[d + 1] = g;
                        dst_band[d + 2] = r;
                        dst_band[d + 3] = 255;
                    }
                }
            });

            start_row = end_row;
        }
    });
}

/// Fast fixed-point NV12 -> BGRA (BT.601) converter (tight stride = width).
pub fn nv12_to_bgra(nv12: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    nv12_to_bgra_strided(nv12, width, height, width, out);
}

#[cfg(windows)]
pub mod win_mf {
    use super::*;
    use tracing::{info, warn};
    use windows::core::{IUnknown, Interface, VARIANT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_DESC1,
        DXGI_ADAPTER_FLAG_SOFTWARE,
    };
    use windows::Win32::Media::MediaFoundation::{
        ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
        IMFMediaEventGenerator, IMFSample, IMFTransform, MFCreateDXGIDeviceManager,
        MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
        MFMediaType_Video, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
        MFVideoFormat_NV12, MFVideoInterlace_Progressive,
        CODECAPI_AVDecVideoAcceleration_H264, CODECAPI_AVEncCommonBufferSize,
        CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
        CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
        CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncNumWorkerThreads,
        CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, METransformHaveOutput,
        METransformNeedInput, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
        MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING,
        MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
        MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    };
    use std::collections::VecDeque;
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

    /// RAII guard for COM `IMFActivate` array returned by `MFTEnumEx`.
    /// Drops every `Option<IMFActivate>` (releasing its COM refcount) BEFORE `CoTaskMemFree`.
    pub(crate) struct MftActivateList {
        ptr: *mut Option<IMFActivate>,
        count: usize,
    }

    impl MftActivateList {
        pub(crate) unsafe fn from_raw(ptr: *mut Option<IMFActivate>, count: u32) -> Self {
            Self {
                ptr,
                count: count as usize,
            }
        }

        pub(crate) fn as_slice(&self) -> &[Option<IMFActivate>] {
            if self.ptr.is_null() || self.count == 0 {
                &[]
            } else {
                unsafe { std::slice::from_raw_parts(self.ptr, self.count) }
            }
        }
    }

    impl Drop for MftActivateList {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    for i in 0..self.count {
                        std::ptr::drop_in_place(self.ptr.add(i));
                    }
                    CoTaskMemFree(Some(self.ptr as *const _));
                }
            }
        }
    }

    pub(crate) fn pack_u64(hi: u32, lo: u32) -> u64 {
        ((hi as u64) << 32) | (lo as u64)
    }

    pub(crate) fn is_h264_keyframe(bytes: &[u8]) -> bool {
        // Matches both 3-byte (00 00 01) and 4-byte (00 00 00 01) Annex-B IDR (NAL type 5) in one pass.
        bytes
            .windows(4)
            .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && (w[3] & 0x1f) == 5)
    }

    pub(crate) fn is_hevc_keyframe(bytes: &[u8]) -> bool {
        // HEVC Annex-B NAL unit type is `(byte0 >> 1) & 0x3F`; cover all IRAP random-access units:
        // BLA_W_LP=16, BLA_W_RADL=17, BLA_N_LP=18, IDR_W_RADL=19, IDR_N_LP=20, CRA_NUT=21.
        bytes.windows(4).any(|w| {
            w[0] == 0
                && w[1] == 0
                && w[2] == 1
                && matches!((w[3] >> 1) & 0x3f, 16..=21)
        })
    }

    /// Computes the VBV HRD leaky-bucket size in **BYTES** (Media Foundation
    /// `CODECAPI_AVEncCommonBufferSize` expects bytes, NOT bits!) for ~180ms of stream buffer,
    /// keeping 2K high-motion sharp without letting QuickSync emit oversized 350KB+ IDR spikes.
    #[inline]
    pub(crate) fn vbv_buffer_bytes(bitrate_bps: u32) -> u32 {
        (((bitrate_bps as u64) / 8) * 180 / 1000).clamp(160_000, 1_500_000) as u32
    }

    /// Configures ultra-low-latency encoding on any H.264/HEVC MFT (NVENC, AMF, QSV, or SW).
    pub(crate) unsafe fn apply_low_latency_encoder_api(
        mft: &IMFTransform,
        fps: u32,
        bitrate_bps: u32,
        is_hw: bool,
    ) {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let v_true = VARIANT::from(true);
            let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &v_true);

            let v_zero = VARIANT::from(0u32);
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &v_zero);

            // 0 = eAVEncCommonRateControlMode_CBR (strict frame-size ceiling, matches UU/Parsec/Moonlight);
            // fallback 4 = eAVEncCommonRateControlMode_LowDelayVBR.
            // (NEVER use 3 = eAVEncCommonRateControlMode_Quality, which ignores MeanBitRate/MaxBitRate!)
            let v_cbr = VARIANT::from(0u32);
            if codec_api
                .SetValue(&CODECAPI_AVEncCommonRateControlMode, &v_cbr)
                .is_err()
            {
                let v_ldvbr = VARIANT::from(4u32);
                let _ = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &v_ldvbr);
            }

            let v_br = VARIANT::from(bitrate_bps);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v_br);

            // Long GOP (30s) eliminates periodic 2-second 300KB IDR keyframe stutter spikes
            // over reliable QUIC streams; RequestKeyframe still triggers instant IDR on demand.
            let v_gop = VARIANT::from(fps.saturating_mul(30).max(300));
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &v_gop);

            // Keep full hardware QualityVsSpeed=65 across ALL FPS (including 120/144fps):
            // modern NVENC/AMF/QSV GPUs encode 1440p@144fps in <1.5ms even with AQ & fine ME
            // enabled, dramatically eliminating 144fps grain/noise (keep 0 only on CPU software MFT).
            let v_qvs = VARIANT::from(if is_hw { 65u32 } else { 0u32 });
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &v_qvs);

            // CABAC yields 15-20% smaller frames at identical sharpness with 0ms cost on HW encoders.
            let v_true_cabac = VARIANT::from(true);
            let _ = codec_api.SetValue(&CODECAPI_AVEncH264CABACEnable, &v_true_cabac);

            let workers = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8) as u32)
                .unwrap_or(4);
            let v_threads = VARIANT::from(workers);
            let _ = codec_api.SetValue(&CODECAPI_AVEncNumWorkerThreads, &v_threads);

            // CBR ceiling (+25% brief high-motion headroom) + 180ms VBV HRD buffer in BYTES so
            // fast 3D game motion stays crisp without oversized 350KB IDR spikes choking P2P links.
            let max_br = ((bitrate_bps as u64) * 125 / 100).min(60_000_000) as u32;
            let v_max_br = VARIANT::from(max_br);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v_max_br);

            let v_buf = VARIANT::from(vbv_buffer_bytes(bitrate_bps));
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonBufferSize, &v_buf);
        }
    }

    pub(crate) unsafe fn update_mft_bitrate(mft: &IMFTransform, bitrate_bps: u32) {
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let clamped = bitrate_bps.clamp(1_000_000, 60_000_000);
            let v_br = VARIANT::from(clamped);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v_br);
            let max_br = ((clamped as u64) * 125 / 100).min(60_000_000) as u32;
            let v_max = VARIANT::from(max_br);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v_max);
            let v_buf = VARIANT::from(vbv_buffer_bytes(clamped));
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonBufferSize, &v_buf);
        }
    }

    pub(crate) unsafe fn trigger_mft_keyframe(mft: &IMFTransform) {
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let v_one = VARIANT::from(1u32);
            let _ = codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v_one);
        }
    }

    pub(crate) unsafe fn unlock_async_if_needed(mft: &IMFTransform) -> bool {
        if let Ok(attrs) = mft.GetAttributes() {
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                return true;
            }
        }
        false
    }

    pub(crate) fn classify_backend(name: &str) -> EncoderBackend {
        let lower = name.to_ascii_lowercase();
        if lower.contains("nvidia") || lower.contains("nvenc") {
            EncoderBackend::Nvenc
        } else if lower.contains("amd")
            || lower.contains("amf")
            || lower.contains("radeon")
            || lower.contains("ati ")
        {
            EncoderBackend::Amf
        } else if lower.contains("intel")
            || lower.contains("quick sync")
            || lower.contains("quicksync")
            || lower.contains("qsv")
            || lower.contains(" arc")
        {
            EncoderBackend::QuickSync
        } else {
            EncoderBackend::MfSoftwareH264
        }
    }

    pub(crate) fn vendor_matches_backend(vendor_id: u32, backend: EncoderBackend) -> bool {
        match vendor_id {
            0x10DE => backend == EncoderBackend::Nvenc,
            0x1002 => backend == EncoderBackend::Amf,
            0x8086 => backend == EncoderBackend::QuickSync,
            _ => false,
        }
    }

    pub(crate) fn pack_luid(high: i32, low: u32) -> u64 {
        ((high as u32 as u64) << 32) | (low as u64)
    }

    pub(crate) unsafe fn read_adapter_luid(act: &IMFActivate) -> Option<u64> {
        act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok()
    }

    fn adapter_desc_name(desc: &DXGI_ADAPTER_DESC1) -> String {
        let nul = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        String::from_utf16_lossy(&desc.Description[..nul])
    }

    /// Selects a real hardware DXGI adapter (NVIDIA / AMD / Intel iGPU or dGPU),
    /// matching `preferred_luid` first, then `preferred_vendor` (so an Intel QSV MFT without
    /// `MFT_ENUM_ADAPTER_LUID` never gets bound to an NVIDIA dGPU on Optimus laptops),
    /// skipping software/WARP adapters.
    pub(crate) unsafe fn pick_hw_dxgi_adapter_for_vendor(
        preferred_luid: Option<u64>,
        preferred_vendor: Option<u32>,
    ) -> Result<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut best: Option<(u8, usize, IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = None;
        for idx in 0..16u32 {
            let Ok(adapter) = factory.EnumAdapters1(idx) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let luid = pack_luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
            if preferred_luid == Some(luid) {
                return Ok((adapter, desc));
            }
            let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            if is_sw {
                continue;
            }
            let vendor_hit = preferred_vendor == Some(desc.VendorId);
            let known_vendor = matches!(desc.VendorId, 0x10DE | 0x1002 | 0x8086);
            let tier = if vendor_hit {
                3u8
            } else if known_vendor {
                2u8
            } else {
                1u8
            };
            let vram = desc.DedicatedVideoMemory;
            let replace = match &best {
                None => true,
                Some((bt, bv, _, _)) => (tier, vram) > (*bt, *bv),
            };
            if replace {
                best = Some((tier, vram, adapter, desc));
            }
        }
        best.map(|(_, _, a, d)| (a, d))
            .ok_or_else(|| anyhow::anyhow!("no hardware DXGI adapter found"))
    }

    pub(crate) unsafe fn create_hw_d3d11_device_manager(
        preferred_luid: Option<u64>,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager, String)> {
        create_hw_d3d11_device_manager_for_backend(preferred_luid, EncoderBackend::MfSoftwareH264)
    }

    /// Creates a multithread-protected D3D11 hardware video device + `IMFDXGIDeviceManager`
    /// on either the exact `preferred_luid` GPU, the vendor matching `backend` (for hybrid
    /// Intel+NVIDIA laptops), or the best available HW GPU.
    pub(crate) unsafe fn create_hw_d3d11_device_manager_for_backend(
        preferred_luid: Option<u64>,
        backend: EncoderBackend,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager, String)> {
        let want_vendor = match backend {
            EncoderBackend::Nvenc => Some(0x10DE),
            EncoderBackend::Amf => Some(0x1002),
            EncoderBackend::QuickSync => Some(0x8086),
            _ => None,
        };
        let (adapter1, desc) = pick_hw_dxgi_adapter_for_vendor(preferred_luid, want_vendor)?;
        let adapter: IDXGIAdapter = adapter1.cast()?;
        let mut dev_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            Some(&adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            Some(&mut ctx_opt),
        )?;
        let device = dev_opt.ok_or_else(|| anyhow::anyhow!("null D3D11Device"))?;
        let context = ctx_opt.ok_or_else(|| anyhow::anyhow!("null D3D11Context"))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let mut reset_token = 0u32;
        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt)?;
        let dxgi_mgr = mgr_opt.ok_or_else(|| anyhow::anyhow!("null IMFDXGIDeviceManager"))?;
        let dev_unk: IUnknown = device.cast()?;
        dxgi_mgr.ResetDevice(&dev_unk, reset_token)?;
        Ok((device, context, dxgi_mgr, adapter_desc_name(&desc)))
    }

    /// Creates a `DXGI_FORMAT_NV12` GPU texture using fallback `BindFlags` so Intel UHD/Iris Xe/Arc,
    /// AMD Vega/680M/780M/RX, and NVIDIA GTX/RTX drivers all succeed cleanly.
    pub(crate) unsafe fn create_nv12_texture_compat(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let bind_candidates = [
            (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            D3D11_BIND_RENDER_TARGET.0 as u32,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            0u32,
        ];
        let mut last_err = None;
        for bind_flags in bind_candidates {
            let desc = D3D11_TEXTURE2D_DESC {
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
                BindFlags: bind_flags,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            match device.CreateTexture2D(&desc, None, Some(&mut tex_opt)) {
                Ok(()) => {
                    if let Some(tex) = tex_opt {
                        return Ok(tex);
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(anyhow::anyhow!(
            "CreateTexture2D(NV12 {width}x{height}) failed across all BindFlags: {:?}",
            last_err
        ))
    }

    pub(crate) unsafe fn read_friendly_name(act: &IMFActivate) -> String {
        if let Ok(mut len) = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) {
            len += 1;
            let mut buf = vec![0u16; len as usize];
            if act
                .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
                .is_ok()
            {
                return String::from_utf16_lossy(&buf)
                    .trim_end_matches('\0')
                    .to_string();
            }
        }
        "Unknown MFT".into()
    }

    pub(crate) unsafe fn configure_video_encoder_types(
        mft: &IMFTransform,
        subtype: windows::core::GUID,
        w: u32,
        h: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<()> {
        let out_type = MFCreateMediaType()?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
        out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(w, h))?;
        out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
        // Prefer H.264 High (100) / HEVC Main (1) for ~20% better compression efficiency;
        // gracefully fall back to driver default if a specific MFT rejects explicit profile.
        let want_profile = if subtype == MFVideoFormat_HEVC { 1u32 } else { 100u32 };
        let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, want_profile);
        if mft.SetOutputType(0, &out_type, 0).is_err() {
            let _ = out_type.DeleteItem(&MF_MT_MPEG2_PROFILE);
            mft.SetOutputType(0, &out_type, 0)?;
        }

        let in_type = MFCreateMediaType()?;
        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(w, h))?;
        in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
        mft.SetInputType(0, &in_type, 0)?;
        Ok(())
    }

    const HW_NV12_RING_SLOTS: usize = 4;

    pub struct MfH264Encoder {
        codec: VideoCodec,
        hw_only: bool,
        mft: Option<IMFTransform>,
        event_gen: Option<IMFMediaEventGenerator>,
        d3d_device: Option<ID3D11Device>,
        d3d_context: Option<ID3D11DeviceContext>,
        _dxgi_mgr: Option<IMFDXGIDeviceManager>,
        nv12_ring: Vec<ID3D11Texture2D>,
        is_async: bool,
        pending_need_input: u32,
        out_queue: VecDeque<(Vec<u8>, bool)>,
        backend: EncoderBackend,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        frame_idx: i64,
        nv12_buf: Vec<u8>,
        provides_samples: bool,
        out_min_bytes: u32,
        force_idr: bool,
    }

    unsafe impl Send for MfH264Encoder {}

    impl MfH264Encoder {
        pub fn new(fps: u32, bitrate_bps: u32) -> Result<Self> {
            Self::new_with_opts(VideoCodec::H264, false, fps, bitrate_bps)
        }

        pub fn new_with_opts(
            codec: VideoCodec,
            hw_only: bool,
            fps: u32,
            bitrate_bps: u32,
        ) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, 0)?;
            }
            let normalized = match codec {
                VideoCodec::Hevc => VideoCodec::Hevc,
                _ => VideoCodec::H264,
            };
            Ok(Self {
                codec: normalized,
                hw_only,
                mft: None,
                event_gen: None,
                d3d_device: None,
                d3d_context: None,
                _dxgi_mgr: None,
                nv12_ring: Vec::new(),
                is_async: false,
                pending_need_input: 0,
                out_queue: VecDeque::with_capacity(4),
                backend: EncoderBackend::MfSoftwareH264,
                width: 0,
                height: 0,
                fps: fps.clamp(15, 144),
                bitrate_bps: bitrate_bps.clamp(1_000_000, 60_000_000),
                frame_idx: 0,
                nv12_buf: Vec::new(),
                provides_samples: false,
                out_min_bytes: 0,
                force_idr: true,
            })
        }

        /// Eagerly probes H.264 MFT availability & detects backend so callers can
        /// immediately fall back to TileJpeg if no working H.264 MFT exists.
        pub fn new_probed(fps: u32, bitrate_bps: u32) -> Result<Self> {
            let mut enc = Self::new(fps, bitrate_bps)?;
            enc.init_for_size(1280, 720)?;
            Ok(enc)
        }

        /// Eagerly initializes a HARDWARE-ONLY async MFT encoder (NVENC / AMD AMF / Intel QSV/Arc)
        /// for H.264 or HEVC, binding the exact GPU matching the MFT's `AdapterLuid`.
        /// Used when zero-copy DXGI duplication isn't possible (e.g. Virtual Display Adapter,
        /// GDI anti-black-screen mode, or cross-GPU hybrid laptops).
        pub fn new_hw_for_codec(
            codec: VideoCodec,
            fps: u32,
            bitrate_bps: u32,
        ) -> Result<Self> {
            let mut enc = Self::new_with_opts(codec, true, fps, bitrate_bps)?;
            enc.init_for_size(1280, 720)?;
            Ok(enc)
        }

        fn init_for_size(&mut self, w: u32, h: u32) -> Result<()> {
            let w = w & !1;
            let h = h & !1;
            if self.mft.is_some() && self.width == w && self.height == h {
                return Ok(());
            }
            self.mft = None;
            self.event_gen = None;
            self.nv12_ring.clear();
            self.d3d_device = None;
            self.d3d_context = None;
            self._dxgi_mgr = None;
            self.is_async = false;
            self.pending_need_input = 0;
            self.out_queue.clear();

            let out_subtype = match self.codec {
                VideoCodec::Hevc => MFVideoFormat_HEVC,
                _ => MFVideoFormat_H264,
            };

            unsafe {
                let in_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: MFVideoFormat_NV12,
                };
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: out_subtype,
                };

                // Try hardware async MFTs first (NVENC / AMF / QuickSync), then sync SW MFT (unless hw_only).
                let hw_flags =
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
                let sw_flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
                let flag_sets: &[windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG] =
                    if self.hw_only || self.codec == VideoCodec::Hevc {
                        &[hw_flags]
                    } else {
                        &[hw_flags, sw_flags]
                    };

                let mut chosen: Option<(
                    IMFTransform,
                    bool,
                    EncoderBackend,
                    String,
                    Option<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager, String)>,
                )> = None;
                'outer: for &flags in flag_sets {
                    let is_hw_pass = flags == hw_flags;
                    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                    let mut count: u32 = 0;
                    if MFTEnumEx(
                        MFT_CATEGORY_VIDEO_ENCODER,
                        flags,
                        Some(&in_info),
                        Some(&out_info),
                        &mut activates,
                        &mut count,
                    )
                    .is_err()
                        || activates.is_null()
                        || count == 0
                    {
                        continue;
                    }
                    let list = MftActivateList::from_raw(activates, count);
                    for act in list.as_slice().iter().flatten() {
                        let name = read_friendly_name(act);
                        let be = classify_backend(&name);
                        if self.hw_only && be == EncoderBackend::MfSoftwareH264 {
                            // Still allow unlabeled hardware MFTs if MFTEnumEx returned them in HW pass,
                            // unless it explicitly says "Microsoft".
                            if name.to_ascii_lowercase().contains("microsoft") {
                                continue;
                            }
                        }
                        if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                            let is_async = unlock_async_if_needed(&mft);
                            // Bind the exact D3D11 GPU matching this hardware MFT's AdapterLuid so
                            // Intel iGPU/Arc, AMD iGPU/RX, and NVIDIA NVENC all accept VRAM NV12 input.
                            let mut d3d_bundle = None;
                            if is_hw_pass {
                                let mft_luid = read_adapter_luid(act);
                                if let Ok((dev, ctx, mgr, gpu_name)) =
                                    create_hw_d3d11_device_manager_for_backend(mft_luid, be)
                                {
                                    let mgr_ptr = mgr.as_raw() as usize;
                                    if mft
                                        .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr)
                                        .is_ok()
                                    {
                                        d3d_bundle = Some((dev, ctx, mgr, gpu_name));
                                    }
                                }
                            }
                            let eff_fps = if !is_hw_pass && be == EncoderBackend::MfSoftwareH264 {
                                self.fps.clamp(15, 60)
                            } else {
                                self.fps.clamp(15, 144)
                            };
                            let eff_br = if !is_hw_pass && be == EncoderBackend::MfSoftwareH264 {
                                self.bitrate_bps.clamp(1_000_000, 25_000_000)
                            } else {
                                self.bitrate_bps.clamp(1_000_000, 60_000_000)
                            };
                            apply_low_latency_encoder_api(&mft, eff_fps, eff_br, is_hw_pass);
                            if configure_video_encoder_types(
                                &mft,
                                out_subtype,
                                w,
                                h,
                                eff_fps,
                                eff_br,
                            )
                            .is_ok()
                            {
                                // Re-apply after media type setup (some drivers reset defaults).
                                apply_low_latency_encoder_api(&mft, eff_fps, eff_br, is_hw_pass);
                                self.fps = eff_fps;
                                self.bitrate_bps = eff_br;
                                chosen = Some((mft, is_async, be, name, d3d_bundle));
                                break 'outer;
                            }
                        }
                    }
                }

                let Some((mft, is_async, be, name, d3d_bundle)) = chosen else {
                    bail!(
                        "failed to configure any Media Foundation {:?} encoder (hw_only={})",
                        self.codec,
                        self.hw_only
                    );
                };

                let out_stream_info = mft.GetOutputStreamInfo(0)?;
                self.provides_samples =
                    (out_stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                self.out_min_bytes = out_stream_info.cbSize.max(w * h * 2);
                self.event_gen = if is_async {
                    mft.cast::<IMFMediaEventGenerator>().ok()
                } else {
                    None
                };

                // Allocate a 3-slot D3D11 NV12 upload ring when bound to a hardware GPU.
                let mut gpu_tag = String::from("CPU-mem");
                if let Some((dev, ctx, mgr, gpu_name)) = d3d_bundle {
                    let mut ring = Vec::with_capacity(HW_NV12_RING_SLOTS);
                    let mut ok = true;
                    for _ in 0..HW_NV12_RING_SLOTS {
                        match create_nv12_texture_compat(&dev, w, h) {
                            Ok(tex) => ring.push(tex),
                            Err(e) => {
                                warn!("mf_codec: NV12 GPU upload ring unavailable ({e}); using CPU buffers");
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        self.nv12_ring = ring;
                        gpu_tag = format!("D3D11:{gpu_name}");
                    }
                    self.d3d_device = Some(dev);
                    self.d3d_context = Some(ctx);
                    self._dxgi_mgr = Some(mgr);
                }

                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

                info!(
                    "mf_codec: {:?} encoder active ({name}, backend={be:?}, {gpu_tag}, async={is_async}, {w}x{h}@{}fps, {} Mbps)",
                    self.codec,
                    self.fps,
                    self.bitrate_bps / 1_000_000
                );
                self.mft = Some(mft);
                self.is_async = is_async;
                self.backend = be;
                self.width = w;
                self.height = h;
                self.frame_idx = 0;
                Ok(())
            }
        }

        unsafe fn pull_output(&self, mft: &IMFTransform) -> Result<Option<(Vec<u8>, bool)>> {
            let mut out_sample_opt: Option<IMFSample> = None;
            if !self.provides_samples {
                let s = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.out_min_bytes)?;
                s.AddBuffer(&b)?;
                out_sample_opt = Some(s);
            }
            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(out_sample_opt),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;
            match mft.ProcessOutput(0, &mut out_buf, &mut status) {
                Ok(()) => {
                    let sample_opt = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                    if let Some(s) = sample_opt {
                        let cbuf = s.ConvertToContiguousBuffer()?;
                        let mut p = std::ptr::null_mut();
                        let mut cur_len: u32 = 0;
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
                    let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                    Ok(None)
                }
                Err(e) => {
                    let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                    Err(e.into())
                }
            }
        }
    }

    impl VideoEncoder for MfH264Encoder {
        fn codec(&self) -> VideoCodec {
            self.codec
        }

        fn backend(&self) -> EncoderBackend {
            self.backend
        }

        fn force_keyframe(&mut self) {
            self.force_idr = true;
        }

        fn set_bitrate(&mut self, bitrate_bps: u32) {
            let clamped = bitrate_bps.clamp(1_000_000, 60_000_000);
            self.bitrate_bps = clamped;
            if let Some(ref mft) = self.mft {
                unsafe {
                    update_mft_bitrate(mft, clamped);
                }
            }
        }

        fn encode_bgra(
            &mut self,
            width: u32,
            height: u32,
            bgra: &[u8],
        ) -> Result<Option<(Vec<u8>, bool)>> {
            self.init_for_size(width, height)?;
            bgra_to_nv12(bgra, width as usize, height as usize, &mut self.nv12_buf);

            unsafe {
                let mft = self.mft.as_ref().unwrap();
                if self.force_idr {
                    trigger_mft_keyframe(mft);
                    self.force_idr = false;
                }
                let sample: IMFSample = MFCreateSample()?;
                if let (Some(ctx), false) = (&self.d3d_context, self.nv12_ring.is_empty()) {
                    let slot = (self.frame_idx as usize) % self.nv12_ring.len();
                    let tex = &self.nv12_ring[slot];
                    ctx.UpdateSubresource(
                        tex,
                        0,
                        None,
                        self.nv12_buf.as_ptr() as *const _,
                        self.width,
                        0,
                    );
                    ctx.Flush();
                    let surf_unk: IUnknown = tex.cast()?;
                    let buf: IMFMediaBuffer =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &surf_unk, 0, false)?;
                    sample.AddBuffer(&buf)?;
                } else {
                    let buf: IMFMediaBuffer = MFCreateMemoryBuffer(self.nv12_buf.len() as u32)?;
                    let mut ptr = std::ptr::null_mut();
                    buf.Lock(&mut ptr, None, None)?;
                    std::ptr::copy_nonoverlapping(self.nv12_buf.as_ptr(), ptr, self.nv12_buf.len());
                    buf.Unlock()?;
                    buf.SetCurrentLength(self.nv12_buf.len() as u32)?;
                    sample.AddBuffer(&buf)?;
                }

                let dur_100ns = 10_000_000i64 / (self.fps.max(1) as i64);
                sample.SetSampleTime(self.frame_idx * dur_100ns)?;
                sample.SetSampleDuration(dur_100ns)?;
                self.frame_idx += 1;

                if self.is_async {
                    let evg = self.event_gen.as_ref().unwrap();
                    let t_poll = std::time::Instant::now();
                    let mut fed = false;
                    if self.pending_need_input > 0 {
                        self.pending_need_input -= 1;
                        mft.ProcessInput(0, &sample, 0)?;
                        fed = true;
                    } else {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_millis(25);
                        // Non-blocking poll for METransformNeedInput, queuing ready outputs in FIFO order.
                        while std::time::Instant::now() < deadline {
                            match evg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                                Ok(ev) => {
                                    let etype = ev.GetType()?;
                                    if etype == METransformNeedInput.0 as u32 {
                                        mft.ProcessInput(0, &sample, 0)?;
                                        fed = true;
                                        break;
                                    } else if etype == METransformHaveOutput.0 as u32 {
                                        if let Ok(Some(pkt)) = self.pull_output(mft) {
                                            self.out_queue.push_back(pkt);
                                        }
                                    }
                                }
                                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                                    if t_poll.elapsed() < std::time::Duration::from_millis(2) {
                                        std::thread::yield_now();
                                    } else {
                                        std::thread::sleep(std::time::Duration::from_millis(1));
                                    }
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                    }
                    if fed && self.out_queue.is_empty() {
                        let out_deadline =
                            std::time::Instant::now() + std::time::Duration::from_millis(20);
                        while std::time::Instant::now() < out_deadline {
                            match evg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                                Ok(ev) => {
                                    let etype = ev.GetType()?;
                                    if etype == METransformHaveOutput.0 as u32 {
                                        if let Ok(Some(pkt)) = self.pull_output(mft) {
                                            self.out_queue.push_back(pkt);
                                            break;
                                        }
                                    } else if etype == METransformNeedInput.0 as u32 {
                                        self.pending_need_input =
                                            self.pending_need_input.saturating_add(1);
                                        if !self.out_queue.is_empty()
                                            || t_poll.elapsed() >= std::time::Duration::from_millis(4)
                                        {
                                            break;
                                        }
                                    }
                                }
                                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                                    if !self.out_queue.is_empty() {
                                        break;
                                    }
                                    if t_poll.elapsed() < std::time::Duration::from_millis(2) {
                                        std::thread::yield_now();
                                    } else {
                                        std::thread::sleep(std::time::Duration::from_millis(1));
                                    }
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                    }
                    Ok(self.out_queue.pop_front())
                } else {
                    mft.ProcessInput(0, &sample, 0)?;
                    self.pull_output(mft)
                }
            }
        }
    }

    use crate::d3d11_present::{DecodedGpuFrame, SharedD3d11Device};

    pub enum DecodedVideoFrame<'a> {
        /// True zero-copy GPU VRAM NV12 surface living on the presenter's `ID3D11Device`.
        Gpu(DecodedGpuFrame),
        /// Tightly-packed CPU NV12 fallback (used when no shared D3D11 device or SW decoder).
        CpuNv12 {
            data: &'a [u8],
            width: usize,
            height: usize,
            stride: usize,
        },
    }

    pub struct MfH264Decoder {
        mft: IMFTransform,
        d3d_device: Option<ID3D11Device>,
        d3d_context: Option<ID3D11DeviceContext>,
        _dxgi_mgr: Option<IMFDXGIDeviceManager>,
        staging_tex: Option<(ID3D11Texture2D, u32, u32)>,
        vram_ring: Vec<ID3D11Texture2D>,
        vram_ring_size: (u32, u32),
        vram_slot: usize,
        zero_copy_shared: bool,
        last_gpu_frame: Option<DecodedGpuFrame>,
        hw_accelerated: bool,
        width: u32,
        height: u32,
        surface_h: usize,
        stride: usize,
        bgra_buf: Vec<u8>,
        nv12_buf: Vec<u8>,
        provides_samples: bool,
        out_min_bytes: u32,
    }

    unsafe impl Send for MfH264Decoder {}

    /// Tightly copies an NV12 surface (with arbitrary row pitch & macroblock-aligned `surface_h`)
    /// into a contiguous `w * h * 3 / 2` buffer with `stride = w`.
    unsafe fn copy_nv12_planes_tightly(
        src: *const u8,
        pitch: usize,
        surface_h: usize,
        w: usize,
        h: usize,
        dst: &mut Vec<u8>,
    ) {
        let y_bytes = w * h;
        let uv_rows = h / 2;
        dst.resize(y_bytes + w * uv_rows, 0);
        let copy_w = w.min(pitch);
        let avail_y = h.min(surface_h);
        for r in 0..avail_y {
            std::ptr::copy_nonoverlapping(
                src.add(r * pitch),
                dst.as_mut_ptr().add(r * w),
                copy_w,
            );
        }
        let uv_src = src.add(surface_h * pitch);
        let uv_dst = dst.as_mut_ptr().add(y_bytes);
        for r in 0..uv_rows {
            std::ptr::copy_nonoverlapping(
                uv_src.add(r * pitch),
                uv_dst.add(r * w),
                copy_w,
            );
        }
    }

    impl MfH264Decoder {
        pub fn new() -> Result<Self> {
            Self::new_for_codec(VideoCodec::H264)
        }

        pub fn is_hw_accelerated(&self) -> bool {
            self.hw_accelerated
        }

        pub fn new_for_codec(codec: VideoCodec) -> Result<Self> {
            Self::new_for_codec_with_d3d(codec, None)
        }

        /// Probes whether a low-latency D3D11VA hardware decoder for `codec` (e.g. HEVC / H.265)
        /// is installed and operational on this machine (e.g. Microsoft HEVC Video Extensions).
        pub fn probe_hw_decoder(codec: VideoCodec, shared_d3d: Option<SharedD3d11Device>) -> bool {
            Self::new_for_codec_with_d3d(codec, shared_d3d)
                .map(|d| d.is_hw_accelerated())
                .unwrap_or(false)
        }

        /// Creates a Media Foundation H.264/HEVC decoder. When `shared_d3d` is supplied
        /// (from `D3d11Presenter::shared_device()`), D3D11VA decodes directly into the
        /// presenter's GPU VRAM with zero PCIe readback and zero CPU pixel copies.
        pub fn new_for_codec_with_d3d(
            codec: VideoCodec,
            shared_d3d: Option<SharedD3d11Device>,
        ) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, 0)?;

                let subtype = match codec {
                    VideoCodec::Hevc => MFVideoFormat_HEVC,
                    _ => MFVideoFormat_H264,
                };
                let in_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: subtype,
                };
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: MFVideoFormat_NV12,
                };
                let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count: u32 = 0;
                // Include LOCALMFT so Windows Store Microsoft.HEVCVideoExtension decoder MFTs are discovered!
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_DECODER,
                    MFT_ENUM_FLAG_SYNCMFT
                        | MFT_ENUM_FLAG_LOCALMFT
                        | MFT_ENUM_FLAG_HARDWARE
                        | MFT_ENUM_FLAG_SORTANDFILTER,
                    Some(&in_info),
                    Some(&out_info),
                    &mut activates,
                    &mut count,
                )?;
                if activates.is_null() || count == 0 {
                    bail!("no Media Foundation {:?} decoder MFT available", codec);
                }

                // Prefer binding the presenter's exact shared D3D11 device for zero-copy VRAM decode->present;
                // fall back to a standalone HW D3D11VA device if none was provided.
                let is_shared = shared_d3d.is_some();
                let hw_d3d: Option<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager, String)> =
                    if let Some(sd) = shared_d3d {
                        let mut reset_token = 0u32;
                        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
                        if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt).is_ok() {
                            if let Some(mgr) = mgr_opt {
                                if let Ok(dev_unk) = sd.device.cast::<IUnknown>() {
                                    if mgr.ResetDevice(&dev_unk, reset_token).is_ok() {
                                        Some((sd.device, sd.context, mgr, sd.adapter_name))
                                    } else {
                                        create_hw_d3d11_device_manager(None).ok()
                                    }
                                } else {
                                    create_hw_d3d11_device_manager(None).ok()
                                }
                            } else {
                                create_hw_d3d11_device_manager(None).ok()
                            }
                        } else {
                            create_hw_d3d11_device_manager(None).ok()
                        }
                    } else {
                        create_hw_d3d11_device_manager(None).ok()
                    };

                let configure_dec_in_out =
                    |mft: &IMFTransform| -> Result<(usize, usize)> {
                        let in_type = MFCreateMediaType()?;
                        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                        in_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                        in_type.SetUINT32(
                            &MF_MT_INTERLACE_MODE,
                            MFVideoInterlace_Progressive.0 as u32,
                        )?;
                        // Microsoft HEVC Video Extension MFT requires an initial MF_MT_FRAME_SIZE
                        // before exposing NV12 output media types (ProcessOutput automatically handles
                        // MF_E_TRANSFORM_STREAM_CHANGE when the real stream dimensions differ).
                        if codec == VideoCodec::Hevc {
                            let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(1920, 1080));
                        }
                        if mft.SetInputType(0, &in_type, 0).is_err() {
                            let _ = in_type.DeleteItem(&MF_MT_FRAME_SIZE);
                            mft.SetInputType(0, &in_type, 0)?;
                        }
                        let (_, out_h, out_stride) = select_nv12_output(mft)?;
                        Ok((out_h, out_stride))
                    };

                let list = MftActivateList::from_raw(activates, count);
                let mut chosen: Option<(
                    IMFTransform,
                    Option<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager, String)>,
                    usize,
                    usize,
                )> = None;

                for act in list.as_slice().iter().flatten() {
                    // Attempt 1: D3D11VA hardware-accelerated decode.
                    if let Some(ref d3d) = hw_d3d {
                        if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                            let is_async = mft
                                .GetAttributes()
                                .ok()
                                .and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok())
                                .unwrap_or(0)
                                != 0;
                            if !is_async {
                                let d3d_aware = mft
                                    .GetAttributes()
                                    .ok()
                                    .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok())
                                    .unwrap_or(0)
                                    != 0;
                                if let Ok(attrs) = mft.GetAttributes() {
                                    let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                                }
                                if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                                    let v_true = VARIANT::from(true);
                                    let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &v_true);
                                    if codec == VideoCodec::H264 {
                                        let v_one = VARIANT::from(1u32);
                                        let _ = codec_api
                                            .SetValue(&CODECAPI_AVDecVideoAcceleration_H264, &v_one);
                                    }
                                }
                                let mgr_ptr = d3d.2.as_raw() as usize;
                                if mft
                                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr)
                                    .is_ok()
                                {
                                    tracing::debug!(
                                        d3d_aware,
                                        gpu = %d3d.3,
                                        "mf_codec: decoder accepted D3D11VA device manager"
                                    );
                                    if let Ok((out_h, out_stride)) = configure_dec_in_out(&mft) {
                                        if let Ok(attrs) = mft.GetAttributes() {
                                            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                                        }
                                        chosen = Some((
                                            mft,
                                            Some((
                                                d3d.0.clone(),
                                                d3d.1.clone(),
                                                d3d.2.clone(),
                                                d3d.3.clone(),
                                            )),
                                            out_h,
                                            out_stride,
                                        ));
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    // Attempt 2: Clean CPU software fallback (e.g. GPU-less VM).
                    if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                        let is_async = mft
                            .GetAttributes()
                            .ok()
                            .and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok())
                            .unwrap_or(0)
                            != 0;
                        if is_async {
                            continue;
                        }
                        if let Ok(attrs) = mft.GetAttributes() {
                            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                        }
                        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                            let v_true = VARIANT::from(true);
                            let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &v_true);
                        }
                        if let Ok((out_h, out_stride)) = configure_dec_in_out(&mft) {
                            if let Ok(attrs) = mft.GetAttributes() {
                                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                            }
                            chosen = Some((mft, None, out_h, out_stride));
                            break;
                        }
                    }
                }
                drop(list);

                let Some((mft, d3d_active, out_h, out_stride)) = chosen else {
                    bail!("failed to configure Media Foundation {:?} decoder", codec);
                };
                let out_info = mft.GetOutputStreamInfo(0)?;
                let provides_samples =
                    (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                let out_min_bytes = out_info.cbSize.max(1920 * 1080 * 2);
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                let (d3d_device, d3d_context, dxgi_mgr, hw_accelerated, mode_label) =
                    if let Some((dev, ctx, mgr, gpu_name)) = d3d_active {
                        (
                            Some(dev),
                            Some(ctx),
                            Some(mgr),
                            true,
                            format!("D3D11VA HW: {gpu_name}"),
                        )
                    } else {
                        (None, None, None, false, "CPU SW".to_string())
                    };
                let zero_copy_shared = hw_accelerated && is_shared;
                info!(
                    "mf_codec: Media Foundation {:?} decoder ready ({mode_label}, zero_copy_vram={zero_copy_shared}, low-latency)",
                    codec
                );
                Ok(Self {
                    mft,
                    d3d_device,
                    d3d_context,
                    _dxgi_mgr: dxgi_mgr,
                    staging_tex: None,
                    vram_ring: Vec::new(),
                    vram_ring_size: (0, 0),
                    vram_slot: 0,
                    zero_copy_shared,
                    last_gpu_frame: None,
                    hw_accelerated,
                    width: 0,
                    height: 0,
                    surface_h: out_h,
                    stride: out_stride,
                    bgra_buf: Vec::new(),
                    nv12_buf: Vec::new(),
                    provides_samples,
                    out_min_bytes,
                })
            }
        }

        /// Copies a D3D11VA hardware-decoded NV12 texture slice into a 3-slot VRAM ring
        /// texture on the presenter's shared `ID3D11Device` (~0.04ms pure VRAM->VRAM, zero PCIe,
        /// zero CPU), immediately releasing the decoder's DPB reference surface.
        unsafe fn copy_dxgi_sample_vram(
            &mut self,
            dxgi_buf: &IMFDXGIBuffer,
            w: usize,
            h: usize,
        ) -> Result<()> {
            let (Some(dev), Some(ctx)) = (&self.d3d_device, &self.d3d_context) else {
                bail!("no shared D3D11 device bound");
            };
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() {
                bail!("null DXGI resource");
            }
            let tex = ID3D11Texture2D::from_raw(raw);
            let sub_idx = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let cw = (w as u32).min(desc.Width) & !1;
            let ch = (h as u32).min(desc.Height) & !1;
            if cw < 2 || ch < 2 {
                bail!("invalid DXGI surface size {}x{}", desc.Width, desc.Height);
            }
            if self.vram_ring.len() < 3 || self.vram_ring_size != (cw, ch) {
                let mut ring = Vec::with_capacity(3);
                for _ in 0..3 {
                    ring.push(create_nv12_texture_compat(dev, cw, ch)?);
                }
                self.vram_ring = ring;
                self.vram_ring_size = (cw, ch);
                self.vram_slot = 0;
            }
            let slot = self.vram_slot % self.vram_ring.len();
            self.vram_slot = self.vram_slot.wrapping_add(1);
            let dst_tex = &self.vram_ring[slot];
            let src_box = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: cw,
                bottom: ch,
                back: 1,
            };
            ctx.CopySubresourceRegion(dst_tex, 0, 0, 0, 0, &tex, sub_idx, Some(&src_box));
            self.last_gpu_frame = Some(DecodedGpuFrame {
                texture: dst_tex.clone(),
                width: cw,
                height: ch,
            });
            Ok(())
        }

        /// Copies a D3D11VA hardware-decoded NV12 texture slice into tightly-packed `self.nv12_buf`
        /// via a reusable staging texture, eliminating macroblock height (e.g. 1088 vs 1080) and
        /// GPU pitch padding mismatches across Intel/AMD/NVIDIA drivers.
        unsafe fn copy_dxgi_sample_nv12(
            &mut self,
            dxgi_buf: &IMFDXGIBuffer,
            w: usize,
            h: usize,
        ) -> Result<()> {
            let (Some(dev), Some(ctx)) = (&self.d3d_device, &self.d3d_context) else {
                bail!("no D3D11 device bound");
            };
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() {
                bail!("null DXGI resource");
            }
            let tex = ID3D11Texture2D::from_raw(raw);
            let sub_idx = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if desc.Width == 0 || desc.Height == 0 {
                bail!("empty DXGI texture");
            }

            let need_new = match &self.staging_tex {
                Some((_, sw, sh)) => *sw != desc.Width || *sh != desc.Height,
                None => true,
            };
            if need_new {
                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut st_opt: Option<ID3D11Texture2D> = None;
                dev.CreateTexture2D(&st_desc, None, Some(&mut st_opt))?;
                let st = st_opt.ok_or_else(|| anyhow::anyhow!("null NV12 staging texture"))?;
                self.staging_tex = Some((st, desc.Width, desc.Height));
            }

            let staging = &self.staging_tex.as_ref().unwrap().0;
            ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, sub_idx, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            copy_nv12_planes_tightly(
                mapped.pData as *const u8,
                mapped.RowPitch as usize,
                desc.Height as usize,
                w,
                h,
                &mut self.nv12_buf,
            );
            ctx.Unmap(staging, 0);
            self.stride = w;
            Ok(())
        }

        /// Decodes an H.264/HEVC packet with true zero-copy VRAM output when bound to a
        /// shared `D3d11Presenter` device, or falls back transparently to tightly-packed CPU NV12.
        pub fn decode_zero_copy(
            &mut self,
            width: u32,
            height: u32,
            data: &[u8],
        ) -> Result<Option<DecodedVideoFrame<'_>>> {
            let w = (width & !1) as usize;
            let h = (height & !1) as usize;
            self.width = w as u32;
            self.height = h as u32;
            self.last_gpu_frame = None;
            if self.stride < w {
                self.stride = w;
            }
            unsafe {
                let sample = MFCreateSample()?;
                let buf = MFCreateMemoryBuffer(data.len() as u32)?;
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
                buf.Unlock()?;
                buf.SetCurrentLength(data.len() as u32)?;
                sample.AddBuffer(&buf)?;

                let mut pre_drained = false;
                if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                    if e.code() == MF_E_NOTACCEPTING {
                        pre_drained = self.drain_one_output(w, h, self.zero_copy_shared)?;
                        self.mft.ProcessInput(0, &sample, 0)?;
                    } else {
                        return Err(e.into());
                    }
                }

                if self.drain_one_output(w, h, self.zero_copy_shared)? || pre_drained {
                    if let Some(gpu_frame) = self.last_gpu_frame.take() {
                        return Ok(Some(DecodedVideoFrame::Gpu(gpu_frame)));
                    }
                    return Ok(Some(DecodedVideoFrame::CpuNv12 {
                        data: &self.nv12_buf,
                        width: w,
                        height: h,
                        stride: self.stride,
                    }));
                }
                Ok(None)
            }
        }

        /// Decodes an H.264/HEVC Annex-B packet into raw NV12 bytes + (width, height, stride).
        /// Used by CPU/softbuffer fallback and unit tests.
        pub fn decode_to_nv12(
            &mut self,
            width: u32,
            height: u32,
            data: &[u8],
        ) -> Result<Option<(&[u8], usize, usize, usize)>> {
            let w = (width & !1) as usize;
            let h = (height & !1) as usize;
            self.width = w as u32;
            self.height = h as u32;
            self.last_gpu_frame = None;
            if self.stride < w {
                self.stride = w;
            }

            unsafe {
                let sample = MFCreateSample()?;
                let buf = MFCreateMemoryBuffer(data.len() as u32)?;
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
                buf.Unlock()?;
                buf.SetCurrentLength(data.len() as u32)?;
                sample.AddBuffer(&buf)?;

                let mut pre_drained = false;
                if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                    if e.code() == MF_E_NOTACCEPTING {
                        // Drain buffered decoder output before retrying ProcessInput.
                        pre_drained = self.drain_one_output(w, h, false)?;
                        self.mft.ProcessInput(0, &sample, 0)?;
                    } else {
                        return Err(e.into());
                    }
                }

                if self.drain_one_output(w, h, false)? || pre_drained {
                    return Ok(Some((&self.nv12_buf, w, h, self.stride)));
                }
                Ok(None)
            }
        }

        unsafe fn drain_one_output(&mut self, w: usize, h: usize, allow_vram: bool) -> Result<bool> {
            for _ in 0..3 {
                let mut out_sample_opt = None;
                if !self.provides_samples {
                    let s = MFCreateSample()?;
                    let need = self.out_min_bytes.max((self.stride * h * 2) as u32);
                    let b = MFCreateMemoryBuffer(need)?;
                    s.AddBuffer(&b)?;
                    out_sample_opt = Some(s);
                }
                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(out_sample_opt),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                match self.mft.ProcessOutput(0, &mut out_buf, &mut status) {
                    Ok(()) => {
                        let sample_opt = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                        if let Some(s) = sample_opt {
                            // Path A: D3D11VA hardware surface (IMFDXGIBuffer).
                            if let Ok(buf0) = s.GetBufferByIndex(0) {
                                if let Ok(dxgi_buf) = buf0.cast::<IMFDXGIBuffer>() {
                                    if allow_vram && self.copy_dxgi_sample_vram(&dxgi_buf, w, h).is_ok() {
                                        return Ok(true);
                                    }
                                    if self.copy_dxgi_sample_nv12(&dxgi_buf, w, h).is_ok() {
                                        return Ok(true);
                                    }
                                }
                                // Path B: 2D pitched NV12 buffer (IMF2DBuffer).
                                if let Ok(buf2d) = buf0.cast::<IMF2DBuffer>() {
                                    let mut scan0: *mut u8 = std::ptr::null_mut();
                                    let mut pitch: i32 = 0;
                                    if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                                        let ok = if !scan0.is_null() && pitch > 0 {
                                            let surf_h = self.surface_h.max(h);
                                            copy_nv12_planes_tightly(
                                                scan0 as *const u8,
                                                pitch as usize,
                                                surf_h,
                                                w,
                                                h,
                                                &mut self.nv12_buf,
                                            );
                                            self.stride = w;
                                            true
                                        } else {
                                            false
                                        };
                                        let _ = buf2d.Unlock2D();
                                        if ok {
                                            return Ok(true);
                                        }
                                    }
                                }
                            }
                            // Path C: Generic contiguous buffer fallback.
                            let cbuf = s.ConvertToContiguousBuffer()?;
                            let mut p = std::ptr::null_mut();
                            let mut cur_len = 0u32;
                            cbuf.Lock(&mut p, None, Some(&mut cur_len))?;
                            let nv12 =
                                std::slice::from_raw_parts(p as *const u8, cur_len as usize);
                            let surf_h = self.surface_h.max(h);
                            let cur_stride = self.stride.max(w);
                            if surf_h > h
                                && nv12.len() >= cur_stride * (surf_h + h / 2)
                            {
                                copy_nv12_planes_tightly(
                                    nv12.as_ptr(),
                                    cur_stride,
                                    surf_h,
                                    w,
                                    h,
                                    &mut self.nv12_buf,
                                );
                                self.stride = w;
                            } else {
                                self.nv12_buf.clear();
                                self.nv12_buf.extend_from_slice(nv12);
                            }
                            cbuf.Unlock()?;
                            return Ok(true);
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                        if let Ok((out_w, out_h, out_stride)) = select_nv12_output(&self.mft) {
                            if out_h >= h {
                                self.surface_h = out_h;
                            }
                            if out_stride >= w {
                                self.stride = out_stride;
                            } else if out_w >= w {
                                self.stride = out_w;
                            }
                        }
                        if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                            self.provides_samples = (info.dwFlags
                                & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
                                != 0;
                            self.out_min_bytes = info.cbSize.max((self.stride * h * 2) as u32);
                        }
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                        return Ok(false);
                    }
                    Err(e) => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                        let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);
                        warn!("mf decoder ProcessOutput error: {e}");
                        return Err(e.into());
                    }
                }
            }
            Ok(false)
        }
    }

    unsafe fn select_nv12_output(mft: &IMFTransform) -> Result<(usize, usize, usize)> {
        for idx in 0..32u32 {
            let Ok(mt) = mft.GetOutputAvailableType(0, idx) else {
                break;
            };
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    mft.SetOutputType(0, &mt, 0)?;
                    let frame_size = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                    let out_w = (frame_size >> 32) as usize;
                    let out_h = (frame_size & 0xFFFF_FFFF) as usize;
                    let stride = mt
                        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                        .map(|s| (s as i32).unsigned_abs() as usize)
                        .unwrap_or(out_w);
                    return Ok((out_w, out_h, stride));
                }
            }
        }
        bail!("decoder does not advertise NV12 output")
    }

    impl VideoDecoder for MfH264Decoder {
        fn decode_to_bgra(&mut self, width: u32, height: u32, data: &[u8]) -> Result<Vec<u8>> {
            let mut out = Vec::new();
            self.decode_into_bgra(width, height, data, &mut out)?;
            Ok(out)
        }

        fn decode_into_bgra(
            &mut self,
            width: u32,
            height: u32,
            data: &[u8],
            out: &mut Vec<u8>,
        ) -> Result<()> {
            let w = (width & !1) as usize;
            let h = (height & !1) as usize;
            if let Some((nv12, dw, dh, stride)) = self.decode_to_nv12(width, height, data)? {
                nv12_to_bgra_strided(nv12, dw, dh, stride, out);
                if self.bgra_buf.len() != out.len() {
                    self.bgra_buf.resize(out.len(), 0);
                }
                self.bgra_buf.copy_from_slice(out);
                return Ok(());
            }
            if !self.bgra_buf.is_empty() {
                if out.len() != self.bgra_buf.len() {
                    out.resize(self.bgra_buf.len(), 0);
                }
                out.copy_from_slice(&self.bgra_buf);
                return Ok(());
            }
            out.resize(w * h * 4, 0);
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use win_mf::{DecodedVideoFrame, MfH264Decoder, MfH264Encoder};

#[cfg(not(windows))]
pub enum DecodedVideoFrame<'a> {
    Gpu(crate::d3d11_present::DecodedGpuFrame),
    CpuNv12 {
        data: &'a [u8],
        width: usize,
        height: usize,
        stride: usize,
    },
}

#[cfg(not(windows))]
pub struct MfH264Encoder;

#[cfg(not(windows))]
impl MfH264Encoder {
    pub fn new(_fps: u32, _bitrate_bps: u32) -> Result<Self> {
        bail!("Media Foundation H.264 encoder is Windows-only")
    }
    pub fn new_hw_for_codec(_codec: VideoCodec, _fps: u32, _bitrate_bps: u32) -> Result<Self> {
        bail!("Media Foundation hardware encoder is Windows-only")
    }
    pub fn new_hw_for_codec_preferred(
        _codec: VideoCodec,
        _fps: u32,
        _bitrate_bps: u32,
        _preferred: Option<EncoderBackend>,
    ) -> Result<Self> {
        bail!("Media Foundation hardware encoder is Windows-only")
    }
}

#[cfg(not(windows))]
impl VideoEncoder for MfH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }
    fn backend(&self) -> EncoderBackend {
        EncoderBackend::MfSoftwareH264
    }
    fn encode_bgra(&mut self, _w: u32, _h: u32, _bgra: &[u8]) -> Result<Option<(Vec<u8>, bool)>> {
        bail!("Media Foundation H.264 encoder is Windows-only")
    }
}

#[cfg(not(windows))]
pub struct MfH264Decoder;

#[cfg(not(windows))]
impl MfH264Decoder {
    pub fn new() -> Result<Self> {
        bail!("Media Foundation H.264 decoder is Windows-only")
    }
    pub fn new_for_codec(_codec: VideoCodec) -> Result<Self> {
        bail!("Media Foundation decoder is Windows-only")
    }
    pub fn new_for_codec_with_d3d(
        _codec: VideoCodec,
        _shared_d3d: Option<crate::d3d11_present::SharedD3d11Device>,
    ) -> Result<Self> {
        bail!("Media Foundation decoder is Windows-only")
    }
    pub fn decode_zero_copy(
        &mut self,
        _width: u32,
        _height: u32,
        _data: &[u8],
    ) -> Result<Option<DecodedVideoFrame<'_>>> {
        bail!("Media Foundation decoder is Windows-only")
    }
    pub fn is_hw_accelerated(&self) -> bool {
        false
    }
    pub fn probe_hw_decoder(
        _codec: VideoCodec,
        _shared_d3d: Option<crate::d3d11_present::SharedD3d11Device>,
    ) -> bool {
        false
    }
}

#[cfg(not(windows))]
impl VideoDecoder for MfH264Decoder {
    fn decode_to_bgra(&mut self, _w: u32, _h: u32, _data: &[u8]) -> Result<Vec<u8>> {
        bail!("Media Foundation H.264 decoder is Windows-only")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bgra_nv12_roundtrip_colors() {
        let w = 64usize;
        let h = 64usize;
        let mut bgra = vec![0u8; w * h * 4];
        // Fill solid teal-ish color (B=180, G=120, R=60, A=255).
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 180;
            px[1] = 120;
            px[2] = 60;
            px[3] = 255;
        }
        let mut nv12 = Vec::new();
        bgra_to_nv12(&bgra, w, h, &mut nv12);
        assert_eq!(nv12.len(), w * h * 3 / 2);

        let mut out = Vec::new();
        nv12_to_bgra(&nv12, w, h, &mut out);
        assert_eq!(out.len(), bgra.len());
        for px in out.chunks_exact(4) {
            assert!((px[0] as i32 - 180).abs() <= 4, "B mismatch: {}", px[0]);
            assert!((px[1] as i32 - 120).abs() <= 4, "G mismatch: {}", px[1]);
            assert!((px[2] as i32 - 60).abs() <= 4, "R mismatch: {}", px[2]);
            assert_eq!(px[3], 255);
        }
    }

    #[test]
    fn test_nv12_to_bgra_strided_parallel_path() {
        let w = 320usize;
        let h = 280usize;
        let stride = 384usize; // padded stride > width
        let mut nv12 = vec![0u8; stride * h + stride * (h / 2)];
        // Neutral mid-gray: Y=128, U=128, V=128
        nv12.fill(128);
        let mut out = Vec::new();
        nv12_to_bgra_strided(&nv12, w, h, stride, &mut out);
        assert_eq!(out.len(), w * h * 4);
        assert_eq!(out[3], 255);
        assert!((out[0] as i32 - out[2] as i32).abs() <= 2);
    }

    #[cfg(windows)]
    #[test]
    fn test_is_h264_keyframe() {
        assert!(win_mf::is_h264_keyframe(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 0x88]));
        assert!(win_mf::is_h264_keyframe(&[0, 0, 1, 0x25, 0x00]));
        assert!(!win_mf::is_h264_keyframe(&[0, 0, 0, 1, 0x41, 0x9A, 0x00]));
        // HEVC IDR_W_RADL (type 19 -> byte 0x26), CRA_NUT (type 21 -> byte 0x2A), non-IDR TRAIL_R (type 1 -> byte 0x02)
        assert!(win_mf::is_hevc_keyframe(&[0, 0, 0, 1, 0x26, 0x01, 0xAF]));
        assert!(win_mf::is_hevc_keyframe(&[0, 0, 1, 0x2A, 0x01]));
        assert!(!win_mf::is_hevc_keyframe(&[0, 0, 0, 1, 0x02, 0x01, 0x00]));
    }

    #[cfg(windows)]
    #[test]
    fn test_classify_backend_all_gpu_vendors() {
        assert_eq!(
            win_mf::classify_backend("NVIDIA H.264 Encoder MFT"),
            EncoderBackend::Nvenc
        );
        assert_eq!(
            win_mf::classify_backend("AMDh265Encoder"),
            EncoderBackend::Amf
        );
        assert_eq!(
            win_mf::classify_backend("AMD Radeon(TM) 780M Graphics Video Encoder"),
            EncoderBackend::Amf
        );
        assert_eq!(
            win_mf::classify_backend("Intel® Quick Sync Video H.264 Encoder MFT"),
            EncoderBackend::QuickSync
        );
        assert_eq!(
            win_mf::classify_backend("Intel(R) Arc(TM) A770 HEVC Encoder"),
            EncoderBackend::QuickSync
        );
        assert_eq!(
            win_mf::classify_backend("H264 Encoder MFT"),
            EncoderBackend::MfSoftwareH264
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_local_gpu_probe_and_hw_codec_roundtrip() {
        let probed = crate::codec::detect_hw_encoders();
        eprintln!("[GPU-PROBE] detected encoders = {probed:?}");
        assert!(probed.contains(&EncoderBackend::MfSoftwareH264));

        // Verify hardware H.264 encode + D3D11VA decode roundtrip on any machine with a HW GPU.
        if let Ok(mut enc) = MfH264Encoder::new_hw_for_codec(VideoCodec::H264, 60, 12_000_000) {
            eprintln!("[GPU-ENC] H.264 hardware encoder backend = {:?}", enc.backend());
            let w = 640u32;
            let h = 360u32;
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            for px in bgra.chunks_exact_mut(4) {
                px[0] = 200; // B
                px[1] = 110; // G
                px[2] = 50;  // R
                px[3] = 255;
            }
            let mut dec = MfH264Decoder::new_for_codec(VideoCodec::H264)
                .expect("H.264 decoder init");
            eprintln!("[GPU-DEC] H.264 D3D11VA hw_accelerated = {}", dec.is_hw_accelerated());
            assert!(dec.is_hw_accelerated(), "expected D3D11VA HW decode on GPU host");

            let mut decoded_ok = false;
            for i in 0..8 {
                if i == 0 {
                    enc.force_keyframe();
                }
                if let Some((pkt, _kf)) = enc.encode_bgra(w, h, &bgra).expect("HW H.264 encode") {
                    if let Some((nv12, dw, dh, stride)) =
                        dec.decode_to_nv12(w, h, &pkt).expect("HW H.264 decode")
                    {
                        assert_eq!((dw, dh), (w as usize, h as usize));
                        assert!(stride >= w as usize);
                        assert!(nv12.len() >= stride * (h as usize) * 3 / 2);
                        decoded_ok = true;
                        break;
                    }
                }
            }
            assert!(decoded_ok, "expected at least one decoded frame from HW H.264 roundtrip");

            // Also verify TRUE zero-copy VRAM decode path using a shared D3D11 device.
            if let Ok((dev, ctx, _mgr, name)) = unsafe { win_mf::create_hw_d3d11_device_manager(None) } {
                let shared = crate::d3d11_present::SharedD3d11Device {
                    device: dev,
                    context: ctx,
                    adapter_name: name,
                };
                let mut zc_dec =
                    MfH264Decoder::new_for_codec_with_d3d(VideoCodec::H264, Some(shared))
                        .expect("zero-copy shared-D3D11 decoder init");
                let mut got_gpu_surface = false;
                for i in 0..8 {
                    if i == 0 {
                        enc.force_keyframe();
                    }
                    if let Some((pkt, _kf)) = enc.encode_bgra(w, h, &bgra).expect("HW H.264 encode") {
                        if let Some(DecodedVideoFrame::Gpu(gf)) =
                            zc_dec.decode_zero_copy(w, h, &pkt).expect("zero-copy decode")
                        {
                            assert_eq!((gf.width, gf.height), (w, h));
                            got_gpu_surface = true;
                            break;
                        }
                    }
                }
                assert!(
                    got_gpu_surface,
                    "expected DecodedVideoFrame::Gpu zero-copy VRAM surface on GPU host"
                );
            }

            // Benchmark real 2560x1440@60fps 18Mbps -> 3Mbps LIVE-ABR CBR NVENC + Zero-Copy VRAM D3D11VA Decode.
            if let (Ok(mut enc2k), Ok((dev, ctx, _mgr, name))) = (
                MfH264Encoder::new_hw_for_codec(VideoCodec::H264, 60, 18_000_000),
                unsafe { win_mf::create_hw_d3d11_device_manager(None) },
            ) {
                let shared = crate::d3d11_present::SharedD3d11Device {
                    device: dev,
                    context: ctx,
                    adapter_name: name,
                };
                if let Ok(mut dec2k) =
                    MfH264Decoder::new_for_codec_with_d3d(VideoCodec::H264, Some(shared))
                {
                    let (w2, h2) = (2560u32, 1440u32);
                    let mut bgra2k = vec![0u8; (w2 * h2 * 4) as usize];
                    // Realistic moving 2K desktop/game scene (smooth gradients + moving sharp UI tiles)
                    // that has plenty of bitrate headroom between 18 Mbps and 3 Mbps (unlike white noise at QP=51).
                    let fill_scene = |buf: &mut [u8], frame: usize| {
                        let ox = frame * 17;
                        let oy = frame * 11;
                        for y in 0..h2 as usize {
                            let row = y * (w2 as usize) * 4;
                            let gy = ((y + oy) & 0xFF) as u8;
                            let band = (((y + oy) / 12) & 1) as u8;
                            for x in 0..w2 as usize {
                                let gx = ((x + ox) & 0xFF) as u8;
                                let checker = ((((x + ox) / 16) ^ ((y + oy) / 16)) & 1) as u8;
                                let p = row + x * 4;
                                buf[p] = gx.wrapping_add(checker * 60);
                                buf[p + 1] = gy.wrapping_add(band * 50);
                                buf[p + 2] = gx ^ gy;
                                buf[p + 3] = 255;
                            }
                        }
                    };
                    let mut enc_us_sum = 0u128;
                    let mut dec_us_sum = 0u128;
                    let mut idr_bytes = 0usize;
                    let mut p_bytes_sum = 0usize;
                    let mut max_p_bytes = 0usize;
                    let mut p_cnt = 0usize;
                    let mut gpu_frames = 0usize;
                    for i in 0..24usize {
                        if i == 0 {
                            enc2k.force_keyframe();
                        }
                        fill_scene(&mut bgra2k, i);
                        let te = std::time::Instant::now();
                        if let Some((pkt, kf)) =
                            enc2k.encode_bgra(w2, h2, &bgra2k).expect("2K NVENC encode")
                        {
                            let eu = te.elapsed().as_micros();
                            if i >= 6 {
                                enc_us_sum += eu;
                            }
                            if kf && idr_bytes == 0 {
                                idr_bytes = pkt.len();
                            } else if !kf && i >= 6 {
                                p_bytes_sum += pkt.len();
                                max_p_bytes = max_p_bytes.max(pkt.len());
                                p_cnt += 1;
                            }
                            let td = std::time::Instant::now();
                            if let Some(DecodedVideoFrame::Gpu(gf)) =
                                dec2k.decode_zero_copy(w2, h2, &pkt).expect("2K ZC decode")
                            {
                                assert_eq!((gf.width, gf.height), (w2, h2));
                                if i >= 6 {
                                    dec_us_sum += td.elapsed().as_micros();
                                    gpu_frames += 1;
                                }
                            }
                        }
                    }
                    let avg_enc_ms = if gpu_frames > 0 {
                        (enc_us_sum as f64 / gpu_frames as f64) / 1000.0
                    } else {
                        0.0
                    };
                    let avg_dec_ms = if gpu_frames > 0 {
                        (dec_us_sum as f64 / gpu_frames as f64) / 1000.0
                    } else {
                        0.0
                    };
                    let avg_p_kb = if p_cnt > 0 {
                        (p_bytes_sum as f64 / p_cnt as f64) / 1024.0
                    } else {
                        0.0
                    };
                    let max_p_kb = max_p_bytes as f64 / 1024.0;
                    eprintln!(
                        "[BENCH 2560x1440@60 18Mbps CBR] gpu_frames={gpu_frames} avg_enc_incl_cpu_nv12={avg_enc_ms:.2}ms avg_zc_vram_dec={avg_dec_ms:.2}ms idr={:.1}KB avg_p={avg_p_kb:.1}KB max_p={max_p_kb:.1}KB",
                        idr_bytes as f64 / 1024.0
                    );
                    assert!(gpu_frames >= 12, "expected >=12 steady 2K zero-copy GPU frames");
                    assert!(
                        max_p_kb < 120.0,
                        "CBR failed to cap worst-case 2K P-frame size: {max_p_kb:.1}KB"
                    );

                    // Verify LIVE mid-stream ABR bitrate drop (18 Mbps -> 3 Mbps) without restarting encoder!
                    enc2k.set_bitrate(3_000_000);
                    let mut p2_bytes_sum = 0usize;
                    let mut p2_max = 0usize;
                    let mut p2_cnt = 0usize;
                    for i in 24..54usize {
                        fill_scene(&mut bgra2k, i);
                        if let Some((pkt, kf)) =
                            enc2k.encode_bgra(w2, h2, &bgra2k).expect("2K ABR step-down encode")
                        {
                            if !kf && i >= 30 {
                                p2_bytes_sum += pkt.len();
                                p2_max = p2_max.max(pkt.len());
                                p2_cnt += 1;
                            }
                            let _ = dec2k.decode_zero_copy(w2, h2, &pkt).expect("2K ABR decode");
                        }
                    }
                    let avg_p2_kb = if p2_cnt > 0 {
                        (p2_bytes_sum as f64 / p2_cnt as f64) / 1024.0
                    } else {
                        0.0
                    };
                    let max_p2_kb = p2_max as f64 / 1024.0;
                    eprintln!(
                        "[BENCH 2560x1440@60 LIVE-ABR 18M->3M] p2_cnt={p2_cnt} avg_p={avg_p2_kb:.1}KB max_p={max_p2_kb:.1}KB (was {avg_p_kb:.1}KB @18M)"
                    );
                    assert!(p2_cnt >= 16, "expected >=16 frames after live ABR step-down");
                    assert!(
                        avg_p2_kb < avg_p_kb * 0.55,
                        "live NVENC set_bitrate(3M) did not reduce frame size: {avg_p2_kb:.1}KB vs {avg_p_kb:.1}KB"
                    );
                }
            }
        }
        // Also probe & benchmark HEVC (H.265) hardware encoder + D3D11VA zero-copy decoder!
        match MfH264Encoder::new_hw_for_codec(VideoCodec::Hevc, 60, 4_500_000) {
            Ok(mut hevc_enc) => {
                eprintln!("[GPU-ENC] HEVC hardware encoder backend = {:?}", hevc_enc.backend());
                match unsafe { win_mf::create_hw_d3d11_device_manager(None) }
                    .ok()
                    .and_then(|(dev, ctx, _mgr, name)| {
                        let shared = crate::d3d11_present::SharedD3d11Device {
                            device: dev,
                            context: ctx,
                            adapter_name: name,
                        };
                        MfH264Decoder::new_for_codec_with_d3d(VideoCodec::Hevc, Some(shared)).ok()
                    })
                    .or_else(|| MfH264Decoder::new_for_codec(VideoCodec::Hevc).ok())
                {
                    Some(mut hevc_dec) => {
                        eprintln!(
                            "[GPU-DEC] HEVC D3D11VA hw_accelerated = {}",
                            hevc_dec.is_hw_accelerated()
                        );
                        let (w2, h2) = (2560u32, 1440u32);
                        let mut bgra2k = vec![0u8; (w2 * h2 * 4) as usize];
                        let mut p_sum = 0usize;
                        let mut p_max = 0usize;
                        let mut p_cnt = 0usize;
                        let mut gpu_ok = 0usize;
                        let mut dec_ok = 0usize;
                        for i in 0..24usize {
                            if i == 0 {
                                hevc_enc.force_keyframe();
                            }
                            let ox = i * 17;
                            let oy = i * 11;
                            for y in 0..h2 as usize {
                                let row = y * (w2 as usize) * 4;
                                let gy = ((y + oy) & 0xFF) as u8;
                                let band = (((y + oy) / 12) & 1) as u8;
                                for x in 0..w2 as usize {
                                    let gx = ((x + ox) & 0xFF) as u8;
                                    let checker = ((((x + ox) / 16) ^ ((y + oy) / 16)) & 1) as u8;
                                    let p = row + x * 4;
                                    bgra2k[p] = gx.wrapping_add(checker * 60);
                                    bgra2k[p + 1] = gy.wrapping_add(band * 50);
                                    bgra2k[p + 2] = gx ^ gy;
                                    bgra2k[p + 3] = 255;
                                }
                            }
                            if let Some((pkt, kf)) = hevc_enc.encode_bgra(w2, h2, &bgra2k).expect("HEVC 2K encode") {
                                if !kf && i >= 6 {
                                    p_sum += pkt.len();
                                    p_max = p_max.max(pkt.len());
                                    p_cnt += 1;
                                }
                                match hevc_dec.decode_zero_copy(w2, h2, &pkt).expect("HEVC 2K decode") {
                                    Some(DecodedVideoFrame::Gpu(gf)) => {
                                        assert_eq!((gf.width, gf.height), (w2, h2));
                                        gpu_ok += 1;
                                        dec_ok += 1;
                                    }
                                    Some(DecodedVideoFrame::CpuNv12 { width: dw, height: dh, .. }) => {
                                        assert_eq!((dw, dh), (w2 as usize, h2 as usize));
                                        dec_ok += 1;
                                    }
                                    None => {}
                                }
                            }
                        }
                        let avg_kb = if p_cnt > 0 { (p_sum as f64 / p_cnt as f64) / 1024.0 } else { 0.0 };
                        eprintln!(
                            "[BENCH HEVC 2560x1440@60 4.5Mbps CBR Qvs=65] dec_ok={dec_ok} zc_gpu={gpu_ok} avg_p={avg_kb:.1}KB max_p={:.1}KB",
                            p_max as f64 / 1024.0
                        );
                        assert!(dec_ok >= 12, "expected >=12 decoded 2K HEVC frames");
                    }
                    None => eprintln!("[GPU-DEC] HEVC decoder unavailable"),
                }
            }
            Err(e) => eprintln!("[GPU-ENC] HEVC HW encoder info: {e}"),
        }
    }
}
