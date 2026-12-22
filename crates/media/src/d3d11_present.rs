//! Hardware-accelerated D3D11 SwapChain Presenter for the UU Lite v3 viewer.
//!
//! Accepts either NV12 (directly from `MfH264Decoder::decode_to_nv12`) or BGRA
//! (from `TileJpeg` / `Lz4Bgra` fallback) and renders onto a
//! `DXGI_SWAP_EFFECT_FLIP_DISCARD` swap chain with zero CPU pixel loops.
//!
//! When GPU Super-Resolution / Sharpening (`sharpness > 0`, default `2 = Standard`)
//! is enabled, uses a two-stage VRAM shader pipeline:
//!   0. `ID3D11VideoProcessor` (`OPTIMAL_QUALITY`) converts NV12 -> BGRA at 1:1 native resolution.
//!   1. `ps_resample`: 16-tap Lanczos-2 with madVR-style anti-ringing (and bilinear-prefiltered
//!      area downscaling above 1.65x; lossless 1:1 point fetch when source == dest).
//!   2. `ps_cas`: AMD FidelityFX CAS (Contrast Adaptive Sharpening) in output pixel space for
//!      razor-sharp 1K <-> 2K text and game edges without ringing halos.
//!
//! Falls back cleanly to direct `ID3D11VideoProcessor` blit when `sharpness == 0` or if
//! `d3dcompiler_47.dll` is unavailable on a stripped host.

/// Sharpness preset levels for the GPU Lanczos-2 + AMD CAS presentation pipeline.
pub const SHARPNESS_OFF: u8 = 0;
pub const SHARPNESS_SOFT: u8 = 1;
pub const SHARPNESS_STANDARD: u8 = 2;
pub const SHARPNESS_STRONG: u8 = 3;

/// Computes the effective AMD FidelityFX CAS strength (`0.0..=1.0`, mapping linearly to
/// CAS peak `0.0 .. -0.20`) for a given user preset (`0=Off, 1=Soft, 2=Standard, 3=Strong`)
/// and active source/destination pixel dimensions.
///
/// Cross-resolution scaling (1K <-> 2K, windowed 36px chrome bar, zoom) gets full ringing-free
/// contrast recovery; exact 1:1 native fullscreen gently dials back strength to preserve native
/// pixels while still polishing minor 4:2:0 / codec softness.
pub fn effective_cas_strength(
    level: u8,
    src_rect_w: u32,
    src_rect_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> f32 {
    let is_1to1 = src_rect_w == dst_w && src_rect_h == dst_h;
    match level {
        0 => 0.0,
        1 => if is_1to1 { 0.16 } else { 0.45 },
        2 => if is_1to1 { 0.30 } else { 0.74 },
        _ => if is_1to1 { 0.56 } else { 0.98 },
    }
}


/// Computes an aspect-ratio-preserving letterbox/pillarbox destination viewport
/// `(x, y, w, h)` in physical pixels inside `(dst_w, dst_h)` for a source frame `(src_w, src_h)`.
/// Shared between GPU/CPU presenters and mouse coordinate mapping for 1:1 cursor accuracy.
pub fn fit_viewport(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (i32, i32, i32, i32) {
    let dw = dst_w.max(1) as u64;
    let dh = dst_h.max(1) as u64;
    if src_w == 0 || src_h == 0 {
        return (0, 0, dw as i32, dh as i32);
    }
    let sw = src_w as u64;
    let sh = src_h as u64;
    if sw * dh >= dw * sh {
        // Source is wider than or equal to window aspect -> fit width, letterbox top/bottom.
        let vw = dw;
        let vh = ((dw * sh + sw / 2) / sw).clamp(1, dh);
        let vx = 0;
        let vy = (dh - vh) / 2;
        (vx as i32, vy as i32, vw as i32, vh as i32)
    } else {
        // Source is taller than window aspect -> fit height, pillarbox left/right.
        let vh = dh;
        let vw = ((dh * sw + sh / 2) / sh).clamp(1, dw);
        let vx = (dw - vw) / 2;
        let vy = 0;
        (vx as i32, vy as i32, vw as i32, vh as i32)
    }
}

/// Computes the zoomed & panned source pixel rectangle `(left, top, right, bottom)` inside
/// `(src_w, src_h)` for `zoom` in `1.0..=4.0` and normalized center `(pan_x, pan_y)` in `0.0..=1.0`.
pub fn compute_zoom_source_rect(
    src_w: u32,
    src_h: u32,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
) -> (i32, i32, i32, i32) {
    let w = src_w.max(2) as f32;
    let h = src_h.max(2) as f32;
    let z = if zoom.is_finite() {
        zoom.clamp(1.0, 4.0)
    } else {
        1.0
    };
    if z <= 1.001 {
        return (0, 0, src_w.max(2) as i32, src_h.max(2) as i32);
    }
    let half = 0.5 / z;
    let cx = if pan_x.is_finite() {
        pan_x.clamp(half, 1.0 - half)
    } else {
        0.5
    };
    let cy = if pan_y.is_finite() {
        pan_y.clamp(half, 1.0 - half)
    } else {
        0.5
    };
    let left = ((cx - half) * w).round().clamp(0.0, w - 2.0) as i32;
    let top = ((cy - half) * h).round().clamp(0.0, h - 2.0) as i32;
    let right = ((cx + half) * w)
        .round()
        .clamp((left + 2) as f32, w) as i32;
    let bottom = ((cy + half) * h)
        .round()
        .clamp((top + 2) as f32, h) as i32;
    (left, top, right, bottom)
}

#[cfg(windows)]
pub use win_present::{D3d11Presenter, DecodedGpuFrame, SharedD3d11Device};

#[cfg(not(windows))]
#[derive(Clone)]
pub struct SharedD3d11Device;

#[cfg(not(windows))]
#[derive(Clone)]
pub struct DecodedGpuFrame {
    pub width: u32,
    pub height: u32,
}

#[cfg(not(windows))]
pub struct D3d11Presenter;

#[cfg(not(windows))]
impl D3d11Presenter {
    pub fn new(_hwnd: isize, _width: u32, _height: u32) -> Result<Self> {
        anyhow::bail!("D3d11Presenter is Windows-only")
    }
    pub fn shared_device(&self) -> SharedD3d11Device {
        SharedD3d11Device
    }
    pub fn resize(&mut self, _width: u32, _height: u32) -> Result<()> {
        Ok(())
    }
    pub fn set_stretch(&mut self, _stretch: bool) {}
    pub fn set_top_inset(&mut self, _top_inset: u32) {}
    pub fn set_sharpness(&mut self, _level: u8) {}
    pub fn sharpness(&self) -> u8 {
        0
    }
    pub fn cas_active(&self) -> bool {
        false
    }
    pub fn set_view_transform(&mut self, _zoom: f32, _pan_x: f32, _pan_y: f32) {}
    pub fn clear_dark(&mut self) -> Result<()> {
        Ok(())
    }
    pub fn present_gpu_nv12(&mut self, _frame: &DecodedGpuFrame) -> Result<()> {
        Ok(())
    }
    pub fn readback_gpu_frame_bgra(&self, _frame: &DecodedGpuFrame) -> Result<Vec<u8>> {
        anyhow::bail!("D3d11Presenter is Windows-only")
    }
    pub fn present_nv12(&mut self, _nv12: &[u8], _w: u32, _h: u32, _stride: usize) -> Result<()> {
        Ok(())
    }
    pub fn present_bgra(&mut self, _bgra: &[u8], _w: u32, _h: u32) -> Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
mod win_present {
    use super::{
        compute_zoom_source_rect, effective_cas_strength, fit_viewport, SHARPNESS_STANDARD,
    };
    use anyhow::{bail, Result};
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use tracing::{info, warn};
    use windows::core::{Interface, HRESULT, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Direct3D::{
        ID3DBlob, D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
        ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
        ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, ID3D11VideoContext,
        ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER,
        D3D11_BIND_DECODER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
        D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_CULL_NONE,
        D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC,
        D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
        D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
        DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIDevice, IDXGIDevice1, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1,
        DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING,
        DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct ScaleCasParams {
        pub src_left: f32,
        pub src_top: f32,
        pub src_rect_w: f32,
        pub src_rect_h: f32,
        pub src_w: f32,
        pub src_h: f32,
        pub dst_w: f32,
        pub dst_h: f32,
        pub dst_origin_x: f32,
        pub dst_origin_y: f32,
        pub cas_strength: f32,
        pub antiring: f32,
    }

    pub(super) const SHADER_HLSL: &str = r#"
cbuffer ScaleCasParams : register(b0) {
    float4 u_src_rect; // (left, top, rect_w, rect_h) in source pixels
    float4 u_dims;     // (src_w, src_h, dst_w, dst_h)
    float4 u_cas_cfg;  // (dst_origin_x, dst_origin_y, cas_strength, antiring)
};

Texture2D<float4> srcTex : register(t0);
SamplerState linSamp : register(s0);

struct VSOut {
    float4 pos : SV_Position;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

static const float PI = 3.14159265359;

float lanczos2(float x) {
    float ax = abs(x);
    if (ax < 1e-4) return 1.0;
    if (ax >= 2.0) return 0.0;
    float px = PI * ax;
    return (sin(px) / px) * (sin(px * 0.5) / (px * 0.5));
}

float4 ps_resample(float4 pos : SV_Position) : SV_Target {
    float2 dst_size = max(u_dims.zw, float2(1.0, 1.0));
    float2 src_size = max(u_dims.xy, float2(1.0, 1.0));
    int2 src_max = max(int2(src_size) - int2(1, 1), int2(0, 0));

    float2 uv_out = pos.xy / dst_size;
    float2 src_px = u_src_rect.xy + uv_out * u_src_rect.zw;
    float2 scale = u_src_rect.zw / dst_size;

    // Exact 1:1 pixel match -> lossless point fetch (zero resampling softness).
    if (abs(scale.x - 1.0) < 1e-3 && abs(scale.y - 1.0) < 1e-3
        && abs(frac(u_src_rect.x)) < 1e-3 && abs(frac(u_src_rect.y)) < 1e-3) {
        int2 ip = clamp(int2(floor(src_px)), int2(0, 0), src_max);
        return float4(srcTex.Load(int3(ip, 0)).rgb, 1.0);
    }

    // Heavy downscaling (> 1.65x, e.g. 4K -> 1080p or tiny viewer window):
    // 4x4 hardware-bilinear prefiltered Lanczos grid covering [-s, +s] smoothly.
    if (max(scale.x, scale.y) > 1.65) {
        float2 inv_src = 1.0 / src_size;
        float2 step_px = scale * 0.5;
        float2 uv_min = (u_src_rect.xy + 0.5) * inv_src;
        float2 uv_max = (u_src_rect.xy + u_src_rect.zw - 0.5) * inv_src;
        float3 acc = float3(0.0, 0.0, 0.0);
        float wsum = 0.0;
        [unroll]
        for (int j = 0; j < 4; ++j) {
            float oy = float(j) - 1.5;
            float wy = lanczos2(oy);
            [unroll]
            for (int i = 0; i < 4; ++i) {
                float ox = float(i) - 1.5;
                float w = lanczos2(ox) * wy;
                float2 uv = clamp((src_px + float2(ox, oy) * step_px) * inv_src, uv_min, uv_max);
                acc += srcTex.SampleLevel(linSamp, uv, 0.0).rgb * w;
                wsum += w;
            }
        }
        return float4(saturate(acc / max(wsum, 1e-5)), 1.0);
    }

    // Primary regime: ALL upscaling (1K -> 2K, 1K -> 4K, zoom) AND moderate downscaling
    // (2K -> 1K at 1.333x, 2K -> 900p at 1.6x, 36px windowed chrome bar at 1.03x).
    // 4x4 Lanczos-2 with adaptive support taper + madVR/mpv anti-ringing.
    float2 p0f = floor(src_px - 0.5);
    float2 f = (src_px - 0.5) - p0f;
    int2 p0 = int2(p0f);
    int2 lo = clamp(int2(floor(u_src_rect.xy)), int2(0, 0), src_max);
    int2 hi = clamp(int2(ceil(u_src_rect.xy + u_src_rect.zw)) - int2(1, 1), lo, src_max);

    float2 inv_rad = 1.0 / clamp(scale * 0.85, 1.0, 1.45);

    float wx[4];
    float wy[4];
    wx[0] = lanczos2((-1.0 - f.x) * inv_rad.x);
    wx[1] = lanczos2(( 0.0 - f.x) * inv_rad.x);
    wx[2] = lanczos2(( 1.0 - f.x) * inv_rad.x);
    wx[3] = lanczos2(( 2.0 - f.x) * inv_rad.x);

    wy[0] = lanczos2((-1.0 - f.y) * inv_rad.y);
    wy[1] = lanczos2(( 0.0 - f.y) * inv_rad.y);
    wy[2] = lanczos2(( 1.0 - f.y) * inv_rad.y);
    wy[3] = lanczos2(( 2.0 - f.y) * inv_rad.y);

    float3 acc = float3(0.0, 0.0, 0.0);
    float wsum = 0.0;
    float3 c_min = float3(1.0, 1.0, 1.0);
    float3 c_max = float3(0.0, 0.0, 0.0);

    [unroll]
    for (int j = 0; j < 4; ++j) {
        int sy = clamp(p0.y + j - 1, lo.y, hi.y);
        float w_y = wy[j];
        [unroll]
        for (int i = 0; i < 4; ++i) {
            int sx = clamp(p0.x + i - 1, lo.x, hi.x);
            float3 col = srcTex.Load(int3(sx, sy, 0)).rgb;
            if ((i == 1 || i == 2) && (j == 1 || j == 2)) {
                c_min = min(c_min, col);
                c_max = max(c_max, col);
            }
            float w = wx[i] * w_y;
            acc += col * w;
            wsum += w;
        }
    }

    float3 res = acc / max(wsum, 1e-5);
    float3 clamped = clamp(res, c_min, c_max);
    res = lerp(res, clamped, saturate(u_cas_cfg.w));
    return float4(saturate(res), 1.0);
}

float3 load_scaled(int2 p, int2 pmax) {
    return srcTex.Load(int3(clamp(p, int2(0, 0), pmax), 0)).rgb;
}

float4 ps_cas(float4 pos : SV_Position) : SV_Target {
    int2 dst_max = max(int2(u_dims.zw) - int2(1, 1), int2(0, 0));
    int2 p = int2(floor(pos.xy)) - int2(u_cas_cfg.xy);

    float3 e = load_scaled(p, dst_max);
    float sharpness = saturate(u_cas_cfg.z);
    if (sharpness <= 1e-3) {
        return float4(e, 1.0);
    }

    // AMD FidelityFX CAS (Contrast Adaptive Sharpening, 3x3 neighborhood).
    float3 a = load_scaled(p + int2(-1, -1), dst_max);
    float3 b = load_scaled(p + int2( 0, -1), dst_max);
    float3 c = load_scaled(p + int2( 1, -1), dst_max);
    float3 d = load_scaled(p + int2(-1,  0), dst_max);
    float3 f = load_scaled(p + int2( 1,  0), dst_max);
    float3 g = load_scaled(p + int2(-1,  1), dst_max);
    float3 h = load_scaled(p + int2( 0,  1), dst_max);
    float3 i = load_scaled(p + int2( 1,  1), dst_max);

    float3 mnRGB = min(min(min(d, e), min(f, b)), h);
    float3 mnRGB2 = min(mnRGB, min(min(a, c), min(g, i)));
    mnRGB += mnRGB2;

    float3 mxRGB = max(max(max(d, e), max(f, b)), h);
    float3 mxRGB2 = max(mxRGB, max(max(a, c), max(g, i)));
    mxRGB += mxRGB2;

    float3 rcpMRGB = 1.0 / max(mxRGB, float3(1e-5, 1e-5, 1e-5));
    float3 ampRGB = saturate(min(mnRGB, 2.0 - mxRGB) * rcpMRGB);
    ampRGB = sqrt(ampRGB);

    // Smooth linear ramp from 0.0 (identity) to -0.20 (-1/5, AMD CAS ringing-free ceiling).
    float peak = -0.20 * sharpness;
    float3 wRGB = ampRGB * peak;
    float3 rcpWeightRGB = 1.0 / (1.0 + 4.0 * wRGB);

    float3 outRGB = saturate(((b + d + f + h) * wRGB + e) * rcpWeightRGB);
    return float4(outRGB, 1.0);
}
"#;

    type D3DCompileFn = unsafe extern "system" fn(
        p_src_data: *const c_void,
        src_data_size: usize,
        p_source_name: *const u8,
        p_defines: *const c_void,
        p_include: *const c_void,
        p_entrypoint: *const u8,
        p_target: *const u8,
        flags1: u32,
        flags2: u32,
        pp_code: *mut Option<ID3DBlob>,
        pp_error_msgs: *mut Option<ID3DBlob>,
    ) -> HRESULT;

    pub(super) unsafe fn compile_hlsl(
        source: &str,
        entry: &str,
        target: &str,
    ) -> Result<Vec<u8>> {
        static COMPILER_DLLS: &[&str] = &[
            "d3dcompiler_47.dll",
            "d3dcompiler_46.dll",
            "d3dcompiler_43.dll",
        ];
        let mut proc_ptr = None;
        for dll in COMPILER_DLLS {
            let wide: Vec<u16> = dll.encode_utf16().chain(std::iter::once(0)).collect();
            if let Ok(hmod) = LoadLibraryW(PCWSTR(wide.as_ptr())) {
                if let Some(p) = GetProcAddress(hmod, PCSTR(b"D3DCompile\0".as_ptr())) {
                    proc_ptr = Some(p);
                    break;
                }
            }
        }
        let Some(raw_fn) = proc_ptr else {
            bail!("d3dcompiler_47.dll not found");
        };
        let d3d_compile: D3DCompileFn = std::mem::transmute(raw_fn);
        let entry_z = format!("{entry}\0");
        let target_z = format!("{target}\0");
        let mut code_blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;
        // D3DCOMPILE_ENABLE_STRICTNESS (1<<11) | D3DCOMPILE_OPTIMIZATION_LEVEL3 (1<<15)
        let flags1 = (1u32 << 11) | (1u32 << 15);
        let hr = d3d_compile(
            source.as_ptr() as *const c_void,
            source.len(),
            b"uulite_cas.hlsl\0".as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            entry_z.as_ptr(),
            target_z.as_ptr(),
            flags1,
            0,
            &mut code_blob,
            &mut err_blob,
        );
        if hr.is_err() {
            let msg = err_blob
                .as_ref()
                .map(|b| {
                    let s = std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    );
                    String::from_utf8_lossy(s).trim().to_string()
                })
                .unwrap_or_else(|| format!("{hr:?}"));
            bail!("HLSL compile {entry} ({target}) failed: {msg}");
        }
        let blob = code_blob.ok_or_else(|| anyhow::anyhow!("null shader blob"))?;
        let bytes = std::slice::from_raw_parts(
            blob.GetBufferPointer() as *const u8,
            blob.GetBufferSize(),
        )
        .to_vec();
        Ok(bytes)
    }

    pub(super) struct ShaderPipeline {
        pub vs: ID3D11VertexShader,
        pub ps_resample: ID3D11PixelShader,
        pub ps_cas: ID3D11PixelShader,
        pub cbuf: ID3D11Buffer,
        pub sampler: ID3D11SamplerState,
        pub rasterizer: ID3D11RasterizerState,
    }

    impl ShaderPipeline {
        pub(super) unsafe fn new(device: &ID3D11Device) -> Result<Self> {
            let vs_bc = compile_hlsl(SHADER_HLSL, "vs_main", "vs_4_0")?;
            let ps_res_bc = compile_hlsl(SHADER_HLSL, "ps_resample", "ps_4_0")?;
            let ps_cas_bc = compile_hlsl(SHADER_HLSL, "ps_cas", "ps_4_0")?;

            let mut vs_opt = None;
            device.CreateVertexShader(&vs_bc, None, Some(&mut vs_opt))?;
            let vs = vs_opt.ok_or_else(|| anyhow::anyhow!("null vs"))?;

            let mut ps_res_opt = None;
            device.CreatePixelShader(&ps_res_bc, None, Some(&mut ps_res_opt))?;
            let ps_resample = ps_res_opt.ok_or_else(|| anyhow::anyhow!("null ps_resample"))?;

            let mut ps_cas_opt = None;
            device.CreatePixelShader(&ps_cas_bc, None, Some(&mut ps_cas_opt))?;
            let ps_cas = ps_cas_opt.ok_or_else(|| anyhow::anyhow!("null ps_cas"))?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ScaleCasParams>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb_opt = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb_opt))?;
            let cbuf = cb_opt.ok_or_else(|| anyhow::anyhow!("null cbuf"))?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0, 0.0, 0.0, 1.0],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let mut samp_opt = None;
            device.CreateSamplerState(&samp_desc, Some(&mut samp_opt))?;
            let sampler = samp_opt.ok_or_else(|| anyhow::anyhow!("null sampler"))?;

            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                FrontCounterClockwise: false.into(),
                DepthBias: 0,
                DepthBiasClamp: 0.0,
                SlopeScaledDepthBias: 0.0,
                DepthClipEnable: false.into(),
                ScissorEnable: false.into(),
                MultisampleEnable: false.into(),
                AntialiasedLineEnable: false.into(),
            };
            let mut rast_opt = None;
            device.CreateRasterizerState(&rast_desc, Some(&mut rast_opt))?;
            let rasterizer = rast_opt.ok_or_else(|| anyhow::anyhow!("null rasterizer"))?;

            Ok(Self {
                vs,
                ps_resample,
                ps_cas,
                cbuf,
                sampler,
                rasterizer,
            })
        }

        pub(super) unsafe fn update_params(
            &self,
            context: &ID3D11DeviceContext,
            params: &ScaleCasParams,
        ) -> Result<()> {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&self.cbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(
                params as *const ScaleCasParams as *const u8,
                mapped.pData as *mut u8,
                std::mem::size_of::<ScaleCasParams>(),
            );
            context.Unmap(&self.cbuf, 0);
            Ok(())
        }
    }

    /// Multithread-protected D3D11 device handle shared between `D3d11Presenter`
    /// and `MfH264Decoder` for true zero-copy VRAM decode -> VRAM present.
    #[derive(Clone)]
    pub struct SharedD3d11Device {
        pub(crate) device: ID3D11Device,
        pub(crate) context: ID3D11DeviceContext,
        pub(crate) adapter_name: String,
    }
    unsafe impl Send for SharedD3d11Device {}
    unsafe impl Sync for SharedD3d11Device {}

    /// A decoded NV12 frame living directly in GPU VRAM on the presenter's `ID3D11Device`.
    #[derive(Clone)]
    pub struct DecodedGpuFrame {
        pub(crate) texture: ID3D11Texture2D,
        pub width: u32,
        pub height: u32,
    }
    unsafe impl Send for DecodedGpuFrame {}

    pub struct D3d11Presenter {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        adapter_name: String,
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        swap_chain: IDXGISwapChain1,
        allow_tearing: bool,
        win_w: u32,
        win_h: u32,
        src_w: u32,
        src_h: u32,
        src_fmt: DXGI_FORMAT,
        stretch: bool,
        top_inset: u32,
        sharpness: u8,
        zoom: f32,
        pan_x: f32,
        pan_y: f32,
        src_tex: Option<ID3D11Texture2D>,
        src_view: Option<ID3D11VideoProcessorInputView>,
        vp_enum: Option<ID3D11VideoProcessorEnumerator>,
        vp: Option<ID3D11VideoProcessor>,
        out_view: Option<ID3D11VideoProcessorOutputView>,
        // Optional two-stage GPU Lanczos-2 + AMD FidelityFX CAS pipeline (active when sharpness > 0)
        shaders: Option<ShaderPipeline>,
        pipeline_uses_cas: bool,
        rgb_tex: Option<ID3D11Texture2D>,
        rgb_srv: Option<ID3D11ShaderResourceView>,
        rgb_vp_out: Option<ID3D11VideoProcessorOutputView>,
        scaled_tex: Option<ID3D11Texture2D>,
        scaled_rtv: Option<ID3D11RenderTargetView>,
        scaled_srv: Option<ID3D11ShaderResourceView>,
        scaled_w: u32,
        scaled_h: u32,
        backbuf_rtv: Option<ID3D11RenderTargetView>,
    }

    impl D3d11Presenter {
        pub fn new(hwnd: isize, width: u32, height: u32) -> Result<Self> {
            unsafe {
                let mut dev_opt = None;
                let mut ctx_opt = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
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
                // Enable multithread protection so the background D3D11VA hardware decoder
                // can safely decode & copy directly into VRAM on this same GPU device.
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }
                let video_device: ID3D11VideoDevice = device.cast()?;
                let video_context: ID3D11VideoContext = context.cast()?;

                let dxgi_dev: IDXGIDevice = device.cast()?;
                if let Ok(dxgi_dev1) = device.cast::<IDXGIDevice1>() {
                    // Force GPU/DWM flip queue depth to 1 instead of default 3 (-16..33ms display lag).
                    let _ = dxgi_dev1.SetMaximumFrameLatency(1);
                }
                let adapter = dxgi_dev.GetAdapter()?;
                let adapter_name = adapter
                    .GetDesc()
                    .map(|d| {
                        let nul = d
                            .Description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(d.Description.len());
                        String::from_utf16_lossy(&d.Description[..nul])
                    })
                    .unwrap_or_else(|_| "D3D11 GPU".into());
                let factory: IDXGIFactory2 = adapter.GetParent()?;
                let allow_tearing = factory
                    .cast::<IDXGIFactory5>()
                    .ok()
                    .map(|f5| {
                        let mut sup: i32 = 0;
                        let ok = f5
                            .CheckFeatureSupport(
                                DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                                &mut sup as *mut i32 as *mut _,
                                std::mem::size_of::<i32>() as u32,
                            )
                            .is_ok();
                        ok && sup != 0
                    })
                    .unwrap_or(false);

                let w = width.max(2);
                let h = height.max(2);
                let sc_flags = if allow_tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                };
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: sc_flags,
                };
                let swap_chain = factory.CreateSwapChainForHwnd(
                    &device,
                    HWND(hwnd as *mut core::ffi::c_void),
                    &desc,
                    None,
                    None,
                )?;

                let shaders = match ShaderPipeline::new(&device) {
                    Ok(sp) => {
                        info!("D3d11Presenter: GPU Lanczos-2 + AMD FidelityFX CAS shader pipeline ready ({adapter_name})");
                        Some(sp)
                    }
                    Err(e) => {
                        warn!("D3d11Presenter: CAS shader pipeline unavailable ({e}), falling back to VideoProcessor");
                        None
                    }
                };

                let mut me = Self {
                    device,
                    context,
                    adapter_name,
                    video_device,
                    video_context,
                    swap_chain,
                    allow_tearing,
                    win_w: w,
                    win_h: h,
                    src_w: 0,
                    src_h: 0,
                    src_fmt: DXGI_FORMAT_NV12,
                    stretch: false,
                    top_inset: 0,
                    sharpness: SHARPNESS_STANDARD,
                    zoom: 1.0,
                    pan_x: 0.5,
                    pan_y: 0.5,
                    src_tex: None,
                    src_view: None,
                    vp_enum: None,
                    vp: None,
                    out_view: None,
                    shaders,
                    pipeline_uses_cas: false,
                    rgb_tex: None,
                    rgb_srv: None,
                    rgb_vp_out: None,
                    scaled_tex: None,
                    scaled_rtv: None,
                    scaled_srv: None,
                    scaled_w: 0,
                    scaled_h: 0,
                    backbuf_rtv: None,
                };
                // Immediately paint obsidian dark (#0D111A) so the viewer window never flashes white before frame 1.
                let _ = me.clear_dark();
                Ok(me)
            }
        }

        /// Returns a multithread-safe handle to this presenter's D3D11 GPU device so
        /// `MfH264Decoder` can decode straight into VRAM without PCIe readback.
        pub fn shared_device(&self) -> SharedD3d11Device {
            SharedD3d11Device {
                device: self.device.clone(),
                context: self.context.clone(),
                adapter_name: self.adapter_name.clone(),
            }
        }

        /// Presents a zero-copy GPU-decoded NV12 VRAM texture directly onto the swapchain
        /// (pure VRAM->VRAM copy + hardware VideoProcessorBlt, zero CPU / zero PCIe).
        pub fn present_gpu_nv12(&mut self, frame: &DecodedGpuFrame) -> Result<()> {
            let w = (frame.width & !1).max(2);
            let h = (frame.height & !1).max(2);
            unsafe {
                self.ensure_pipeline(w, h, DXGI_FORMAT_NV12)?;
                let src_tex = self.src_tex.as_ref().unwrap();
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                self.context.CopySubresourceRegion(
                    src_tex,
                    0,
                    0,
                    0,
                    0,
                    &frame.texture,
                    0,
                    Some(&src_box),
                );
                self.blt_and_present()
            }
        }

        /// Rare on-demand CPU readback (only used when the user clicks Screenshot).
        pub fn readback_gpu_frame_bgra(&self, frame: &DecodedGpuFrame) -> Result<Vec<u8>> {
            let w = (frame.width & !1).max(2);
            let h = (frame.height & !1).max(2);
            unsafe {
                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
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
                self.device
                    .CreateTexture2D(&st_desc, None, Some(&mut st_opt))?;
                let staging = st_opt.ok_or_else(|| anyhow::anyhow!("null screenshot staging"))?;
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                self.context.CopySubresourceRegion(
                    &staging,
                    0,
                    0,
                    0,
                    0,
                    &frame.texture,
                    0,
                    Some(&src_box),
                );
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let pitch = mapped.RowPitch as usize;
                let w_u = w as usize;
                let h_u = h as usize;
                let mut nv12 = vec![0u8; w_u * h_u * 3 / 2];
                let src = mapped.pData as *const u8;
                for r in 0..h_u {
                    std::ptr::copy_nonoverlapping(
                        src.add(r * pitch),
                        nv12.as_mut_ptr().add(r * w_u),
                        w_u.min(pitch),
                    );
                }
                let uv_src = src.add(h_u * pitch);
                let uv_dst = nv12.as_mut_ptr().add(w_u * h_u);
                for r in 0..(h_u / 2) {
                    std::ptr::copy_nonoverlapping(
                        uv_src.add(r * pitch),
                        uv_dst.add(r * w_u),
                        w_u.min(pitch),
                    );
                }
                self.context.Unmap(&staging, 0);
                let mut bgra = Vec::new();
                crate::mf_codec::nv12_to_bgra_strided(&nv12, w_u, h_u, w_u, &mut bgra);
                Ok(bgra)
            }
        }

        /// Clears the swapchain backbuffer to obsidian dark (`#0D111A`) and presents immediately.
        /// Used at startup, resize before frame 1, and `FrameFormat::Empty` redraws.
        pub fn clear_dark(&mut self) -> Result<()> {
            unsafe {
                let backbuf: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
                let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
                self.device
                    .CreateRenderTargetView(&backbuf, None, Some(&mut rtv_opt))?;
                if let Some(rtv) = rtv_opt {
                    let obsidian = [13.0f32 / 255.0, 17.0f32 / 255.0, 26.0f32 / 255.0, 1.0];
                    self.context.ClearRenderTargetView(&rtv, &obsidian);
                }
                let pflags = if self.allow_tearing {
                    DXGI_PRESENT_ALLOW_TEARING
                } else {
                    DXGI_PRESENT(0)
                };
                self.swap_chain.Present(0, pflags).ok()?;
                Ok(())
            }
        }

        fn clear_pipeline_views(&mut self) {
            self.out_view = None;
            self.src_view = None;
            self.src_tex = None;
            self.vp = None;
            self.vp_enum = None;
            self.rgb_vp_out = None;
            self.rgb_srv = None;
            self.rgb_tex = None;
            self.scaled_rtv = None;
            self.scaled_srv = None;
            self.scaled_tex = None;
            self.scaled_w = 0;
            self.scaled_h = 0;
            self.backbuf_rtv = None;
            self.pipeline_uses_cas = false;
        }

        fn compute_dest_viewport(&self, w: u32, h: u32) -> (i32, i32, i32, i32, u32) {
            let inset = self.top_inset.min(self.win_h.saturating_sub(1));
            let avail_h = self.win_h.saturating_sub(inset).max(1);
            let (vx, vy, vw, vh) = if self.stretch {
                (0, 0, self.win_w as i32, avail_h as i32)
            } else {
                fit_viewport(w, h, self.win_w, avail_h)
            };
            (vx, vy + inset as i32, vw.max(1), vh.max(1), inset)
        }

        pub fn set_stretch(&mut self, stretch: bool) {
            if self.stretch != stretch {
                self.stretch = stretch;
                self.clear_pipeline_views();
            }
        }

        pub fn set_top_inset(&mut self, top_inset: u32) {
            if self.top_inset != top_inset {
                self.top_inset = top_inset;
                self.clear_pipeline_views();
            }
        }

        /// Sets GPU Lanczos-2 + AMD FidelityFX CAS sharpness level (`0=Off, 1=Soft, 2=Standard, 3=Strong`).
        pub fn set_sharpness(&mut self, level: u8) {
            let clamped = level.min(3);
            if self.sharpness != clamped {
                let mode_switched = (self.sharpness == 0) != (clamped == 0);
                self.sharpness = clamped;
                if mode_switched {
                    self.clear_pipeline_views();
                }
            }
        }

        pub fn sharpness(&self) -> u8 {
            self.sharpness
        }

        /// Returns true when the GPU Lanczos-2 + AMD CAS shader pipeline is currently enabled and ready.
        pub fn cas_active(&self) -> bool {
            self.sharpness > 0 && self.shaders.is_some()
        }

        pub fn set_view_transform(&mut self, zoom: f32, pan_x: f32, pan_y: f32) {
            let z = if zoom.is_finite() { zoom.clamp(1.0, 4.0) } else { 1.0 };
            let half = 0.5 / z;
            let px = if pan_x.is_finite() { pan_x.clamp(half, 1.0 - half) } else { 0.5 };
            let py = if pan_y.is_finite() { pan_y.clamp(half, 1.0 - half) } else { 0.5 };
            if (self.zoom - z).abs() < 1e-4
                && (self.pan_x - px).abs() < 1e-4
                && (self.pan_y - py).abs() < 1e-4
            {
                return;
            }
            self.zoom = z;
            self.pan_x = px;
            self.pan_y = py;
            // In direct VideoProcessor fallback mode, update source crop rect immediately.
            // In CAS shader mode, the constant buffer reads current zoom/pan every frame.
            if !self.pipeline_uses_cas {
                if let Some(ref vp) = self.vp {
                    if self.src_w >= 2 && self.src_h >= 2 {
                        let (l, t, r, b) = compute_zoom_source_rect(
                            self.src_w,
                            self.src_h,
                            self.zoom,
                            self.pan_x,
                            self.pan_y,
                        );
                        let src_rect = RECT {
                            left: l,
                            top: t,
                            right: r,
                            bottom: b,
                        };
                        unsafe {
                            self.video_context
                                .VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&src_rect));
                        }
                    }
                }
            }
        }

        pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
            let w = width.max(2);
            let h = height.max(2);
            if self.win_w == w && self.win_h == h {
                return Ok(());
            }
            unsafe {
                self.clear_pipeline_views();
                self.context.ClearState();
                self.context.Flush();
                let sc_flags = if self.allow_tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
                } else {
                    DXGI_SWAP_CHAIN_FLAG(0)
                };
                self.swap_chain
                    .ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, sc_flags)?;
                self.win_w = w;
                self.win_h = h;
                if self.src_w == 0 {
                    let _ = self.clear_dark();
                }
                Ok(())
            }
        }

        unsafe fn create_vp_and_input(
            &self,
            in_w: u32,
            in_h: u32,
            out_w: u32,
            out_h: u32,
            fmt: DXGI_FORMAT,
            prefer_quality: bool,
        ) -> Result<(
            ID3D11VideoProcessorEnumerator,
            ID3D11VideoProcessor,
            ID3D11Texture2D,
            ID3D11VideoProcessorInputView,
        )> {
            let usages = if prefer_quality {
                [
                    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
                    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                ]
            } else {
                [
                    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
                ]
            };
            let mut vp_enum_opt = None;
            for usage in usages {
                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 144,
                        Denominator: 1,
                    },
                    InputWidth: in_w,
                    InputHeight: in_h,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 144,
                        Denominator: 1,
                    },
                    OutputWidth: out_w,
                    OutputHeight: out_h,
                    Usage: usage,
                };
                if let Ok(e) = self.video_device.CreateVideoProcessorEnumerator(&content_desc) {
                    vp_enum_opt = Some(e);
                    break;
                }
            }
            let vp_enum =
                vp_enum_opt.ok_or_else(|| anyhow::anyhow!("CreateVideoProcessorEnumerator failed"))?;
            let vp = self.video_device.CreateVideoProcessor(&vp_enum, 0)?;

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
            // Probe BindFlags for universal Intel/AMD/NVIDIA NV12 & BGRA VideoProcessor input compatibility.
            let bind_candidates = [
                0u32,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
                D3D11_BIND_DECODER.0 as u32,
            ];
            let mut src_pair: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)> = None;
            for bf in bind_candidates {
                let tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: in_w,
                    Height: in_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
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
                if self
                    .device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
                    .is_err()
                {
                    continue;
                }
                let Some(tex) = tex_opt else { continue };
                let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
                if self
                    .video_device
                    .CreateVideoProcessorInputView(
                        &tex,
                        &vp_enum,
                        &in_view_desc,
                        Some(&mut in_view_opt),
                    )
                    .is_ok()
                {
                    if let Some(view) = in_view_opt {
                        src_pair = Some((tex, view));
                        break;
                    }
                }
            }
            let Some((src_tex, src_view)) = src_pair else {
                bail!("failed to allocate VideoProcessor input texture ({in_w}x{in_h})");
            };
            Ok((vp_enum, vp, src_tex, src_view))
        }

        unsafe fn configure_nv12_colorspace(&self, vp: &ID3D11VideoProcessor) {
            // BT.601 limited range (16..235) input -> full-range (0..255) RGB output (matches all GPU & CPU encoders).
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: 1 << 4, // YCbCr_Matrix = 0 (BT.601), Nominal_Range = 1 (16..235)
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: 2 << 4, // RGB_Range = 0 (full), Nominal_Range = 2 (0..255)
            };
            self.video_context
                .VideoProcessorSetStreamColorSpace(vp, 0, &in_cs);
            self.video_context
                .VideoProcessorSetOutputColorSpace(vp, &out_cs);
        }

        unsafe fn setup_cas_pipeline(
            &mut self,
            w: u32,
            h: u32,
            fmt: DXGI_FORMAT,
            vw: u32,
            vh: u32,
        ) -> Result<()> {
            // Stage 0 RGB intermediate texture (exact native source size w x h).
            let rgb_bind = if fmt == DXGI_FORMAT_NV12 {
                (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32
            } else {
                D3D11_BIND_SHADER_RESOURCE.0 as u32
            };
            let rgb_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: rgb_bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut rgb_opt = None;
            self.device
                .CreateTexture2D(&rgb_desc, None, Some(&mut rgb_opt))?;
            let rgb_tex = rgb_opt.ok_or_else(|| anyhow::anyhow!("null rgb_tex"))?;
            let mut rgb_srv_opt = None;
            self.device
                .CreateShaderResourceView(&rgb_tex, None, Some(&mut rgb_srv_opt))?;
            let rgb_srv = rgb_srv_opt.ok_or_else(|| anyhow::anyhow!("null rgb_srv"))?;

            let mut vp_enum_out = None;
            let mut vp_out = None;
            let mut src_tex_out = None;
            let mut src_view_out = None;
            let mut rgb_vp_out_opt = None;

            if fmt == DXGI_FORMAT_NV12 {
                // 1:1 native-resolution NV12 -> BGRA hardware color conversion (PLAYBACK_NORMAL +
                // auto-processing disabled avoids Intel UHD driver filters adding ~15-20ms lag and
                // tint shifts while keeping exact BT.601 color conversion).
                let (vp_enum, vp, src_tex, src_view) =
                    self.create_vp_and_input(w, h, w, h, DXGI_FORMAT_NV12, false)?;
                self.video_context
                    .VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut vpov = None;
                self.video_device.CreateVideoProcessorOutputView(
                    &rgb_tex,
                    &vp_enum,
                    &out_view_desc,
                    Some(&mut vpov),
                )?;
                let rgb_vp_out = vpov.ok_or_else(|| anyhow::anyhow!("null rgb_vp_out"))?;
                let full_rect = RECT {
                    left: 0,
                    top: 0,
                    right: w as i32,
                    bottom: h as i32,
                };
                self.video_context
                    .VideoProcessorSetOutputTargetRect(&vp, true, Some(&full_rect));
                self.video_context
                    .VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&full_rect));
                self.video_context
                    .VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&full_rect));
                self.configure_nv12_colorspace(&vp);
                vp_enum_out = Some(vp_enum);
                vp_out = Some(vp);
                src_tex_out = Some(src_tex);
                src_view_out = Some(src_view);
                rgb_vp_out_opt = Some(rgb_vp_out);
            }

            // Stage 1 scaled output texture (exact destination viewport size vw x vh) feeding Stage 2 CAS.
            let scaled_desc = D3D11_TEXTURE2D_DESC {
                Width: vw.max(1),
                Height: vh.max(1),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut scaled_opt = None;
            self.device
                .CreateTexture2D(&scaled_desc, None, Some(&mut scaled_opt))?;
            let scaled_tex = scaled_opt.ok_or_else(|| anyhow::anyhow!("null scaled_tex"))?;
            let mut scaled_rtv_opt = None;
            self.device
                .CreateRenderTargetView(&scaled_tex, None, Some(&mut scaled_rtv_opt))?;
            let scaled_rtv = scaled_rtv_opt.ok_or_else(|| anyhow::anyhow!("null scaled_rtv"))?;
            let mut scaled_srv_opt = None;
            self.device
                .CreateShaderResourceView(&scaled_tex, None, Some(&mut scaled_srv_opt))?;
            let scaled_srv = scaled_srv_opt.ok_or_else(|| anyhow::anyhow!("null scaled_srv"))?;

            // Stage 2 backbuffer render target view.
            let backbuf: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let mut bb_rtv_opt = None;
            self.device
                .CreateRenderTargetView(&backbuf, None, Some(&mut bb_rtv_opt))?;
            let backbuf_rtv = bb_rtv_opt.ok_or_else(|| anyhow::anyhow!("null backbuf_rtv"))?;

            self.src_w = w;
            self.src_h = h;
            self.src_fmt = fmt;
            self.vp_enum = vp_enum_out;
            self.vp = vp_out;
            self.src_tex = src_tex_out;
            self.src_view = src_view_out;
            self.rgb_tex = Some(rgb_tex);
            self.rgb_srv = Some(rgb_srv);
            self.rgb_vp_out = rgb_vp_out_opt;
            self.scaled_tex = Some(scaled_tex);
            self.scaled_rtv = Some(scaled_rtv);
            self.scaled_srv = Some(scaled_srv);
            self.scaled_w = vw.max(1);
            self.scaled_h = vh.max(1);
            self.backbuf_rtv = Some(backbuf_rtv);
            self.pipeline_uses_cas = true;
            Ok(())
        }

        unsafe fn ensure_pipeline(&mut self, w: u32, h: u32, fmt: DXGI_FORMAT) -> Result<()> {
            let want_cas = self.sharpness > 0 && self.shaders.is_some();
            let (vx, vy, vw, vh, _) = self.compute_dest_viewport(w, h);
            let vw_u = vw as u32;
            let vh_u = vh as u32;

            if self.src_w == w && self.src_h == h && self.src_fmt == fmt {
                if want_cas && self.pipeline_uses_cas {
                    let ready = self.rgb_tex.is_some()
                        && self.rgb_srv.is_some()
                        && self.scaled_rtv.is_some()
                        && self.scaled_srv.is_some()
                        && self.backbuf_rtv.is_some()
                        && self.scaled_w == vw_u
                        && self.scaled_h == vh_u
                        && (fmt == DXGI_FORMAT_B8G8R8A8_UNORM
                            || (self.vp.is_some()
                                && self.src_tex.is_some()
                                && self.src_view.is_some()
                                && self.rgb_vp_out.is_some()));
                    if ready {
                        return Ok(());
                    }
                } else if !want_cas && !self.pipeline_uses_cas {
                    let ready = self.vp.is_some()
                        && self.out_view.is_some()
                        && self.src_tex.is_some()
                        && self.src_view.is_some();
                    if ready {
                        return Ok(());
                    }
                }
            }

            self.clear_pipeline_views();

            if want_cas {
                match self.setup_cas_pipeline(w, h, fmt, vw_u, vh_u) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        warn!(
                            "D3d11Presenter: CAS pipeline setup failed ({e}), falling back to direct VideoProcessor"
                        );
                        self.clear_pipeline_views();
                        self.shaders = None;
                    }
                }
            }

            // Direct VideoProcessor path (when sharpness == 0 or shader fallback).
            let (vp_enum, vp, src_tex, src_view) =
                self.create_vp_and_input(w, h, self.win_w, self.win_h, fmt, false)?;

            let backbuf: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            self.video_device.CreateVideoProcessorOutputView(
                &backbuf,
                &vp_enum,
                &out_view_desc,
                Some(&mut out_view_opt),
            )?;
            let out_view = out_view_opt.ok_or_else(|| anyhow::anyhow!("null out_view"))?;

            let (sl, st, sr, sb) =
                compute_zoom_source_rect(w, h, self.zoom, self.pan_x, self.pan_y);
            let src_rect = RECT {
                left: sl,
                top: st,
                right: sr,
                bottom: sb,
            };
            let dst_rect = RECT {
                left: vx,
                top: vy,
                right: vx + vw,
                bottom: vy + vh,
            };
            let target_rect = RECT {
                left: 0,
                top: 0,
                right: self.win_w as i32,
                bottom: self.win_h as i32,
            };
            let bg = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            self.video_context
                .VideoProcessorSetOutputBackgroundColor(&vp, false, &bg);
            self.video_context
                .VideoProcessorSetOutputTargetRect(&vp, true, Some(&target_rect));
            self.video_context
                .VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            if fmt == DXGI_FORMAT_NV12 {
                self.configure_nv12_colorspace(&vp);
            }

            self.src_w = w;
            self.src_h = h;
            self.src_fmt = fmt;
            self.src_tex = Some(src_tex);
            self.src_view = Some(src_view);
            self.vp_enum = Some(vp_enum);
            self.vp = Some(vp);
            self.out_view = Some(out_view);
            self.pipeline_uses_cas = false;
            Ok(())
        }

        pub fn present_nv12(
            &mut self,
            nv12: &[u8],
            width: u32,
            height: u32,
            stride: usize,
        ) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            let stride = stride.max(w as usize);
            if nv12.len() < stride * (h as usize) * 3 / 2 {
                bail!("short NV12 buffer");
            }
            // Convert planar NV12 -> BGRA rather than calling UpdateSubresource on DXGI_FORMAT_NV12,
            // which is unsupported/broken on several WDDM drivers and can corrupt chroma (UV plane).
            let mut bgra = Vec::new();
            crate::mf_codec::nv12_to_bgra_strided(nv12, w as usize, h as usize, stride, &mut bgra);
            self.present_bgra(&bgra, w, h)
        }

        pub fn present_bgra(&mut self, bgra: &[u8], width: u32, height: u32) -> Result<()> {
            let w = width.max(2);
            let h = height.max(2);
            if bgra.len() < (w as usize) * (h as usize) * 4 {
                bail!("short BGRA buffer");
            }
            unsafe {
                self.ensure_pipeline(w, h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                let dst_tex = if self.pipeline_uses_cas {
                    self.rgb_tex.as_ref().unwrap()
                } else {
                    self.src_tex.as_ref().unwrap()
                };
                self.context.UpdateSubresource(
                    dst_tex,
                    0,
                    None,
                    bgra.as_ptr() as *const _,
                    w * 4,
                    0,
                );
                self.blt_and_present()
            }
        }

        unsafe fn blt_and_present(&mut self) -> Result<()> {
            if self.pipeline_uses_cas {
                // Stage 0 (NV12 only): 1:1 hardware color conversion NV12 -> BGRA into rgb_tex.
                if self.src_fmt == DXGI_FORMAT_NV12 {
                    let rgb_vp_out = self
                        .rgb_vp_out
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("null rgb_vp_out"))?;
                    let mut stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                        Enable: true.into(),
                        OutputIndex: 0,
                        InputFrameOrField: 0,
                        PastFrames: 0,
                        FutureFrames: 0,
                        ppPastSurfaces: std::ptr::null_mut(),
                        pInputSurface: ManuallyDrop::new(self.src_view.clone()),
                        ppFutureSurfaces: std::ptr::null_mut(),
                        ppPastSurfacesRight: std::ptr::null_mut(),
                        pInputSurfaceRight: ManuallyDrop::new(None),
                        ppFutureSurfacesRight: std::ptr::null_mut(),
                    }];
                    let blt_res = self.video_context.VideoProcessorBlt(
                        self.vp.as_ref().unwrap(),
                        rgb_vp_out,
                        0,
                        &stream,
                    );
                    let _ = ManuallyDrop::take(&mut stream[0].pInputSurface);
                    blt_res?;
                }

                let shaders = self
                    .shaders
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("null shaders"))?;
                let rgb_srv = self
                    .rgb_srv
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("null rgb_srv"))?;
                let scaled_rtv = self
                    .scaled_rtv
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("null scaled_rtv"))?;
                let scaled_srv = self
                    .scaled_srv
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("null scaled_srv"))?;
                let backbuf_rtv = self
                    .backbuf_rtv
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("null backbuf_rtv"))?;

                let (sl, st, sr, sb) =
                    compute_zoom_source_rect(self.src_w, self.src_h, self.zoom, self.pan_x, self.pan_y);
                let src_rect_w = (sr - sl).max(1) as u32;
                let src_rect_h = (sb - st).max(1) as u32;
                let (vx, vy, vw, vh, inset) = self.compute_dest_viewport(self.src_w, self.src_h);
                let cas_strength = effective_cas_strength(
                    self.sharpness,
                    src_rect_w,
                    src_rect_h,
                    vw as u32,
                    vh as u32,
                );

                let params = ScaleCasParams {
                    src_left: sl as f32,
                    src_top: st as f32,
                    src_rect_w: src_rect_w as f32,
                    src_rect_h: src_rect_h as f32,
                    src_w: self.src_w as f32,
                    src_h: self.src_h as f32,
                    dst_w: vw as f32,
                    dst_h: vh as f32,
                    dst_origin_x: vx as f32,
                    dst_origin_y: vy as f32,
                    cas_strength,
                    antiring: 0.78,
                };
                shaders.update_params(&self.context, &params)?;

                // Common pipeline state
                self.context.IASetInputLayout(None);
                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.context.VSSetShader(&shaders.vs, None);
                self.context.RSSetState(&shaders.rasterizer);
                self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
                self.context.OMSetDepthStencilState(None, 0);
                self.context
                    .PSSetConstantBuffers(0, Some(&[Some(shaders.cbuf.clone())]));
                self.context
                    .PSSetSamplers(0, Some(&[Some(shaders.sampler.clone())]));

                // Stage 1: Lanczos-2 (+ anti-ringing) resample rgb_tex -> scaled_tex (vw x vh).
                self.context.PSSetShaderResources(0, Some(&[None]));
                self.context
                    .OMSetRenderTargets(Some(&[Some(scaled_rtv.clone())]), None);
                let vp1 = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: vw as f32,
                    Height: vh as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                self.context.RSSetViewports(Some(&[vp1]));
                self.context.PSSetShader(&shaders.ps_resample, None);
                self.context
                    .PSSetShaderResources(0, Some(&[Some(rgb_srv.clone())]));
                self.context.Draw(3, 0);

                // Stage 2: AMD FidelityFX CAS scaled_tex -> SwapChain Backbuffer (vx, vy, vw, vh).
                // Bind backbuf RTV BEFORE binding scaled_srv so D3D11 never sees RTV+SRV hazard.
                self.context.PSSetShaderResources(0, Some(&[None]));
                if vx > 0
                    || vy > 0
                    || inset > 0
                    || (vw as u32) < self.win_w
                    || (vh as u32) < self.win_h
                {
                    let black = [0.0f32, 0.0, 0.0, 1.0];
                    self.context.ClearRenderTargetView(backbuf_rtv, &black);
                }
                self.context
                    .OMSetRenderTargets(Some(&[Some(backbuf_rtv.clone())]), None);
                let vp2 = D3D11_VIEWPORT {
                    TopLeftX: vx as f32,
                    TopLeftY: vy as f32,
                    Width: vw as f32,
                    Height: vh as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                self.context.RSSetViewports(Some(&[vp2]));
                self.context.PSSetShader(&shaders.ps_cas, None);
                self.context
                    .PSSetShaderResources(0, Some(&[Some(scaled_srv.clone())]));
                self.context.Draw(3, 0);

                // Unbind SRV & RTV cleanly before next frame's VideoProcessorBlt.
                self.context.PSSetShaderResources(0, Some(&[None]));
                self.context.OMSetRenderTargets(Some(&[None]), None);
            } else {
                // Direct VideoProcessor fallback path (sharpness == 0 or shader unavailable).
                let out_view = self
                    .out_view
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("null backbuf view"))?;

                let mut stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: std::ptr::null_mut(),
                    pInputSurface: ManuallyDrop::new(self.src_view.clone()),
                    ppFutureSurfaces: std::ptr::null_mut(),
                    ppPastSurfacesRight: std::ptr::null_mut(),
                    pInputSurfaceRight: ManuallyDrop::new(None),
                    ppFutureSurfacesRight: std::ptr::null_mut(),
                }];
                let blt_res = self.video_context.VideoProcessorBlt(
                    self.vp.as_ref().unwrap(),
                    out_view,
                    0,
                    &stream,
                );
                let _ = ManuallyDrop::take(&mut stream[0].pInputSurface);
                blt_res?;
            }

            let pflags = if self.allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            self.swap_chain.Present(0, pflags).ok()?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_zoom_source_rect, effective_cas_strength, fit_viewport, SHARPNESS_OFF,
        SHARPNESS_SOFT, SHARPNESS_STANDARD, SHARPNESS_STRONG,
    };

    #[test]
    fn test_fit_viewport_aspect_preservation() {
        assert_eq!(fit_viewport(2560, 1440, 1280, 720), (0, 0, 1280, 720));
        // 16:9 inside square -> letterbox top/bottom
        assert_eq!(fit_viewport(1920, 1080, 1000, 1000), (0, 218, 1000, 563));
        // 9:16 inside square -> pillarbox left/right
        assert_eq!(fit_viewport(1080, 1920, 1000, 1000), (218, 0, 563, 1000));
        // Zero source falls back to full target
        assert_eq!(fit_viewport(0, 0, 800, 600), (0, 0, 800, 600));

        assert_eq!(compute_zoom_source_rect(2560, 1440, 1.0, 0.5, 0.5), (0, 0, 2560, 1440));
        assert_eq!(compute_zoom_source_rect(2560, 1440, 2.0, 0.5, 0.5), (640, 360, 1920, 1080));
        assert_eq!(compute_zoom_source_rect(2560, 1440, 2.0, 0.0, 0.0), (0, 0, 1280, 720));
        assert_eq!(compute_zoom_source_rect(2560, 1440, 2.0, 1.0, 1.0), (1280, 720, 2560, 1440));
    }

    #[test]
    fn test_effective_cas_strength_bounds() {
        // Off is strictly 0.0 everywhere
        assert_eq!(effective_cas_strength(SHARPNESS_OFF, 2560, 1440, 1920, 1080), 0.0);
        assert_eq!(effective_cas_strength(SHARPNESS_OFF, 1920, 1080, 1920, 1080), 0.0);

        // Cross-resolution (2K->1K and 1K->2K) gets monotonically increasing strength > 1:1
        let s1_cross = effective_cas_strength(SHARPNESS_SOFT, 2560, 1440, 1920, 1080);
        let s2_cross = effective_cas_strength(SHARPNESS_STANDARD, 2560, 1440, 1920, 1080);
        let s3_cross = effective_cas_strength(SHARPNESS_STRONG, 1920, 1080, 2560, 1440);
        assert!(s1_cross > 0.3 && s1_cross < s2_cross && s2_cross < s3_cross && s3_cross <= 1.0);

        // 1:1 native fullscreen dials back gently while staying monotonically increasing
        let s1_1to1 = effective_cas_strength(SHARPNESS_SOFT, 1920, 1080, 1920, 1080);
        let s2_1to1 = effective_cas_strength(SHARPNESS_STANDARD, 1920, 1080, 1920, 1080);
        let s3_1to1 = effective_cas_strength(SHARPNESS_STRONG, 2560, 1440, 2560, 1440);
        assert!(s1_1to1 > 0.0 && s1_1to1 < s2_1to1 && s2_1to1 < s3_1to1);
        assert!(s2_1to1 < s2_cross);
    }

    #[cfg(windows)]
    #[test]
    fn test_d3d11_lanczos_cas_shader_compile_and_gpu_smoke() {
        use super::win_present::{compile_hlsl, ScaleCasParams, ShaderPipeline, SHADER_HLSL};
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
            D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };

        unsafe {
            // 1. Verify HLSL compiles cleanly for Shader Model 4.0 (all D3D10/11 GPUs).
            let vs = compile_hlsl(SHADER_HLSL, "vs_main", "vs_4_0").expect("vs_main compile");
            let ps_r =
                compile_hlsl(SHADER_HLSL, "ps_resample", "ps_4_0").expect("ps_resample compile");
            let ps_c = compile_hlsl(SHADER_HLSL, "ps_cas", "ps_4_0").expect("ps_cas compile");
            assert!(!vs.is_empty() && !ps_r.is_empty() && !ps_c.is_empty());

            // 2. Create headless D3D11 device (hardware or WARP) and execute real 1K->2K & 2K->1K passes.
            let mut dev_opt = None;
            let mut ctx_opt = None;
            let res = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                Some(&mut ctx_opt),
            )
            .or_else(|_| {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev_opt),
                    None,
                    Some(&mut ctx_opt),
                )
            });
            let Ok(()) = res else {
                return;
            };
            let device = dev_opt.unwrap();
            let ctx = ctx_opt.unwrap();
            let sp = ShaderPipeline::new(&device).expect("ShaderPipeline::new");

            // Test both 1K->2K (96x54 -> 128x72, exact 1.333x) and 2K->1K (128x72 -> 96x54, exact 0.75x).
            for &(sw, sh, dw, dh) in &[(96u32, 54u32, 128u32, 72u32), (128, 72, 96, 54)] {
                // High-contrast vertical stripe + flat gray test pattern (simulates text + UI).
                let mut src_px = vec![0u8; (sw * sh * 4) as usize];
                for y in 0..sh {
                    for x in 0..sw {
                        let i = ((y * sw + x) * 4) as usize;
                        let v: u8 = if x < sw / 2 {
                            if (x % 4) < 2 { 235 } else { 24 }
                        } else {
                            128
                        };
                        src_px[i] = v;
                        src_px[i + 1] = v;
                        src_px[i + 2] = v;
                        src_px[i + 3] = 255;
                    }
                }
                let src_desc = D3D11_TEXTURE2D_DESC {
                    Width: sw,
                    Height: sh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: src_px.as_ptr() as *const _,
                    SysMemPitch: sw * 4,
                    SysMemSlicePitch: 0,
                };
                let mut src_tex_opt = None;
                device.CreateTexture2D(&src_desc, Some(&init), Some(&mut src_tex_opt)).unwrap();
                let src_tex = src_tex_opt.unwrap();
                let mut src_srv_opt = None;
                device.CreateShaderResourceView(&src_tex, None, Some(&mut src_srv_opt)).unwrap();
                let src_srv = src_srv_opt.unwrap();

                let rt_desc = D3D11_TEXTURE2D_DESC {
                    Width: dw,
                    Height: dh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut scaled_opt = None;
                let mut out_opt = None;
                device.CreateTexture2D(&rt_desc, None, Some(&mut scaled_opt)).unwrap();
                device.CreateTexture2D(&rt_desc, None, Some(&mut out_opt)).unwrap();
                let scaled_tex = scaled_opt.unwrap();
                let out_tex = out_opt.unwrap();

                let mut scaled_rtv_opt = None;
                let mut scaled_srv_opt = None;
                let mut out_rtv_opt = None;
                device.CreateRenderTargetView(&scaled_tex, None, Some(&mut scaled_rtv_opt)).unwrap();
                device.CreateShaderResourceView(&scaled_tex, None, Some(&mut scaled_srv_opt)).unwrap();
                device.CreateRenderTargetView(&out_tex, None, Some(&mut out_rtv_opt)).unwrap();
                let scaled_rtv = scaled_rtv_opt.unwrap();
                let scaled_srv = scaled_srv_opt.unwrap();
                let out_rtv = out_rtv_opt.unwrap();

                let params = ScaleCasParams {
                    src_left: 0.0,
                    src_top: 0.0,
                    src_rect_w: sw as f32,
                    src_rect_h: sh as f32,
                    src_w: sw as f32,
                    src_h: sh as f32,
                    dst_w: dw as f32,
                    dst_h: dh as f32,
                    dst_origin_x: 0.0,
                    dst_origin_y: 0.0,
                    cas_strength: effective_cas_strength(SHARPNESS_STANDARD, sw, sh, dw, dh),
                    antiring: 0.78,
                };
                sp.update_params(&ctx, &params).unwrap();

                let vp = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: dw as f32,
                    Height: dh as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                ctx.IASetInputLayout(None);
                ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.VSSetShader(&sp.vs, None);
                ctx.RSSetState(&sp.rasterizer);
                ctx.RSSetViewports(Some(&[vp]));
                ctx.PSSetConstantBuffers(0, Some(&[Some(sp.cbuf.clone())]));
                ctx.PSSetSamplers(0, Some(&[Some(sp.sampler.clone())]));

                // Pass 1: Lanczos-2 resample
                ctx.OMSetRenderTargets(Some(&[Some(scaled_rtv.clone())]), None);
                ctx.PSSetShader(&sp.ps_resample, None);
                ctx.PSSetShaderResources(0, Some(&[Some(src_srv.clone())]));
                ctx.Draw(3, 0);

                // Pass 2: AMD CAS
                ctx.PSSetShaderResources(0, Some(&[None]));
                ctx.OMSetRenderTargets(Some(&[Some(out_rtv.clone())]), None);
                ctx.PSSetShader(&sp.ps_cas, None);
                ctx.PSSetShaderResources(0, Some(&[Some(scaled_srv.clone())]));
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(0, Some(&[None]));
                ctx.OMSetRenderTargets(Some(&[None]), None);

                // Read back output to verify crisp stripes + exact flat gray preservation.
                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: dw,
                    Height: dh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut st_opt: Option<ID3D11Texture2D> = None;
                device.CreateTexture2D(&st_desc, None, Some(&mut st_opt)).unwrap();
                let staging = st_opt.unwrap();
                ctx.CopyResource(&staging, &out_tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
                let ptr = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                let mid_y = (dh / 2) as usize;
                let row = std::slice::from_raw_parts(ptr.add(mid_y * pitch), (dw * 4) as usize);

                // Flat gray region on right half must preserve brightness 128 (+/- 2).
                let flat_x = ((dw * 3) / 4) as usize;
                let flat_val = row[flat_x * 4];
                assert!(
                    (flat_val as i32 - 128).abs() <= 2,
                    "flat gray drifted on {sw}x{sh}->{dw}x{dh}: got {flat_val}"
                );
                // High-contrast stripe region on left half must retain strong peak-to-peak contrast.
                let mut min_v = 255u8;
                let mut max_v = 0u8;
                for x in 4..((dw / 2) as usize - 4) {
                    let v = row[x * 4];
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
                ctx.Unmap(&staging, 0);
                assert!(
                    max_v.saturating_sub(min_v) >= 160,
                    "stripe contrast too weak on {sw}x{sh}->{dw}x{dh}: min={min_v} max={max_v}"
                );
            }
        }
    }
}
