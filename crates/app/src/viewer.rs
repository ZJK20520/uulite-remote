use std::collections::HashSet;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{DeviceEvent, ElementState, Event, MouseButton, MouseScrollDelta, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::keyboard::KeyCode;
use tao::window::{CursorIcon, Fullscreen, Window, WindowBuilder};
use tokio::sync::mpsc;
use tracing::{info, warn};
use uu_media::audio::WasapiPlayer;
use uu_media::clipboard;
use uu_media::codec::create_decoder;
use uu_media::d3d11_present::{fit_viewport, D3d11Presenter, DecodedGpuFrame, SharedD3d11Device};
use uu_media::gamepad;
use uu_media::input;
use uu_media::mf_codec::{DecodedVideoFrame, MfH264Decoder};
use uu_proto::{
    read_frame, write_frame, write_frame_bulk_paced, ControlMsg, DisplayInfo, EncoderBackend,
    FileEntry, HostTelemetry, VideoCodec, VideoFrame, CURSOR_APPSTARTING, CURSOR_ARROW,
    CURSOR_CROSS, CURSOR_HAND, CURSOR_HIDDEN, CURSOR_IBEAM, CURSOR_NO, CURSOR_SIZEALL,
    CURSOR_SIZENESW, CURSOR_SIZENS, CURSOR_SIZENWSE, CURSOR_SIZEWE, CURSOR_WAIT,
};
use wry::{WebContext, WebView, WebViewBuilder};

const RTT_UNMEASURED: u64 = u64::MAX;
const VIEWER_HUD_HTML: &str = include_str!("viewer_hud.html");
const VIEWER_STATS_HTML: &str = include_str!("viewer_stats.html");
const VIEWER_WATCH_HTML: &str = include_str!("viewer_watch.html");
const CHROME_BAR_H: f64 = 36.0;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const FIRST_FRAME_TIMEOUT_TAG: &str = "[FIRST_FRAME_TIMEOUT]";
const CHROME_VIEW_BANNER_H: f64 = 110.0;
const CHROME_ALERT_H: f64 = 320.0;
const CHROME_MENU_H: f64 = 566.0;
const CHROME_FS_TRIGGER_H: f64 = 8.0;
const STATS_COMPACT_W: f64 = 122.0;
const STATS_COMPACT_H: f64 = 112.0;
const STATS_PRO_W: f64 = 298.0;
const STATS_PRO_H: f64 = 296.0;

#[derive(Debug, Clone, Copy)]
struct HudLayout {
    fullscreen: bool,
    fs_hidden: bool,
    menu_open: bool,
    files_open: bool,
    view_only: bool,
    toast_open: bool,
    connection_open: bool,
    alert_open: bool,
}

impl HudLayout {
    fn logical_height(self) -> f64 {
        if self.menu_open || self.files_open {
            CHROME_MENU_H
        } else if self.alert_open {
            CHROME_ALERT_H
        } else if self.connection_open {
            // Reconnecting / waiting for video needs an accessible cancel button even
            // when the full-screen toolbar is normally collapsed to only eight pixels.
            CHROME_VIEW_BANNER_H
        } else if self.fullscreen && self.fs_hidden {
            CHROME_FS_TRIGGER_H
        } else if self.toast_open {
            CHROME_VIEW_BANNER_H
        } else {
            CHROME_BAR_H
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HudStatePush<'a> {
    host: &'a str,
    codec: &'a str,
    codec_pref: &'a str,
    lossless_available: bool,
    stats: HudStats,
    stretch: bool,
    view_only: bool,
    fullscreen: bool,
    always_on_top: bool,
    stats_mode: u8,
    menu_open: bool,
    files_open: bool,
    fs_hidden: bool,
    privacy: bool,
    opacity: u8,
    target_fps: u32,
    target_kbps: u32,
    quality_mode: u8,
    sharpness: u8,
    audio_on: bool,
    audio_vol: u32,
    compat_gdi: bool,
    fps_mouse: bool,
    mouse_gain: crate::remote_mouse::Gain,
    grab_keys: bool,
    gamepad_on: bool,
}

#[derive(Deserialize)]
struct HudIpcMsg {
    action: String,
    #[serde(default)]
    arg: String,
}

#[derive(Debug, Clone, Copy)]
struct HudStats {
    w: u32,
    h: u32,
    fps: u32,
    kbps: u64,
    rtt: i64,
    jitter: f32,
    age_ms: u64,
    dec_ms: f32,
    pres_ms: f32,
    gap_ms: [u32; 2],
    local_drops: u32,
    decode_wait_ms: u64,
    elapsed: u64,
    d3d: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SessionDiagSample {
    elapsed_s: u64,
    peer_capture_ms: Option<f32>,
    peer_encode_ms: Option<f32>,
    peer_capture_fps: Option<f32>,
    peer_target_kbps: Option<u32>,
    local_rtt_ms: Option<i64>,
    local_jitter_ms: Option<f32>,
    local_decode_ms: Option<f32>,
    local_render_ms: Option<f32>,
    local_fps: u32,
    local_drops: u32,
}

fn session_diag_sample(st: HudStats, tel: Option<&HostTelemetry>) -> SessionDiagSample {
    let metric = |v: f32| (v.is_finite() && v >= 0.0).then_some(v);
    SessionDiagSample {
        elapsed_s: st.elapsed,
        peer_capture_ms: tel.and_then(|t| metric(t.acq_ms + t.copy_ms + t.map_ms)),
        peer_encode_ms: tel.and_then(|t| metric(t.enc_ms)),
        peer_capture_fps: tel.and_then(|t| metric(t.capture_fps)),
        peer_target_kbps: tel.and_then(|t| (t.target_kbps > 0).then_some(t.target_kbps)),
        local_rtt_ms: (st.rtt >= 0).then_some(st.rtt),
        local_jitter_ms: (st.rtt >= 0).then(|| metric(st.jitter)).flatten(),
        local_decode_ms: (st.fps > 0).then(|| metric(st.dec_ms)).flatten(),
        local_render_ms: (st.fps > 0).then(|| metric(st.pres_ms)).flatten(),
        local_fps: st.fps,
        local_drops: st.local_drops,
    }
}

#[cfg(test)]
#[test]
fn session_diagnostics_uses_only_finite_current_samples() {
    let local = HudStats {
        w: 0, h: 0, fps: 0, kbps: 0, rtt: -1, jitter: 0.0,
        age_ms: 0, dec_ms: 0.0, pres_ms: 0.0, gap_ms: [0; 2],
        local_drops: 0, decode_wait_ms: 0, elapsed: 9, d3d: false,
    };
    let missing = session_diag_sample(local, None);
    assert_eq!(missing.peer_encode_ms, None);
    assert_eq!(missing.local_rtt_ms, None);
    let peer = HostTelemetry { enc_ms: f32::NAN, capture_fps: 52.0, ..Default::default() };
    let sample = session_diag_sample(local, Some(&peer));
    assert_eq!(sample.peer_encode_ms, None);
    assert_eq!(sample.peer_capture_fps, Some(52.0));
    let json = serde_json::to_value(sample).unwrap();
    assert_eq!(json.as_object().unwrap().len(), 11);
    assert!(!json.to_string().contains("address"));
}

fn save_session_diag(samples: &std::collections::VecDeque<SessionDiagSample>) -> anyhow::Result<()> {
    use std::io::Write;
    let base = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| anyhow::anyhow!("local app data unavailable"))?;
    let dir = PathBuf::from(base).join("UULite").join("diagnostics");
    std::fs::create_dir_all(&dir)?;
    let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
    let path = dir.join(format!("session-{timestamp}-{}.json", std::process::id()));
    let json = serde_json::to_vec_pretty(&serde_json::json!({
        "version": crate::APP_VERSION,
        "kind": "active_session_telemetry",
        "samples": samples
    }))?;
    let mut file = std::fs::OpenOptions::new().create_new(true).write(true).open(path)?;
    file.write_all(&json)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct ViewerOpts {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub sharpness: u8,
    pub view_only: bool,
    pub fallback: Option<SocketAddr>,
}

impl Default for ViewerOpts {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            fps: 60,
            kbps: 20_000,
            sharpness: 2,
            view_only: false,
            fallback: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WatchIpcMsg {
    action: String,
    #[serde(default)]
    zoom: f32,
    #[serde(default)]
    pan_x: f32,
    #[serde(default)]
    pan_y: f32,
    #[serde(default)]
    points: Vec<[f32; 2]>,
    #[serde(default)]
    color: u32,
    #[serde(default)]
    width: u8,
    #[serde(default)]
    fade_ms: u32,
    #[serde(default)]
    key: String,
}

#[derive(Debug)]
enum ViewerEvent {
    #[cfg(windows)]
    RemoteScreenshot,
    #[cfg(windows)]
    GrabbedKey { vk: u16, scan: u16, down: bool },
    AwaitingFrame { epoch: u64, host: String },
    LinkMode(String),
    CodecInfo(VideoCodec, Option<EncoderBackend>),
    EncoderReport(VideoCodec, EncoderBackend),
    Geometry(u32, u32),
    Stats(HudStats),
    HostTelemetry(HostTelemetry),
    PrivacyState { enabled: bool, error: Option<String> },
    DisplayList { displays: Vec<DisplayInfo>, active_index: u32 },
    CursorShape(u8),
    RemoteCursor { visible: bool, shape: u8, x: f32, y: f32 },
    GamepadStatus(bool),
    FileList { rel_path: String, entries: Vec<FileEntry>, error: Option<String> },
    Toast(String),
    StickyToast(String),
    RejectAlert { title: String, detail: String, hint: String, can_watch: bool },
    ControlModeResult { controlling: bool, holder: Option<String> },
    HudAction(String, String),
    WatchAction(WatchIpcMsg),
    StatsReady,
    Clipboard(String),
    ClipboardImage(Vec<u8>),
    ClipboardFiles(Vec<(String, Vec<u8>)>),
    DroppedFiles(Vec<PathBuf>, Option<(f64, f64)>),
    FrameReady,
}

enum FrameFormat {
    Empty,
    GpuNv12(DecodedGpuFrame),
    Nv12 { width: u32, height: u32, stride: usize },
    Bgra { width: u32, height: u32 },
}

/// Zero-copy-under-lock pixel container swapped in O(1) between decoder & UI threads.
struct FrameSlot {
    epoch: u64,
    fmt: FrameFormat,
    data: Vec<u8>,
}

impl FrameSlot {
    fn new() -> Self {
        Self {
            epoch: 0,
            fmt: FrameFormat::Empty,
            data: Vec::new(),
        }
    }

    fn dimensions(&self) -> Option<(u32, u32)> {
        match &self.fmt {
            FrameFormat::Empty => None,
            FrameFormat::GpuNv12(gf) => Some((gf.width, gf.height)),
            FrameFormat::Nv12 { width, height, .. } | FrameFormat::Bgra { width, height } => {
                Some((*width, *height))
            }
        }
    }
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Exact inverse of `map_window_pos_to_norm`: maps normalized remote desktop `(nx, ny)` in
/// `[0.0, 1.0]` into viewer client-area physical pixels `(cx, cy)` matching `D3d11Presenter`.
fn map_norm_to_window_pos(
    nx: f32,
    ny: f32,
    src_w: u32,
    src_h: u32,
    win_w: u32,
    win_h: u32,
    top_inset_px: u32,
    stretch: bool,
) -> (i32, i32) {
    let inset = top_inset_px.min(win_h.saturating_sub(1));
    let avail_h = win_h.saturating_sub(inset).max(1);
    let (vx, vy, vw, vh) = if stretch || src_w == 0 || src_h == 0 {
        (0, 0, win_w.max(1) as i32, avail_h as i32)
    } else {
        fit_viewport(src_w, src_h, win_w.max(1), avail_h)
    };
    let cx = vx + (nx.clamp(0.0, 1.0) * (vw.max(1) as f32)).round() as i32;
    let cy = vy + inset as i32 + (ny.clamp(0.0, 1.0) * (vh.max(1) as f32)).round() as i32;
    (cx, cy)
}

#[cfg(windows)]
struct RemoteCursorOverlay {
    hwnd: windows_sys::Win32::Foundation::HWND,
    cur_shape: u8,
    hot_x: i32,
    hot_y: i32,
    visible: bool,
}

#[cfg(windows)]
impl RemoteCursorOverlay {
    const SIZE: i32 = 32;

    fn create(owner_hwnd: isize) -> Option<Self> {
        use std::sync::Once;
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, RegisterClassExW, WNDCLASSEXW, WS_EX_LAYERED,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
        };
        static REG: Once = Once::new();
        let class_name: Vec<u16> = "UULiteRemoteCursor\0".encode_utf16().collect();
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            REG.call_once(|| {
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: hinst,
                    lpszClassName: class_name.as_ptr(),
                    ..std::mem::zeroed()
                };
                let _ = RegisterClassExW(&wc);
            });
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                Self::SIZE,
                Self::SIZE,
                owner_hwnd as windows_sys::Win32::Foundation::HWND,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return None;
            }
            let mut ov = Self {
                hwnd,
                cur_shape: u8::MAX,
                hot_x: 4,
                hot_y: 3,
                visible: false,
            };
            ov.render_shape(CURSOR_ARROW);
            Some(ov)
        }
    }

    fn render_shape(&mut self, shape: u8) {
        if self.cur_shape == shape {
            return;
        }
        self.cur_shape = shape;
        let sz = Self::SIZE as usize;
        // 32x32 premultiplied BGRA sprite with high-contrast white outline & obsidian dark fill
        // so the remote pointer/crosshair stays razor-sharp over both dark games and white docs.
        let mut px = vec![0u8; sz * sz * 4];
        let set_px = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
            if x >= 0 && y >= 0 && (x as usize) < sz && (y as usize) < sz {
                let idx = ((y as usize) * sz + (x as usize)) * 4;
                let af = a as u16;
                buf[idx] = ((b as u16 * af) / 255) as u8;
                buf[idx + 1] = ((g as u16 * af) / 255) as u8;
                buf[idx + 2] = ((r as u16 * af) / 255) as u8;
                buf[idx + 3] = a;
            }
        };
        let draw_mask = |buf: &mut [u8], pts: &[(i32, i32)]| {
            for &(x, y) in pts {
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        if dx != 0 || dy != 0 {
                            set_px(buf, x + dx, y + dy, 255, 255, 255, 245);
                        }
                    }
                }
            }
            for &(x, y) in pts {
                set_px(buf, x, y, 18, 24, 38, 255);
            }
        };

        let mut pts: Vec<(i32, i32)> = Vec::new();
        match shape {
            CURSOR_CROSS => {
                self.hot_x = 16;
                self.hot_y = 16;
                for d in -9i32..=9 {
                    if d.abs() >= 3 {
                        pts.push((16 + d, 16));
                        pts.push((16, 16 + d));
                    }
                }
                pts.push((16, 16));
                draw_mask(&mut px, &pts);
                set_px(&mut px, 16, 16, 56, 189, 248, 255);
            }
            CURSOR_IBEAM => {
                self.hot_x = 16;
                self.hot_y = 16;
                for y in 7..=25 {
                    pts.push((16, y));
                }
                for dx in -3..=3 {
                    pts.push((16 + dx, 7));
                    pts.push((16 + dx, 25));
                }
                draw_mask(&mut px, &pts);
            }
            CURSOR_SIZEWE => {
                self.hot_x = 16;
                self.hot_y = 16;
                for x in 7..=25 {
                    pts.push((x, 16));
                }
                for k in 1..=4 {
                    pts.push((7 + k, 16 - k));
                    pts.push((7 + k, 16 + k));
                    pts.push((25 - k, 16 - k));
                    pts.push((25 - k, 16 + k));
                }
                draw_mask(&mut px, &pts);
            }
            CURSOR_SIZENS => {
                self.hot_x = 16;
                self.hot_y = 16;
                for y in 7..=25 {
                    pts.push((16, y));
                }
                for k in 1..=4 {
                    pts.push((16 - k, 7 + k));
                    pts.push((16 + k, 7 + k));
                    pts.push((16 - k, 25 - k));
                    pts.push((16 + k, 25 - k));
                }
                draw_mask(&mut px, &pts);
            }
            CURSOR_SIZEALL => {
                self.hot_x = 16;
                self.hot_y = 16;
                for d in -8..=8 {
                    pts.push((16 + d, 16));
                    pts.push((16, 16 + d));
                }
                for k in 1..=3 {
                    pts.push((8 + k, 16 - k));
                    pts.push((8 + k, 16 + k));
                    pts.push((24 - k, 16 - k));
                    pts.push((24 - k, 16 + k));
                    pts.push((16 - k, 8 + k));
                    pts.push((16 + k, 8 + k));
                    pts.push((16 - k, 24 - k));
                    pts.push((16 + k, 24 - k));
                }
                draw_mask(&mut px, &pts);
            }
            CURSOR_HAND => {
                self.hot_x = 10;
                self.hot_y = 4;
                for y in 4..=17 {
                    pts.push((10, y));
                    pts.push((11, y));
                }
                for y in 10..=18 {
                    for x in 12..=18 {
                        if y >= 11 || x <= 14 {
                            pts.push((x, y));
                        }
                    }
                }
                for y in 13..=21 {
                    for x in 8..=18 {
                        pts.push((x, y));
                    }
                }
                draw_mask(&mut px, &pts);
            }
            _ => {
                self.hot_x = 4;
                self.hot_y = 3;
                for row in 0..=16i32 {
                    let max_col = if row <= 12 { row } else { 16 - row + 4 };
                    for col in 0..=max_col.min(11) {
                        pts.push((4 + col, 3 + row));
                    }
                }
                for step in 0..=6i32 {
                    let x = 9 + (step * 3) / 6;
                    let y = 14 + step;
                    pts.push((x, y));
                    pts.push((x + 1, y));
                }
                draw_mask(&mut px, &pts);
            }
        }

        unsafe {
            use windows_sys::Win32::Foundation::{POINT, SIZE};
            use windows_sys::Win32::Graphics::Gdi::{
                CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
                SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
                BLENDFUNCTION, DIB_RGB_COLORS,
            };
            use windows_sys::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

            let screen_dc = GetDC(std::ptr::null_mut());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = Self::SIZE;
            bmi.bmiHeader.biHeight = -Self::SIZE;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if !hbmp.is_null() && !bits.is_null() {
                std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len());
                let old = SelectObject(mem_dc, hbmp);
                let sz_pt = SIZE {
                    cx: Self::SIZE,
                    cy: Self::SIZE,
                };
                let src_pt = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    self.hwnd,
                    screen_dc,
                    std::ptr::null(),
                    &sz_pt,
                    mem_dc,
                    &src_pt,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                SelectObject(mem_dc, old);
                DeleteObject(hbmp);
            }
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        owner: &tao::window::Window,
        show: bool,
        shape: u8,
        nx: f32,
        ny: f32,
        src_w: u32,
        src_h: u32,
        win_w: u32,
        win_h: u32,
        top_inset_px: u32,
        stretch: bool,
    ) {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
            SW_SHOWNOACTIVATE,
        };
        if !show || owner.is_minimized() {
            if self.visible {
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
            }
            return;
        }
        self.render_shape(shape);
        let (cx, cy) =
            map_norm_to_window_pos(nx, ny, src_w, src_h, win_w, win_h, top_inset_px, stretch);
        let mut pt = POINT { x: cx, y: cy };
        unsafe {
            ClientToScreen(
                owner.hwnd() as windows_sys::Win32::Foundation::HWND,
                &mut pt,
            );
            let _ = SetWindowPos(
                self.hwnd,
                std::ptr::null_mut(),
                pt.x - self.hot_x,
                pt.y - self.hot_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
            );
            if !self.visible {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.visible = true;
            }
        }
    }
}

#[cfg(windows)]
impl Drop for RemoteCursorOverlay {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(not(windows))]
struct RemoteCursorOverlay;
#[cfg(not(windows))]
impl RemoteCursorOverlay {
    fn create(_owner_hwnd: isize) -> Option<Self> {
        None
    }
    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        _owner: &tao::window::Window,
        _show: bool,
        _shape: u8,
        _nx: f32,
        _ny: f32,
        _src_w: u32,
        _src_h: u32,
        _win_w: u32,
        _win_h: u32,
        _top_inset_px: u32,
        _stretch: bool,
    ) {
    }
}

fn drop_job(path: PathBuf, at: Option<(f64, f64)>, capable: bool,
    sw: u32, sh: u32, ww: u32, wh: u32, inset: u32, stretch: bool) -> Job {
    if let Some((x, y)) = at.filter(|_| capable && sw > 0 && sh > 0 && wh > inset && ww > 0) {
        let (vx, vy, w, h) = if stretch { (0, 0, ww as i32, (wh - inset) as i32) }
            else { fit_viewport(sw, sh, ww, wh - inset) };
        if (vx as f64..(vx + w) as f64).contains(&x)
            && (vy as f64..(vy + h) as f64).contains(&(y - inset as f64)) {
            let (nx, ny) = map_window_pos_to_norm(x, y, sw, sh, ww, wh, inset, stretch);
            return Job::Drop(path, [nx, ny]);
        }
    }
    Job::Upload(path)
}

#[test]
fn drop_uses_video_coordinates_and_skips_bars_and_legacy_peers() {
    let job = |x, y, cap| drop_job("a.png".into(), Some((x, y)), cap, 800, 600, 1000, 640, 40, false);
    assert!(matches!(job(500., 340., true), Job::Drop(_, [0.5, 0.5])));
    assert!(matches!(job(10., 340., true), Job::Upload(_)));
    assert!(matches!(job(500., 10., true), Job::Upload(_)));
    assert!(matches!(job(500., 340., false), Job::Upload(_)));
}

fn map_window_pos_to_norm(
    pos_x: f64,
    pos_y: f64,
    src_w: u32,
    src_h: u32,
    win_w: u32,
    win_h: u32,
    top_inset: u32,
    stretch: bool,
) -> (f32, f32) {
    let inset = top_inset.min(win_h.saturating_sub(1));
    let avail_h = win_h.saturating_sub(inset).max(1);
    let (vx, vy, vw, vh) = if stretch {
        (0, 0, win_w.max(1) as i32, avail_h as i32)
    } else {
        fit_viewport(src_w, src_h, win_w, avail_h)
    };
    let nx = ((pos_x - vx as f64) / (vw.max(1) as f64)).clamp(0.0, 1.0) as f32;
    let ny = ((pos_y - (vy as f64 + inset as f64)) / (vh.max(1) as f64)).clamp(0.0, 1.0) as f32;
    (nx, ny)
}

#[cfg(windows)]
fn query_client_cursor_pos(viewer: &Window) -> Option<(f64, f64)> {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return None;
        }
        let hwnd = viewer.hwnd() as *mut core::ffi::c_void;
        if ScreenToClient(hwnd, &mut pt) == 0 {
            return None;
        }
        Some((pt.x as f64, pt.y as f64))
    }
}

#[cfg(not(windows))]
fn query_client_cursor_pos(_viewer: &Window) -> Option<(f64, f64)> {
    None
}

#[cfg(windows)]
fn set_mouse_capture(viewer: &Window) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetCapture;
    unsafe {
        let _ = SetCapture(viewer.hwnd() as *mut core::ffi::c_void);
    }
}

#[cfg(not(windows))]
fn set_mouse_capture(_viewer: &Window) {}

#[cfg(windows)]
fn release_mouse_capture(viewer: &Window) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
    unsafe {
        let hwnd = viewer.hwnd() as *mut core::ffi::c_void;
        if GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
    }
}

#[cfg(not(windows))]
fn release_mouse_capture(_viewer: &Window) {}

/// Pins the local OS cursor to a 1x1 pixel at the exact center of the remote video canvas
/// (strictly below `top_inset_px` so clicks never hit `ViewerHud` or escape the viewer window),
/// while raw `WM_INPUT` (`DeviceEvent::MouseMotion`) continues delivering full unclipped 360° deltas.
#[cfg(windows)]
fn clip_cursor_to_video_center(viewer: &Window, top_inset_px: u32) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClientRect, SetCursorPos};
    release_mouse_capture(viewer);
    unsafe {
        let hwnd = viewer.hwnd() as *mut core::ffi::c_void;
        let mut cr = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetClientRect(hwnd, &mut cr) == 0 {
            return;
        }
        let mut pt = POINT { x: 0, y: 0 };
        if ClientToScreen(hwnd, &mut pt) == 0 {
            return;
        }
        let cw = (cr.right - cr.left).max(2);
        let ch = (cr.bottom - cr.top).max(2);
        let top = (top_inset_px as i32).min(ch - 2).max(0);
        let cx = pt.x + cw / 2;
        let cy = pt.y + top + ((ch - top) / 2).max(1);
        let clip = RECT {
            left: cx,
            top: cy,
            right: cx + 1,
            bottom: cy + 1,
        };
        let _ = SetCursorPos(cx, cy);
        let _ = ClipCursor(&clip);
    }
}

#[cfg(not(windows))]
fn clip_cursor_to_video_center(_viewer: &Window, _top_inset_px: u32) {}

#[cfg(windows)]
fn unclip_cursor() {
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;
    unsafe {
        let _ = ClipCursor(core::ptr::null());
    }
}

#[cfg(not(windows))]
fn unclip_cursor() {}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn warp_local_cursor_to_norm(
    viewer: &Window,
    nx: f32,
    ny: f32,
    src_w: u32,
    src_h: u32,
    win_w: u32,
    win_h: u32,
    top_inset_px: u32,
    stretch: bool,
) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos;
    let (cx, cy) = map_norm_to_window_pos(nx, ny, src_w, src_h, win_w, win_h, top_inset_px, stretch);
    unsafe {
        let mut pt = POINT { x: cx, y: cy };
        if ClientToScreen(viewer.hwnd() as *mut core::ffi::c_void, &mut pt) != 0 {
            let _ = SetCursorPos(pt.x, pt.y);
        }
    }
}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn warp_local_cursor_to_norm(
    _viewer: &Window,
    _nx: f32,
    _ny: f32,
    _src_w: u32,
    _src_h: u32,
    _win_w: u32,
    _win_h: u32,
    _top_inset_px: u32,
    _stretch: bool,
) {
}

#[cfg(windows)]
fn enforce_exact_client_size(hwnd: isize, want_w: i32, want_h: i32, top_inset_px: i32) {
    use std::ptr;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
    };
    unsafe {
        let h = hwnd as *mut core::ffi::c_void;
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut cr = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(h, &mut wr) != 0 && GetClientRect(h, &mut cr) != 0 {
            let extra_w = (wr.right - wr.left) - (cr.right - cr.left);
            let extra_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
            let mut cw = want_w.max(720);
            let mut ch = want_h.max(440);
            let mut target_x = wr.left;
            let mut target_y = wr.top;
            let hmon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if !hmon.is_null() && GetMonitorInfoW(hmon, &mut mi) != 0 {
                let work = mi.rcWork;
                let work_w = (work.right - work.left).max(720);
                let work_h = (work.bottom - work.top).max(440);
                // Clamp initial viewer window inside 90% of monitor work area so 125%-200% DPI screens
                // never clip the remote taskbar off-screen while preserving exact 16:9 content ratio.
                let max_cw = ((work_w as f64) * 0.90).round() as i32 - extra_w;
                let max_ch = ((work_h as f64) * 0.90).round() as i32 - extra_h;
                let content_w = cw.max(1) as f64;
                let content_h = (ch - top_inset_px).max(1) as f64;
                let max_content_h = (max_ch - top_inset_px).max(360) as f64;
                let scale = (max_cw as f64 / content_w)
                    .min(max_content_h / content_h)
                    .min(1.0);
                cw = (content_w * scale).round().max(640.0) as i32;
                ch = (content_h * scale).round().max(360.0) as i32 + top_inset_px;
                let total_w = cw + extra_w;
                let total_h = ch + extra_h;
                target_x = work.left + (work_w - total_w) / 2;
                target_y = work.top + (work_h - total_h) / 2;
            }
            let _ = SetWindowPos(
                h,
                ptr::null_mut(),
                target_x,
                target_y,
                cw + extra_w,
                ch + extra_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

#[cfg(windows)]
fn make_window_click_through(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TRANSPARENT,
    };
    unsafe {
        let h = hwnd as *mut core::ffi::c_void;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let new_ex = ex | (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE) as isize;
        let _ = SetWindowLongPtrW(h, GWL_EXSTYLE, new_ex);
    }
}

#[cfg(windows)]
fn set_window_ime_suppressed(hwnd: isize, suppress: bool) {
    use std::ffi::c_void;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type ImmAssociateContextExFn =
        unsafe extern "system" fn(hwnd: *mut c_void, himc: *mut c_void, flags: u32) -> i32;
    type ImmAssociateContextFn =
        unsafe extern "system" fn(hwnd: *mut c_void, himc: *mut c_void) -> *mut c_void;

    unsafe {
        let dll: Vec<u16> = "imm32.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryW(dll.as_ptr());
        if hmod.is_null() {
            return;
        }
        let h = hwnd as *mut c_void;
        if let Some(p) = GetProcAddress(hmod, b"ImmAssociateContextEx\0".as_ptr()) {
            let f: ImmAssociateContextExFn = std::mem::transmute(p);
            // flags = 0 detaches BOTH legacy IMM32 and Win10/11 TSF CUAS on this HWND;
            // flags = 0x0010 (IACE_DEFAULT) restores default IME association.
            let _ = f(h, std::ptr::null_mut(), if suppress { 0 } else { 0x0010 });
        } else if suppress {
            if let Some(p) = GetProcAddress(hmod, b"ImmAssociateContext\0".as_ptr()) {
                let f: ImmAssociateContextFn = std::mem::transmute(p);
                let _ = f(h, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(windows)]
struct ViewerWndHookState {
    orig_proc: isize,
    view_only: Arc<AtomicBool>,
    proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
}

#[cfg(windows)]
static VIEWER_WND_HOOK: std::sync::OnceLock<Mutex<std::collections::HashMap<isize, ViewerWndHookState>>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
unsafe extern "system" fn viewer_ime_drop_wndproc(
    hwnd: *mut core::ffi::c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::UI::WindowsAndMessaging::CallWindowProcW;

    const WM_SETFOCUS: u32 = 0x0007;
    const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
    const WM_IME_ENDCOMPOSITION: u32 = 0x010E;
    const WM_IME_COMPOSITION: u32 = 0x010F;
    const WM_DROPFILES: u32 = 0x0233;
    const WM_IME_SETCONTEXT: u32 = 0x0281;
    const WM_IME_NOTIFY: u32 = 0x0282;
    const WM_IME_CHAR: u32 = 0x0286;

    let key = hwnd as isize;
    let (orig_proc, is_view_only, proxy_opt) = {
        if let Some(map_lock) = VIEWER_WND_HOOK.get() {
            if let Ok(m) = map_lock.lock() {
                if let Some(st) = m.get(&key) {
                    (
                        st.orig_proc,
                        st.view_only.load(Ordering::Relaxed),
                        Some(st.proxy.clone()),
                    )
                } else {
                    (0, true, None)
                }
            } else {
                (0, true, None)
            }
        } else {
            (0, true, None)
        }
    };

    if msg == WM_DROPFILES {
        type DragQueryFileWFn = unsafe extern "system" fn(
            hdrop: *mut core::ffi::c_void,
            i_file: u32,
            lpsz_file: *mut u16,
            cch: u32,
        ) -> u32;
        type DragFinishFn = unsafe extern "system" fn(hdrop: *mut core::ffi::c_void);

        let dll: Vec<u16> = "shell32.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryW(dll.as_ptr());
        if !hmod.is_null() {
            if let (Some(p_query), Some(p_fin)) = (
                GetProcAddress(hmod, b"DragQueryFileW\0".as_ptr()),
                GetProcAddress(hmod, b"DragFinish\0".as_ptr()),
            ) {
                let drag_query: DragQueryFileWFn = std::mem::transmute(p_query);
                let drag_finish: DragFinishFn = std::mem::transmute(p_fin);
                let hdrop = wparam as *mut core::ffi::c_void;
                let count = drag_query(hdrop, u32::MAX, std::ptr::null_mut(), 0);
                let mut paths = Vec::new();
                for i in 0..count.min(16) {
                    let len = drag_query(hdrop, i, std::ptr::null_mut(), 0);
                    if len > 0 && len < 4096 {
                        let mut buf = vec![0u16; (len as usize) + 1];
                        let got = drag_query(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
                        if got > 0 {
                            let s = String::from_utf16_lossy(&buf[..got as usize]);
                            if !s.is_empty() {
                                paths.push(PathBuf::from(s));
                            }
                        }
                    }
                }
                let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
                let at = (windows_sys::Win32::UI::Shell::DragQueryPoint(hdrop, &mut pt) != 0)
                    .then_some((pt.x as f64, pt.y as f64));
                drag_finish(hdrop);
                if !paths.is_empty() {
                    if let Some(proxy) = proxy_opt {
                        let _ = proxy.send_event(ViewerEvent::DroppedFiles(paths, at));
                    }
                }
            }
        }
        return 0;
    }

    if !is_view_only {
        match msg {
            WM_SETFOCUS => {
                set_window_ime_suppressed(key, true);
            }
            WM_IME_STARTCOMPOSITION
            | WM_IME_COMPOSITION
            | WM_IME_ENDCOMPOSITION
            | WM_IME_NOTIFY
            | WM_IME_CHAR => {
                return 0;
            }
            WM_IME_SETCONTEXT => {
                if orig_proc != 0 {
                    let prev: unsafe extern "system" fn(
                        *mut core::ffi::c_void,
                        u32,
                        usize,
                        isize,
                    ) -> isize = std::mem::transmute(orig_proc);
                    // Clear lParam (ISC_SHOWUIALL = 0) so no local IME UI popup ever renders!
                    return CallWindowProcW(Some(prev), hwnd, msg, wparam, 0);
                }
                return 0;
            }
            _ => {}
        }
    }

    if orig_proc != 0 {
        let prev: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            u32,
            usize,
            isize,
        ) -> isize = std::mem::transmute(orig_proc);
        CallWindowProcW(Some(prev), hwnd, msg, wparam, lparam)
    } else {
        0
    }
}

/// Installs Win32 local-IME suppression (`ImmAssociateContextEx` + `WM_IME_*` interception) AND
/// cross-UIPI `WM_DROPFILES` drag-and-drop (`RevokeDragDrop` + `DragAcceptFiles` + `ChangeWindowMessageFilterEx`)
/// so dragging files from Windows Explorer ALWAYS works (even when elevated) and local Chinese/CJK
/// IME candidate bars never pop up or swallow keys while controlling a remote PC!
#[cfg(windows)]
fn install_viewer_ime_and_drop_hook(
    hwnd: isize,
    view_only: Arc<AtomicBool>,
    proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
) {
    use std::ffi::c_void;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};

    unsafe {
        let h = hwnd as *mut c_void;
        set_window_ime_suppressed(hwnd, !view_only.load(Ordering::Relaxed));

        // Revoke tao's OLE IDropTarget (which fails across UIPI or MTA COM) and switch cleanly
        // to universal Win32 WM_DROPFILES + UIPI allowlist!
        type RevokeDragDropFn = unsafe extern "system" fn(hwnd: *mut c_void) -> i32;
        type DragAcceptFilesFn = unsafe extern "system" fn(hwnd: *mut c_void, accept: i32);
        type ChangeWindowMessageFilterExFn = unsafe extern "system" fn(
            hwnd: *mut c_void,
            msg: u32,
            action: u32,
            change_info: *mut c_void,
        ) -> i32;

        let ole_dll: Vec<u16> = "ole32.dll\0".encode_utf16().collect();
        let h_ole = LoadLibraryW(ole_dll.as_ptr());
        if !h_ole.is_null() {
            if let Some(p) = GetProcAddress(h_ole, b"RevokeDragDrop\0".as_ptr()) {
                let revoke: RevokeDragDropFn = std::mem::transmute(p);
                let _ = revoke(h);
            }
        }
        let u32_dll: Vec<u16> = "user32.dll\0".encode_utf16().collect();
        let h_u32 = LoadLibraryW(u32_dll.as_ptr());
        if !h_u32.is_null() {
            if let Some(p) = GetProcAddress(h_u32, b"ChangeWindowMessageFilterEx\0".as_ptr()) {
                let allow_msg: ChangeWindowMessageFilterExFn = std::mem::transmute(p);
                const MSGFLT_ALLOW: u32 = 1;
                const WM_DROPFILES: u32 = 0x0233;
                const WM_COPYDATA: u32 = 0x004A;
                const WM_COPYGLOBALDATA: u32 = 0x0049;
                let _ = allow_msg(h, WM_DROPFILES, MSGFLT_ALLOW, std::ptr::null_mut());
                let _ = allow_msg(h, WM_COPYDATA, MSGFLT_ALLOW, std::ptr::null_mut());
                let _ = allow_msg(h, WM_COPYGLOBALDATA, MSGFLT_ALLOW, std::ptr::null_mut());
            }
        }
        let sh_dll: Vec<u16> = "shell32.dll\0".encode_utf16().collect();
        let h_sh = LoadLibraryW(sh_dll.as_ptr());
        if !h_sh.is_null() {
            if let Some(p) = GetProcAddress(h_sh, b"DragAcceptFiles\0".as_ptr()) {
                let accept: DragAcceptFilesFn = std::mem::transmute(p);
                accept(h, 1);
            }
        }

        let map = VIEWER_WND_HOOK.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        let orig_proc = SetWindowLongPtrW(
            h,
            GWLP_WNDPROC,
            viewer_ime_drop_wndproc as *const () as usize as isize,
        );
        if let Ok(mut g) = map.lock() {
            g.insert(
                hwnd,
                ViewerWndHookState {
                    orig_proc,
                    view_only,
                    proxy,
                },
            );
        }
    }
}

#[cfg(windows)]
fn set_window_opacity(hwnd: isize, pct: u8) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_ALPHA,
        WS_EX_LAYERED,
    };
    let clamped = pct.clamp(35, 100);
    unsafe {
        let h = hwnd as *mut core::ffi::c_void;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        if clamped >= 100 {
            if (ex & WS_EX_LAYERED as isize) != 0 {
                let _ = SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
                let _ = SetWindowLongPtrW(h, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
            }
        } else {
            if (ex & WS_EX_LAYERED as isize) == 0 {
                let _ = SetWindowLongPtrW(h, GWL_EXSTYLE, ex | (WS_EX_LAYERED as isize));
            }
            let alpha = ((clamped as u32 * 255) / 100).clamp(80, 255) as u8;
            let _ = SetLayeredWindowAttributes(h, 0, alpha, LWA_ALPHA);
        }
    }
}

#[cfg(not(windows))]
fn set_window_opacity(_hwnd: isize, _pct: u8) {}

#[cfg(windows)]
fn pick_local_file_win32() -> Option<PathBuf> {
    use std::ptr;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut file_buf = vec![0u16; 4096];
    let filter: Vec<u16> = "所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择要上传到远端共享目录的文件\0".encode_utf16().collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = ptr::null_mut();
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let nul = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path_str = String::from_utf16_lossy(&file_buf[..nul]);
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

#[cfg(not(windows))]
fn pick_local_file_win32() -> Option<PathBuf> {
    None
}

fn local_download_dir() -> PathBuf {
    let dir = std::env::var("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads").join("UULite"))
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData\UULite\Download"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn codec_short_label(c: VideoCodec) -> &'static str {
    match c {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
        VideoCodec::TileJpeg => "TileJpeg",
        VideoCodec::Lz4Bgra => "LZ4",
    }
}

fn codec_detail_label(c: VideoCodec, backend: Option<EncoderBackend>) -> String {
    if c == VideoCodec::Lz4Bgra { return "LZ4/无损".into(); }
    let cs = codec_short_label(c);
    let Some(b) = backend else { return cs.into(); };
    let bs = match b {
        EncoderBackend::Nvenc => "NVENC",
        EncoderBackend::Amf => "AMF",
        EncoderBackend::QuickSync => "QSV",
        EncoderBackend::MfSoftwareH264 => "SW",
        EncoderBackend::Lz4Fallback => "多核",
    };
    format!("{cs}/{bs}")
}

fn record_present(last_present: &mut Option<Instant>, present_gaps: &mut std::collections::VecDeque<u32>) {
    let now = Instant::now();
    if let Some(prev) = last_present.replace(now) {
        let us = now.duration_since(prev).as_micros();
        if us > 2_000_000 {
            present_gaps.clear();
        } else {
            if present_gaps.len() == 512 { present_gaps.pop_front(); }
            present_gaps.push_back(us as u32);
        }
    }
}

fn fmt_bytes_human(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.2} MB", n as f64 / (1024.0 * 1024.0))
    }
}

use crate::transfer::{self, Job};
type FileQueue = Arc<Mutex<Option<(mpsc::Sender<Job>, mpsc::Sender<()>)>>>;

fn enqueue_file(queue: &FileQueue, job: Job, proxy: &tao::event_loop::EventLoopProxy<ViewerEvent>) {
    let result = queue.lock().ok().and_then(|slot| {
        slot.as_ref().map(|(tx, _)| tx.try_send(job))
    });
    let msg = match result {
        Some(Ok(())) => return,
        Some(Err(mpsc::error::TrySendError::Full(_))) => "文件队列已满，请稍后重试",
        _ => "请在直连成功后传输文件",
    };
    let _ = proxy.send_event(ViewerEvent::Toast(msg.into()));
}

async fn legacy_transfer(
    job: Job,
    bulk: &mpsc::Sender<ControlMsg>,
    ctrl: &mpsc::UnboundedSender<ControlMsg>,
    replies: &mut mpsc::Receiver<ControlMsg>,
) -> Result<Option<PathBuf>> {
    match job {
        Job::Upload(path) | Job::Drop(path, _) => {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
            if !transfer::valid_name(&name) { bail!("文件名无效"); }
            let data = tokio::task::spawn_blocking(move || transfer::read_legacy(&path)).await??;
            bulk.send(ControlMsg::FilePush { name, data }).await?;
            match replies.recv().await {
                Some(ControlMsg::FilePushAck { ok: true, .. }) => {}
                Some(ControlMsg::FilePushAck { error, .. }) => bail!("{}", error.unwrap_or_default()),
                _ => bail!("未收到上传确认"),
            }
            Ok(None)
        }
        Job::Download(rel_path) => {
            ctrl.send(ControlMsg::FilePullReq { rel_path })?;
            let Some(ControlMsg::FileData { name, data, error }) = replies.recv().await else {
                bail!("下载中断");
            };
            if let Some(e) = error { bail!("{e}"); }
            if !transfer::valid_name(&name) || data.len() as u64 > uu_proto::MAX_FILE_TRANSFER_BYTES {
                bail!("文件名无效或超出旧版传输限制");
            }
            let dir = local_download_dir();
            let saved = tokio::task::spawn_blocking(move || transfer::save_legacy(&dir, &name, &data)).await??;
            Ok(Some(saved))
        }
    }
}

struct ViewerStatsOverlay {
    win: Window,
    webview: WebView,
    _ctx: WebContext,
    ready: AtomicBool,
}

impl ViewerStatsOverlay {
    fn create(
        event_loop: &tao::event_loop::EventLoop<ViewerEvent>,
        viewer: &Window,
        proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
        init_mode: u8,
    ) -> Option<Self> {
        let (lw, lh) = if init_mode == 2 {
            (STATS_PRO_W, STATS_PRO_H)
        } else {
            (STATS_COMPACT_W, STATS_COMPACT_H)
        };
        let mut wb = WindowBuilder::new()
            .with_title("UU Lite Stats")
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_inner_size(LogicalSize::new(lw, lh));
        #[cfg(windows)]
        {
            use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
            wb = wb
                .with_owner_window(viewer.hwnd())
                .with_skip_taskbar(true)
                .with_undecorated_shadow(false);
        }
        let win = wb.build(event_loop).ok()?;
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            make_window_click_through(win.hwnd());
        }
        let mut ctx = WebContext::new(Some(hud_webview_data_dir()));
        let mut wvb = WebViewBuilder::with_web_context(&mut ctx)
            .with_devtools(false)
            .with_hotkeys_zoom(false)
            .with_back_forward_navigation_gestures(false)
            .with_navigation_handler(|url| {
                url.is_empty() || url.starts_with("about:") || url.starts_with("data:")
            })
            .with_new_window_req_handler(|_| false)
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_html(VIEWER_STATS_HTML.replace("__UULITE_VER__", crate::APP_VERSION))
            .with_ipc_handler(move |req| {
                if req.body().trim() == "stats_ready" {
                    let _ = proxy.send_event(ViewerEvent::StatsReady);
                }
            });
        #[cfg(windows)]
        {
            use wry::WebViewBuilderExtWindows;
            wvb = wvb.with_browser_accelerator_keys(false);
        }
        let webview = wvb.build(&win).ok()?;
        crate::ui::harden_native_webview(&webview);
        let ov = Self {
            win,
            webview,
            _ctx: ctx,
            ready: AtomicBool::new(false),
        };
        ov.reposition(viewer, init_mode);
        Some(ov)
    }

    fn reposition(&self, viewer: &Window, stats_mode: u8) {
        #[cfg(windows)]
        unsafe {
            use tao::platform::windows::WindowExtWindows;
            use windows_sys::Win32::Foundation::{POINT, RECT};
            use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetClientRect, IsIconic, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER,
                SWP_SHOWWINDOW, SW_HIDE,
            };

            let hwnd = viewer.hwnd() as *mut core::ffi::c_void;
            let child_hwnd = self.win.hwnd() as *mut core::ffi::c_void;
            if stats_mode == 0 || IsIconic(hwnd) != 0 {
                ShowWindow(child_hwnd, SW_HIDE);
                return;
            }
            let mut cr = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(hwnd, &mut cr) == 0 {
                return;
            }
            let mut pt = POINT { x: 0, y: 0 };
            if ClientToScreen(hwnd, &mut pt) == 0 {
                return;
            }
            let client_w = (cr.right - cr.left).max(1);
            let client_h = (cr.bottom - cr.top).max(1);
            let scale = viewer.scale_factor();
            let (lw, lh) = if stats_mode == 2 {
                (STATS_PRO_W, STATS_PRO_H)
            } else {
                (STATS_COMPACT_W, STATS_COMPACT_H)
            };
            let pw = (lw * scale).round() as i32;
            let ph = (lh * scale).round() as i32;
            let pad_r = (12.0 * scale).round() as i32;
            let pad_b = (48.0 * scale).round() as i32;
            let x = pt.x + (client_w - pw - pad_r).max(0);
            let y = pt.y + (client_h - ph - pad_b).max(0);
            let _ = SetWindowPos(
                child_hwnd,
                core::ptr::null_mut(),
                x,
                y,
                pw.max(1),
                ph.max(1),
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        #[cfg(not(windows))]
        let _ = (viewer, stats_mode);
    }

    fn push_stats(
        &self,
        stats_mode: u8,
        stats: HudStats,
        tel: &HostTelemetry,
        codec: VideoCodec,
        backend: Option<EncoderBackend>,
        privacy: bool,
        cas_active: bool,
        link_mode: &str,
    ) {
        if !self.ready.load(Ordering::Acquire) || stats_mode == 0 {
            return;
        }
        let codec_js = serde_json::to_string(codec_short_label(codec)).unwrap_or_else(|_| "\"\"".into());
        let detail_js = serde_json::to_string(&codec_detail_label(codec, backend))
            .unwrap_or_else(|_| "\"\"".into());
        let link_js = serde_json::to_string(link_mode).unwrap_or_else(|_| "\"QUIC\"".into());
        let js = format!(
            "if(window.__updateStats)window.__updateStats({{mode:{},w:{},h:{},fps:{},kbps:{},rtt:{},jitter:{:.1},age_ms:{},dec_ms:{:.2},pres_ms:{:.2},p95:{},p99:{},local_drops:{},decode_wait_ms:{},elapsed:{},d3d:{},cas:{},codec:{},codec_detail:{},link_mode:{},acq_ms:{:.2},copy_ms:{:.2},map_ms:{:.2},enc_ms:{:.2},avg_frame_b:{},dirty_rects:{:.2},macro_rects:{},jpeg_q:{},chroma_444:{},zero_copy_gpu:{},is_dxgi:{},target_fps:{},privacy:{},audio_kbps:{},black_screen_guard:{}}});",
            stats_mode,
            stats.w,
            stats.h,
            stats.fps,
            stats.kbps,
            stats.rtt,
            stats.jitter,
            stats.age_ms,
            stats.dec_ms,
            stats.pres_ms,
            stats.gap_ms[0],
            stats.gap_ms[1],
            stats.local_drops,
            stats.decode_wait_ms,
            stats.elapsed,
            stats.d3d,
            cas_active,
            codec_js,
            detail_js,
            link_js,
            tel.acq_ms,
            tel.copy_ms,
            tel.map_ms,
            tel.enc_ms,
            tel.avg_frame_bytes,
            tel.dirty_rects,
            tel.macro_rects,
            tel.jpeg_q,
            tel.chroma_444,
            tel.zero_copy_gpu,
            tel.is_dxgi,
            tel.target_fps.max(15),
            privacy,
            tel.audio_kbps,
            tel.black_screen_guard
        );
        let _ = self.webview.evaluate_script(&js);
    }
}

fn hud_webview_data_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    // Keep viewer overlays separate from the dashboard's WebView2 processes.
    let dir = base.join("UULite").join("ViewerWebView2");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ViewerPrefs {
    #[serde(default = "default_viewer_audio_vol")]
    audio_vol: u32,
    #[serde(default = "default_viewer_audio_on")]
    audio_on: bool,
}

fn default_viewer_audio_vol() -> u32 {
    85
}

fn default_viewer_audio_on() -> bool {
    true
}

impl Default for ViewerPrefs {
    fn default() -> Self {
        Self {
            audio_vol: default_viewer_audio_vol(),
            audio_on: default_viewer_audio_on(),
        }
    }
}

fn viewer_prefs_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("UULite").join("viewer_prefs.json")
}

fn load_viewer_prefs_from(path: &std::path::Path) -> ViewerPrefs {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ViewerPrefs::default();
    };
    let clean = raw.trim_start_matches('\u{feff}');
    match serde_json::from_str::<ViewerPrefs>(clean) {
        Ok(mut p) => {
            p.audio_vol = p.audio_vol.min(100);
            if p.audio_vol == 0 {
                p.audio_on = false;
            }
            p
        }
        Err(_) => ViewerPrefs::default(),
    }
}

fn save_viewer_prefs_to(path: &std::path::Path, prefs: &ViewerPrefs) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let clamped = ViewerPrefs {
        audio_vol: prefs.audio_vol.min(100),
        audio_on: prefs.audio_on && prefs.audio_vol > 0,
    };
    if let Ok(json) = serde_json::to_string_pretty(&clamped) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json.as_bytes()).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::copy(&tmp, path);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

fn load_viewer_prefs() -> ViewerPrefs {
    load_viewer_prefs_from(&viewer_prefs_path())
}

fn save_viewer_prefs(audio_vol: u32, audio_on: bool) {
    save_viewer_prefs_to(
        &viewer_prefs_path(),
        &ViewerPrefs {
            audio_vol,
            audio_on,
        },
    );
}

struct ViewerWatchOverlay {
    win: Window,
    webview: WebView,
    _ctx: WebContext,
    ready: AtomicBool,
}

impl ViewerWatchOverlay {
    fn create(
        event_loop: &tao::event_loop::EventLoop<ViewerEvent>,
        viewer: &Window,
        proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
    ) -> Option<Self> {
        let mut wb = WindowBuilder::new()
            .with_title("UU Lite Watch Dock")
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_visible(false)
            .with_inner_size(LogicalSize::new(1280.0, 720.0));
        #[cfg(windows)]
        {
            use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
            wb = wb
                .with_owner_window(viewer.hwnd())
                .with_skip_taskbar(true)
                .with_undecorated_shadow(false);
        }
        let win = wb.build(event_loop).ok()?;
        let mut ctx = WebContext::new(Some(hud_webview_data_dir()));
        let mut wvb = WebViewBuilder::with_web_context(&mut ctx)
            .with_devtools(false)
            .with_hotkeys_zoom(false)
            .with_back_forward_navigation_gestures(false)
            .with_navigation_handler(|url| {
                url.is_empty() || url.starts_with("about:") || url.starts_with("data:")
            })
            .with_new_window_req_handler(|_| false)
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_html(
                VIEWER_WATCH_HTML.replace(
                    "__UULITE_LANG__",
                    if std::env::var("UULITE_LANG").ok().as_deref() == Some("en") {
                        "en"
                    } else {
                        "zh"
                    },
                ),
            );
        #[cfg(windows)]
        {
            use wry::WebViewBuilderExtWindows;
            wvb = wvb.with_browser_accelerator_keys(false);
        }
        let webview = wvb
            .with_ipc_handler(move |req| {
                if let Ok(msg) = serde_json::from_str::<WatchIpcMsg>(req.body()) {
                    let _ = proxy.send_event(ViewerEvent::WatchAction(msg));
                }
            })
            .build(&win)
            .ok()?;
        crate::ui::harden_native_webview(&webview);
        Some(Self {
            win,
            webview,
            _ctx: ctx,
            ready: AtomicBool::new(false),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn sync(
        &self,
        viewer: &Window,
        show: bool,
        src_w: u32,
        src_h: u32,
        win_w: u32,
        _win_h: u32,
        top_inset_px: u32,
        stretch: bool,
        zoom: f32,
        pan_x: f32,
        pan_y: f32,
    ) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        #[cfg(windows)]
        unsafe {
            use tao::platform::windows::WindowExtWindows;
            use windows_sys::Win32::Foundation::{POINT, RECT};
            use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetClientRect, IsIconic, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER,
                SWP_SHOWWINDOW, SW_HIDE,
            };
            let hwnd = viewer.hwnd() as *mut core::ffi::c_void;
            let child_hwnd = self.win.hwnd() as *mut core::ffi::c_void;
            if !show || IsIconic(hwnd) != 0 {
                ShowWindow(child_hwnd, SW_HIDE);
                return;
            }
            let mut cr = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(hwnd, &mut cr) == 0 {
                return;
            }
            let mut pt = POINT { x: 0, y: 0 };
            if ClientToScreen(hwnd, &mut pt) == 0 {
                return;
            }
            let client_w = (cr.right - cr.left).max(1);
            let client_h = (cr.bottom - cr.top).max(1);
            let inset = (top_inset_px as i32).min(client_h - 1).max(0);
            let avail_h = (client_h - inset).max(1);
            let _ = SetWindowPos(
                child_hwnd,
                core::ptr::null_mut(),
                pt.x,
                pt.y + inset,
                client_w,
                avail_h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let (vx, vy, vw, vh) = if stretch {
                (0, 0, win_w.max(1) as i32, (avail_h as u32).max(1) as i32)
            } else {
                fit_viewport(src_w, src_h, win_w.max(1), (avail_h as u32).max(1))
            };
            let dpr = viewer.scale_factor();
            let js = format!(
                "if(window.__syncWatchViewport)window.__syncWatchViewport({{vx:{vx},vy:{vy},vw:{vw},vh:{vh},zoom:{zoom:.4},panX:{pan_x:.5},panY:{pan_y:.5},dpr:{dpr:.4}}});"
            );
            let _ = self.webview.evaluate_script(&js);
        }
        #[cfg(not(windows))]
        let _ = (
            viewer,
            show,
            src_w,
            src_h,
            win_w,
            _win_h,
            top_inset_px,
            stretch,
            zoom,
            pan_x,
            pan_y,
        );
    }

    fn clear_strokes(&self) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let _ = self
            .webview
            .evaluate_script("if(window.__clearWatchAnnotations)window.__clearWatchAnnotations();");
    }
}

struct ViewerHud {
    win: Window,
    webview: WebView,
    _ctx: WebContext,
    ready: AtomicBool,
}

impl ViewerHud {
    fn create(
        event_loop: &tao::event_loop::EventLoop<ViewerEvent>,
        viewer: &Window,
        proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
    ) -> Option<Self> {
        let mut wb = WindowBuilder::new()
            .with_title("UU Lite Chrome")
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_inner_size(LogicalSize::new(1280.0, CHROME_BAR_H));
        #[cfg(windows)]
        {
            use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
            wb = wb
                .with_owner_window(viewer.hwnd())
                .with_skip_taskbar(true)
                .with_undecorated_shadow(false);
        }
        let win = wb.build(event_loop).ok()?;
        let mut ctx = WebContext::new(Some(hud_webview_data_dir()));
        let mut wvb = WebViewBuilder::with_web_context(&mut ctx)
            .with_devtools(false)
            .with_hotkeys_zoom(false)
            .with_back_forward_navigation_gestures(false)
            .with_navigation_handler(|url| {
                url.is_empty() || url.starts_with("about:") || url.starts_with("data:")
            })
            .with_new_window_req_handler(|_| false)
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_html(
                VIEWER_HUD_HTML.replace(
                    "__UULITE_LANG__",
                    if std::env::var("UULITE_LANG").ok().as_deref() == Some("en") {
                        "en"
                    } else {
                        "zh"
                    },
                ),
            );
        #[cfg(windows)]
        {
            use wry::WebViewBuilderExtWindows;
            wvb = wvb.with_browser_accelerator_keys(false);
        }
        let webview = wvb
            .with_ipc_handler(move |req| {
                if let Ok(msg) = serde_json::from_str::<HudIpcMsg>(req.body()) {
                    let _ = proxy.send_event(ViewerEvent::HudAction(msg.action, msg.arg));
                }
            })
            .build(&win)
            .ok()?;
        crate::ui::harden_native_webview(&webview);
        let hud = Self {
            win,
            webview,
            _ctx: ctx,
            ready: AtomicBool::new(false),
        };
        hud.reposition(
            viewer,
            HudLayout {
                fullscreen: false,
                fs_hidden: false,
                menu_open: false,
                files_open: false,
                view_only: false,
                toast_open: false,
                connection_open: false,
                alert_open: false,
            },
        );
        Some(hud)
    }

    fn reposition(&self, viewer: &Window, layout: HudLayout) {
        #[cfg(windows)]
        unsafe {
            use tao::platform::windows::WindowExtWindows;
            use windows_sys::Win32::Foundation::{POINT, RECT};
            use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetClientRect, IsIconic, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER,
                SWP_SHOWWINDOW, SW_HIDE,
            };

            let hwnd = viewer.hwnd() as *mut core::ffi::c_void;
            let child_hwnd = self.win.hwnd() as *mut core::ffi::c_void;
            if IsIconic(hwnd) != 0 {
                ShowWindow(child_hwnd, SW_HIDE);
                return;
            }
            let mut cr = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(hwnd, &mut cr) == 0 {
                return;
            }
            let mut pt = POINT { x: 0, y: 0 };
            if ClientToScreen(hwnd, &mut pt) == 0 {
                return;
            }
            let client_w = (cr.right - cr.left).max(1);
            let client_h = (cr.bottom - cr.top).max(1);
            let scale = viewer.scale_factor();
            let ph = ((layout.logical_height() * scale).round() as i32).min(client_h);
            let _ = SetWindowPos(
                child_hwnd,
                core::ptr::null_mut(),
                pt.x,
                pt.y,
                client_w,
                ph.max(1),
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        #[cfg(not(windows))]
        let _ = (viewer, layout);
    }

    fn push_session_diag(&self, samples: &std::collections::VecDeque<SessionDiagSample>) {
        if let Ok(json) = serde_json::to_string(samples) {
            let js = format!("if(window.__sessionDiag)window.__sessionDiag({json});");
            let _ = self.webview.evaluate_script(&js);
        }
    }

    fn session_diag_save_status(&self, ok: bool) {
        let js = format!("if(window.__sessionDiagSaved)window.__sessionDiagSaved({ok});");
        let _ = self.webview.evaluate_script(&js);
    }

    fn push_state(&self, st: HudStatePush<'_>) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let host_js = serde_json::to_string(st.host).unwrap_or_else(|_| "\"\"".into());
        let codec_js = serde_json::to_string(st.codec).unwrap_or_else(|_| "\"\"".into());
        let pref_js = serde_json::to_string(st.codec_pref).unwrap_or_else(|_| "\"auto\"".into());
        let js = format!(
            "if(window.__updateHud)window.__updateHud({{host:{},codec:{},codec_pref:{},lossless_available:{},w:{},h:{},fps:{},kbps:{},rtt:{},elapsed:{},stretch:{},view_only:{},fullscreen:{},always_on_top:{},stats_mode:{},menu_open:{},files_open:{},fs_hidden:{},privacy:{},opacity:{},target_fps:{},target_kbps:{},quality_mode:{},sharpness:{},audio_on:{},audio_vol:{},compat_gdi:{},fps_mouse:{},desktop_gain:{},game_gain:{},grab_keys:{},gamepad_on:{}}});",
            host_js,
            codec_js,
            pref_js,
            st.lossless_available,
            st.stats.w,
            st.stats.h,
            st.stats.fps,
            st.stats.kbps,
            st.stats.rtt,
            st.stats.elapsed,
            st.stretch,
            st.view_only,
            st.fullscreen,
            st.always_on_top,
            st.stats_mode,
            st.menu_open,
            st.files_open,
            st.fs_hidden,
            st.privacy,
            st.opacity,
            st.target_fps,
            st.target_kbps,
            st.quality_mode,
            st.sharpness,
            st.audio_on,
            st.audio_vol,
            st.compat_gdi,
            st.fps_mouse,
            st.mouse_gain.desktop,
            st.mouse_gain.game,
            st.grab_keys,
            st.gamepad_on
        );
        let _ = self.webview.evaluate_script(&js);
    }

    fn push_displays(&self, displays: &[DisplayInfo], active_index: u32) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let payload = serde_json::json!({
            "displays": displays,
            "active_index": active_index,
        });
        let js = format!(
            "if(window.__updateDisplays)window.__updateDisplays({});",
            payload
        );
        let _ = self.webview.evaluate_script(&js);
    }

    fn show_toast(&self, msg: &str) {
        self.show_toast_sticky(msg, false);
    }

    fn show_toast_sticky(&self, msg: &str, sticky: bool) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let js = format!(
            "if(window.__showToast)window.__showToast({},{});",
            serde_json::to_string(msg).unwrap_or_else(|_| "\"\"".into()),
            sticky
        );
        let _ = self.webview.evaluate_script(&js);
    }

    fn show_alert(&self, title: &str, detail: &str, hint: &str, can_watch: bool) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let js = format!(
            "if(window.__showAlert)window.__showAlert({},{},{},{});",
            serde_json::to_string(title).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(detail).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(hint).unwrap_or_else(|_| "\"\"".into()),
            can_watch,
        );
        let _ = self.webview.evaluate_script(&js);
    }

    fn push_file_list(&self, rel_path: &str, entries: &[FileEntry], error: Option<&str>) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let payload = serde_json::json!({
            "rel_path": rel_path,
            "entries": entries,
            "error": error,
        });
        let js = format!(
            "if(window.__renderFileList)window.__renderFileList({});",
            payload
        );
        let _ = self.webview.evaluate_script(&js);
    }
}

/// Sends a 10-byte zero-HoL QUIC datagram for mouse move (`UM` + f32 x + f32 y),
/// falling back to the reliable control channel if datagrams are unavailable.
#[inline]
fn send_mouse_move_fast(
    active_conn: &Arc<Mutex<Option<quinn::Connection>>>,
    ctrl_tx: &mpsc::UnboundedSender<ControlMsg>,
    x: f32,
    y: f32,
) {
    if let Ok(slot) = active_conn.try_lock() {
        if let Some(ref conn) = *slot {
            let mut pkt = [0u8; 10];
            pkt[0] = b'U';
            pkt[1] = b'M';
            pkt[2..6].copy_from_slice(&x.to_le_bytes());
            pkt[6..10].copy_from_slice(&y.to_le_bytes());
            if conn.send_datagram(pkt.to_vec().into()).is_ok() {
                return;
            }
        }
    }
    let _ = ctrl_tx.send(ControlMsg::MouseMove { x, y });
}

/// Drag-time mouse move on the same zero-HoL datagram path as hover. The host accepts `UD`
/// only while a mouse button is actually held, so moves sent before Button(down) or after
/// Button(up) are discarded instead of teleporting the cursor. Fallback remains the reliable
/// control stream, preserving behavior on peers that do not understand `UD`.
#[inline]
fn send_mouse_drag_fast(
    active_conn: &Arc<Mutex<Option<quinn::Connection>>>,
    ctrl_tx: &mpsc::UnboundedSender<ControlMsg>,
    x: f32,
    y: f32,
) {
    if let Ok(slot) = active_conn.try_lock() {
        if let Some(ref conn) = *slot {
            let mut pkt = [0u8; 10];
            pkt[0] = b'U';
            pkt[1] = b'D';
            pkt[2..6].copy_from_slice(&x.to_le_bytes());
            pkt[6..10].copy_from_slice(&y.to_le_bytes());
            if conn.send_datagram(pkt.to_vec().into()).is_ok() {
                return;
            }
        }
    }
    let _ = ctrl_tx.send(ControlMsg::MouseMove { x, y });
}

/// Sends a 10-byte zero-HoL QUIC datagram for FPS relative mouse delta (`UR` + i32 dx + i32 dy).
#[inline]
fn send_mouse_rel_fast(
    active_conn: &Arc<Mutex<Option<quinn::Connection>>>,
    ctrl_tx: &mpsc::UnboundedSender<ControlMsg>,
    dx: i32,
    dy: i32,
) {
    if let Ok(slot) = active_conn.try_lock() {
        if let Some(ref conn) = *slot {
            let mut pkt = [0u8; 10];
            pkt[0] = b'U';
            pkt[1] = b'R';
            pkt[2..6].copy_from_slice(&dx.to_le_bytes());
            pkt[6..10].copy_from_slice(&dy.to_le_bytes());
            if conn.send_datagram(pkt.to_vec().into()).is_ok() {
                return;
            }
        }
    }
    let _ = ctrl_tx.send(ControlMsg::MouseRelative { dx, dy });
}

fn send_key_combo(ctrl_tx: &mpsc::UnboundedSender<ControlMsg>, combo: &str) {
    let seq: &[(u16, u16, bool)] = match combo {
        "win" => &[(0x5B, 0xE05B, true), (0x5B, 0xE05B, false)],
        "win_d" => &[
            (0x5B, 0xE05B, true),
            (0x44, 0x20, true),
            (0x44, 0x20, false),
            (0x5B, 0xE05B, false),
        ],
        "win_e" => &[
            (0x5B, 0xE05B, true),
            (0x45, 0x12, true),
            (0x45, 0x12, false),
            (0x5B, 0xE05B, false),
        ],
        "win_r" => &[
            (0x5B, 0xE05B, true),
            (0x52, 0x13, true),
            (0x52, 0x13, false),
            (0x5B, 0xE05B, false),
        ],
        "alt_tab" => &[
            (0xA4, 0x38, true),
            (0x09, 0x0F, true),
            (0x09, 0x0F, false),
            (0xA4, 0x38, false),
        ],
        "taskmgr" => &[
            (0xA2, 0x1D, true),
            (0xA0, 0x2A, true),
            (0x1B, 0x01, true),
            (0x1B, 0x01, false),
            (0xA0, 0x2A, false),
            (0xA2, 0x1D, false),
        ],
        _ => return,
    };
    for &(vk, scan, down) in seq {
        let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down });
    }
}

#[cfg(windows)]
struct ViewerTimerGuard;
#[cfg(windows)]
impl ViewerTimerGuard {
    fn new() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(uPeriod: u32) -> u32;
        }
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}
#[cfg(windows)]
impl Drop for ViewerTimerGuard {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(uPeriod: u32) -> u32;
        }
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}
#[cfg(not(windows))]
struct ViewerTimerGuard;
#[cfg(not(windows))]
impl ViewerTimerGuard {
    fn new() -> Self {
        Self
    }
}

fn viewer_target_mutex_key(target: SocketAddr) -> String {
    let raw = std::env::var("UULITE_PEER_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| target.to_string());
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if clean.is_empty() {
        "default".into()
    } else {
        clean
    }
}

#[cfg(windows)]
struct ViewerSingleInstanceGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl ViewerSingleInstanceGuard {
    /// Per-target single-instance guard: allows controlling/viewing multiple DIFFERENT PCs
    /// simultaneously while strictly preventing 2 windows to the SAME remote PC.
    fn acquire_for(target: SocketAddr) -> Option<Self> {
        use std::ptr;
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};

        let key = viewer_target_mutex_key(target);
        let full = format!("Local\\UULite_v3_Viewer_{key}\0");
        let name: Vec<u16> = full.encode_utf16().collect();
        unsafe {
            let handle = CreateMutexW(ptr::null(), 1, name.as_ptr());
            if handle.is_null() {
                return Some(Self {
                    handle: ptr::null_mut(),
                });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                // The dashboard removes a closing viewer before its 700 ms exit
                // grace expires. Only wait in the new child, never on the UI thread.
                if !matches!(WaitForSingleObject(handle, 1100), WAIT_ABANDONED | WAIT_OBJECT_0) {
                    CloseHandle(handle);
                    return None;
                }
            }
            Some(Self { handle })
        }
    }
}

#[cfg(windows)]
impl Drop for ViewerSingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::System::Threading::ReleaseMutex(self.handle);
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(not(windows))]
struct ViewerSingleInstanceGuard;
#[cfg(not(windows))]
impl ViewerSingleInstanceGuard {
    fn acquire_for(_target: SocketAddr) -> Option<Self> {
        Some(Self)
    }
}

/// Restores and brings a specific viewer process's main window to the foreground.
#[cfg(windows)]
pub(crate) fn focus_viewer_window_by_pid(target_pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, SetForegroundWindow, ShowWindowAsync, SW_RESTORE, SW_SHOW,
    };

    struct Ctx {
        want_pid: u32,
        found: bool,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.want_pid {
            return 1;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.starts_with("UU Lite 远程 - ") && (IsWindowVisible(hwnd) != 0 || IsIconic(hwnd) != 0) {
                if IsIconic(hwnd) != 0 {
                    ShowWindowAsync(hwnd, SW_RESTORE);
                } else {
                    ShowWindowAsync(hwnd, SW_SHOW);
                }
                let _ = SetForegroundWindow(hwnd);
                ctx.found = true;
                return 0;
            }
        }
        1
    }

    let mut ctx = Ctx {
        want_pid: target_pid,
        found: false,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), (&mut ctx as *mut Ctx) as LPARAM);
    }
    ctx.found
}

#[cfg(not(windows))]
pub(crate) fn focus_viewer_window_by_pid(_target_pid: u32) -> bool {
    false
}

/// Sends a graceful `WM_CLOSE` to a specific viewer process's main window.
#[cfg(windows)]
pub(crate) fn close_viewer_window_by_pid(target_pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    struct Ctx {
        want_pid: u32,
        sent: bool,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.want_pid {
            return 1;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.starts_with("UU Lite 远程 - ") {
                ctx.sent = PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0;
                return 0;
            }
        }
        1
    }

    let mut ctx = Ctx {
        want_pid: target_pid,
        sent: false,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), (&mut ctx as *mut Ctx) as LPARAM);
    }
    ctx.sent
}

#[cfg(not(windows))]
pub(crate) fn close_viewer_window_by_pid(_target_pid: u32) -> bool {
    false
}

/// Separate the viewer's session state from its localized window title. The dashboard
/// reads this Win32 property on the viewer window, rather than guessing from its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
enum ViewerPhase {
    Connecting = 1,
    WaitingForFrame = 2,
    Reconnecting = 3,
    Connected = 4,
    Failed = 5,
}

impl ViewerPhase {
    fn dashboard_state(raw: usize) -> Option<&'static str> {
        match raw {
            1..=3 => Some("connecting"),
            4 => Some("connected"),
            5 => Some("failed"),
            _ => None,
        }
    }
}

fn set_viewer_phase(window: &tao::window::Window, phase: ViewerPhase) {
    #[cfg(windows)]
    unsafe {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::UI::WindowsAndMessaging::SetPropW;
        let _ = SetPropW(
            window.hwnd() as _,
            windows_sys::w!("UULiteViewerPhase"),
            phase as usize as _,
        );
    }
    #[cfg(not(windows))]
    let _ = (window, phase);
}

fn decode_viewer_view_only(raw: usize) -> Option<bool> {
    match raw {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

fn publish_viewer_view_only(window: &Window, view_only: bool) {
    #[cfg(windows)]
    unsafe {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::UI::WindowsAndMessaging::SetPropW;
        // Null means the property is absent, so two distinct non-null values
        // are necessary for the dashboard to distinguish Control and Watch.
        let raw = if view_only { 2usize } else { 1usize };
        let _ = SetPropW(
            window.hwnd() as _,
            windows_sys::w!("UULiteViewerRole"),
            raw as _,
        );
    }
    #[cfg(not(windows))]
    let _ = (window, view_only);
}

/// Fallback for viewer windows that do not expose the phase property. Classifies a title into `"connecting"`, `"connected"`, or `"failed"` so the
/// main dashboard never falsely claims "本机正在观看/控制此电脑" while the viewer is actually
/// displaying a rejection / connection-failed dialog.
pub(crate) fn classify_viewer_title_state(title: &str) -> &'static str {
    let t = title.trim();
    if t.is_empty()
        || t == "UU Lite 远程"
        || t.contains("正在连接")
        || t.contains("连接中")
        || t.contains("正在重连")
        || t.contains("正在优化重连")
        || t.contains("正在重新连接")
        || t.contains("正在等待桌面画面")
        || t.contains("快速重试")
    {
        return "connecting";
    }
    if t.contains("无法连接")
        || t.contains("已断开")
        || t.contains("连接失败")
        || t.contains("未运行")
        || t.contains("未开启")
        || t.contains("已关闭")
        || t.contains("被拒")
        || t.contains("拒绝")
        || t.contains("控制中")
        || t.contains("密码")
    {
        return "failed";
    }
    "connected"
}

/// Queries the viewer child window for live connection phase and effective role.
#[cfg(windows)]
pub(crate) fn query_viewer_state_by_pid(target_pid: u32) -> (&'static str, Option<bool>) {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetPropW, GetWindowTextW, GetWindowThreadProcessId,
    };

    struct Ctx {
        want_pid: u32,
        state: &'static str,
        view_only: Option<bool>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.want_pid {
            return 1;
        }
        let raw = GetPropW(hwnd, windows_sys::w!("UULiteViewerPhase")) as usize;
        if let Some(state) = ViewerPhase::dashboard_state(raw) {
            ctx.state = state;
            ctx.view_only = decode_viewer_view_only(
                GetPropW(hwnd, windows_sys::w!("UULiteViewerRole")) as usize,
            );
            return 0;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.starts_with("UU Lite 远程") {
                ctx.state = classify_viewer_title_state(&title);
                ctx.view_only = decode_viewer_view_only(
                    GetPropW(hwnd, windows_sys::w!("UULiteViewerRole")) as usize,
                );
                return 0;
            }
        }
        1
    }

    let mut ctx = Ctx {
        want_pid: target_pid,
        state: "connecting",
        view_only: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), (&mut ctx as *mut Ctx) as LPARAM);
    }
    (ctx.state, ctx.view_only)
}

#[cfg(not(windows))]
pub(crate) fn query_viewer_state_by_pid(_target_pid: u32) -> (&'static str, Option<bool>) {
    ("connected", None)
}

/// Restores and brings an existing remote desktop viewer window matching `peer_hint` (or any viewer).
#[cfg(windows)]
pub(crate) fn focus_existing_viewer_window(peer_hint: &str) -> bool {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, IsIconic, IsWindowVisible,
        SetForegroundWindow, ShowWindowAsync, SW_RESTORE, SW_SHOW,
    };

    struct Ctx<'a> {
        hint: &'a str,
        found: bool,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx<'_>);
        if IsWindowVisible(hwnd) == 0 && IsIconic(hwnd) == 0 {
            return 1;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            let matches_title = title.starts_with("UU Lite 远程 - ")
                && (ctx.hint.is_empty() || title.contains(ctx.hint));
            if matches_title {
                if IsIconic(hwnd) != 0 {
                    ShowWindowAsync(hwnd, SW_RESTORE);
                } else {
                    ShowWindowAsync(hwnd, SW_SHOW);
                }
                let _ = SetForegroundWindow(hwnd);
                ctx.found = true;
                return 0;
            }
        }
        1
    }

    let mut ctx = Ctx {
        hint: peer_hint,
        found: false,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), (&mut ctx as *mut Ctx<'_>) as LPARAM);
    }
    ctx.found
}

#[cfg(not(windows))]
pub(crate) fn focus_existing_viewer_window(_peer_hint: &str) -> bool {
    false
}

/// Native ultra-low-latency QUIC remote desktop viewer.
pub fn run_viewer(target: SocketAddr, room_secret: String, opts: ViewerOpts) -> Result<()> {
    // Per-target single-instance guardrail: prevents 2 windows to the SAME remote PC while
    // allowing simultaneous control/viewing of multiple DIFFERENT PCs.
    let Some(single_instance_guard) = ViewerSingleInstanceGuard::acquire_for(target) else {
        let hint = std::env::var("UULITE_PEER_NAME").unwrap_or_default();
        info!("viewer per-target guard: window for {target} ({hint}) is already open, focusing it");
        if !focus_existing_viewer_window(&hint) {
            focus_existing_viewer_window("");
        }
        return Ok(());
    };
    let _timer_guard = ViewerTimerGuard::new();
    input::set_per_monitor_dpi_aware();

    let event_loop = EventLoopBuilder::<ViewerEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut wb = WindowBuilder::new()
        .with_title(format!("UU Lite 远程 - 正在连接 {target}..."))
        .with_decorations(false)
        .with_resizable(true)
        .with_inner_size(LogicalSize::new(1280.0, 720.0 + CHROME_BAR_H))
        .with_min_inner_size(LogicalSize::new(720.0, 440.0));
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_undecorated_shadow(true);
    }
    let window = Arc::new(wb.build(&event_loop)?);
    set_viewer_phase(&window, ViewerPhase::Connecting);
    publish_viewer_view_only(&window, opts.view_only);
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowExtWindows;
        let hwnd = window.hwnd();
        crate::ui::apply_win11_rounded_corners(hwnd);
        crate::ui::apply_win11_theme_frame(hwnd, true);
        crate::ui::apply_embedded_window_icon(hwnd);
        let sc = window.scale_factor();
        let top_px = (CHROME_BAR_H * sc).round() as i32;
        enforce_exact_client_size(
            hwnd,
            (1280.0 * sc).round() as i32,
            (720.0 * sc).round() as i32 + top_px,
            top_px,
        );
    }
    let init_stats_mode: u8 = std::env::var("UULITE_STATS_MODE")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .map(|m| m.min(2))
        .unwrap_or(1);
    let viewer_win_id = window.id();
    // Create Watch Mode drawing/zoom overlay BEFORE HUD, Stats & RemoteCursor so the top bar,
    // Control Center, click-through Stats HUD, and remote cursor crosshair always float cleanly above it.
    info!("viewer startup watch_overlay");
    let watch_ov = ViewerWatchOverlay::create(&event_loop, &window, proxy.clone());
    let mut remote_cursor_ov: Option<RemoteCursorOverlay> = {
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            RemoteCursorOverlay::create(window.hwnd())
        }
        #[cfg(not(windows))]
        {
            None
        }
    };
    info!("viewer startup control_overlay");
    let hud = ViewerHud::create(&event_loop, &window, proxy.clone());
    info!("viewer startup stats_overlay");
    let stats_ov = ViewerStatsOverlay::create(
        &event_loop,
        &window,
        proxy.clone(),
        init_stats_mode,
    );
    info!("viewer startup graphics");
    let init_top_inset = (CHROME_BAR_H * window.scale_factor()).round() as u32;
    window.set_focus();

    let mut d3d_presenter: Option<D3d11Presenter> = {
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            let sz = window.inner_size();
            match D3d11Presenter::new(window.hwnd(), sz.width.max(2), sz.height.max(2)) {
                Ok(mut p) => {
                    p.set_top_inset(init_top_inset);
                    p.set_sharpness(opts.sharpness.min(3));
                    info!(
                        "viewer v{} (build {}): GPU D3D11 SwapChain presenter active (zero CPU scaling, sharpness={}, cas={})",
                        crate::APP_VERSION,
                        crate::APP_BUILD,
                        p.sharpness(),
                        p.cas_active()
                    );
                    Some(p)
                }
                Err(e) => {
                    warn!("viewer: D3D11 presenter unavailable ({e}), falling back to softbuffer");
                    None
                }
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    };

    let mut sb_fallback = if d3d_presenter.is_none() {
        let context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow::anyhow!("softbuffer context: {e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone())
            .map_err(|e| anyhow::anyhow!("softbuffer surface: {e}"))?;
        Some((context, surface))
    } else {
        None
    };

    let fb = Arc::new(Mutex::new(FrameSlot::new()));
    let dirty = Arc::new(AtomicBool::new(false));
    let redraw_queued = Arc::new(AtomicBool::new(false));
    let use_d3d_flag = Arc::new(AtomicBool::new(d3d_presenter.is_some()));
    let shared_d3d: Option<SharedD3d11Device> = d3d_presenter.as_ref().map(|p| p.shared_device());
    // Probe whether this viewer has working hardware D3D11VA HEVC (H.265) decoding once at startup.
    // When available, auto-negotiating HEVC cuts bitrate/noise nearly in half at identical clarity!
    let client_hevc_hw = d3d_presenter.is_some()
        && MfH264Decoder::probe_hw_decoder(VideoCodec::Hevc, shared_d3d.clone());
    info!(
        "viewer: hardware HEVC (H.265) D3D11VA decode supported = {}",
        client_hevc_hw
    );
    let host_clip_files_capable = Arc::new(AtomicBool::new(false));
    let drop_cap = Arc::new(AtomicBool::new(false));
    let host_drag_capable = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::new(AtomicBool::new(false));
    // Keep local UULiteService aware that UU Lite is actively running in Session 1 whenever
    // a viewer window is open (even if the main dashboard window was closed earlier).
    {
        let hb_stop = stop_flag.clone();
        std::thread::spawn(move || {
            let http_addr = crate::service::AppConfig::load(&crate::service::default_config_path())
                .map(|c| c.http_addr)
                .unwrap_or_else(|_| "127.0.0.1:8790".into());
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let Ok(cli) = uu_net::isolated_http_client(2) else {
                return;
            };
            let url = format!("http://{}/ui-heartbeat", http_addr.trim());
            while !hb_stop.load(Ordering::Acquire) {
                let _ = rt.block_on(async {
                    let _ = cli.post(&url).json(&serde_json::json!({})).send().await;
                });
                for _ in 0..50 {
                    if hb_stop.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
    }
    let active_conn: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
    let present_us_acc = Arc::new(AtomicU64::new(0));
    let present_cnt = Arc::new(AtomicU32::new(0));
    let last_file_rel = Arc::new(Mutex::new(String::new()));
    let init_prefs = load_viewer_prefs();
    let audio_player = Arc::new(WasapiPlayer::spawn());
    audio_player
        .ctrl
        .volume_pct
        .store(init_prefs.audio_vol.min(100), Ordering::Relaxed);
    audio_player
        .ctrl
        .enabled
        .store(init_prefs.audio_on && init_prefs.audio_vol > 0, Ordering::Relaxed);
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel::<ControlMsg>();
    if !(init_prefs.audio_on && init_prefs.audio_vol > 0) {
        let _ = ctrl_tx.send(ControlMsg::SetAudio { enabled: false });
    }
    let (ack_tx, ack_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let files: FileQueue = Arc::new(Mutex::new(None));
    let files_bg = files.clone();
    let (bulk_tx, bulk_rx) = mpsc::channel::<ControlMsg>(2);
    let ctrl_rx_shared = Arc::new(tokio::sync::Mutex::new(ctrl_rx));
    let ack_rx_shared = Arc::new(tokio::sync::Mutex::new(ack_rx));
    let bulk_rx_shared = Arc::new(tokio::sync::Mutex::new(bulk_rx));

    // Optional Win32 low-level keyboard hook for forwarding Win / Alt+Tab when grab_sys_keys is enabled.
    let grab_sys_keys_flag = Arc::new(AtomicBool::new(true));
    let viewer_focused_flag = Arc::new(AtomicBool::new(true));
    let view_only_flag = Arc::new(AtomicBool::new(opts.view_only));
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowExtWindows;
        install_viewer_ime_and_drop_hook(window.hwnd(), view_only_flag.clone(), proxy.clone());
        spawn_sys_key_hook(
            window.hwnd(),
            grab_sys_keys_flag.clone(),
            viewer_focused_flag.clone(),
            view_only_flag.clone(),
            stop_flag.clone(),
            proxy.clone(),
        );
    }

    // Background XInput gamepad poller (sleeps 500ms at 0% CPU when no controller attached; 120Hz when active).
    {
        let pad_tx = ctrl_tx.clone();
        let pad_stop = stop_flag.clone();
        let pad_vo = view_only_flag.clone();
        let pad_focus = viewer_focused_flag.clone();
        let pad_proxy = proxy.clone();
        std::thread::spawn(move || {
            let mut connected = false;
            let mut last_st = uu_proto::GamepadState::default();
            while !pad_stop.load(Ordering::Relaxed) {
                match gamepad::poll_xinput(0) {
                    Some(st) => {
                        if !connected {
                            connected = true;
                            let _ = pad_proxy.send_event(ViewerEvent::GamepadStatus(true));
                        }
                        if !pad_vo.load(Ordering::Relaxed)
                            && pad_focus.load(Ordering::Relaxed)
                            && st != last_st
                        {
                            last_st = st;
                            let _ = pad_tx.send(ControlMsg::GamepadInput(st));
                        }
                        std::thread::sleep(Duration::from_millis(8));
                    }
                    None => {
                        if connected {
                            connected = false;
                            let _ = pad_proxy.send_event(ViewerEvent::GamepadStatus(false));
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        });
    }

    let fb_bg = fb.clone();
    let dirty_bg = dirty.clone();
    let redraw_queued_bg = redraw_queued.clone();
    let use_d3d_bg = use_d3d_flag.clone();
    let shared_d3d_bg = shared_d3d.clone();
    let host_clip_files_bg = host_clip_files_capable.clone();
    let drop_bg = drop_cap.clone();
    let host_drag_bg = host_drag_capable.clone();
    let conn_bg = active_conn.clone();
    let first_presented_epoch = Arc::new(AtomicU64::new(0));
    let presented_epoch_net = first_presented_epoch.clone();
    let viewer_window_net = Arc::downgrade(&window);
    let ctrl_bg = ctrl_tx.clone();
    let pres_us_bg = present_us_acc.clone();
    let pres_cnt_bg = present_cnt.clone();
    let file_rel_bg = last_file_rel.clone();
    let audio_bg = audio_player.clone();
    let stop_net = stop_flag.clone();
    let vo_net = view_only_flag.clone();
    let fast_reconnect_flag = Arc::new(AtomicBool::new(false));
    let fast_reconnect_net = fast_reconnect_flag.clone();
    let mode_switch_ms = Arc::new(AtomicU64::new(0));
    let mode_switch_net = mode_switch_ms.clone();
    let retry_notify = Arc::new(tokio::sync::Notify::new());
    let retry_net = retry_notify.clone();
    let init_peer_label = std::env::var("UULITE_PEER_NAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| target.ip().to_string());
    let peer_lbl_net = init_peer_label.clone();
    let proxy_ev = proxy.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async move {
            let mut attempt: u32 = 0;
            let mut backoff_secs: u64 = 1;
            let mut epoch = 0u64;
            let switch = Arc::new(Mutex::new(crate::link_health::Switch::default()));
            while !stop_net.load(Ordering::Relaxed) {
                epoch += 1;
                let session_start = Instant::now();
                let res = quic_client_loop(
                    switch.clone(),
                    target,
                    epoch,
                    presented_epoch_net.clone(),
                    viewer_window_net.clone(),
                    room_secret.clone(),
                    opts,
                    vo_net.clone(),
                    fast_reconnect_net.clone(),
                    mode_switch_net.clone(),
                    client_hevc_hw,
                    use_d3d_bg.clone(),
                    shared_d3d_bg.clone(),
                    fb_bg.clone(),
                    dirty_bg.clone(),
                    redraw_queued_bg.clone(),
                    host_clip_files_bg.clone(),
                    host_drag_bg.clone(),
                    drop_bg.clone(),
                    conn_bg.clone(),
                    pres_us_bg.clone(),
                    pres_cnt_bg.clone(),
                    file_rel_bg.clone(),
                    audio_bg.clone(),
                    ctrl_rx_shared.clone(),
                    ack_rx_shared.clone(),
                    files_bg.clone(),
                    bulk_rx_shared.clone(),
                    ctrl_bg.clone(),
                    ack_tx.clone(),
                    proxy.clone(),
                )
                .await;
                if stop_net.load(Ordering::Relaxed) {
                    break;
                }
                match res {
                    Ok(()) => break,
                    Err(e) => {
                        let mut msg = e.to_string();
                        // Do not repeatedly plug/unplug a driver on a missing first frame.
                        if std::env::var("UULITE_VIRTUAL_DISPLAY").as_deref() == Ok("1")
                            && (msg.contains(FIRST_FRAME_TIMEOUT_TAG) || msg.contains("[PRE_WELCOME]"))
                        {
                            msg = "host rejected session: VDD|虚拟屏连接超时，未收到可显示的画面。请检查被控端驱动后重试。".into();
                        }
                        warn!("viewer session ended: {msg}");
                        // Do not auto-reconnect on explicit host rejection / auth / PIN / busy controller;
                        // display a clear interactive card and wait for manual retry, watch-join, or close.
                        if msg.contains("host rejected") {
                            let clean_reason = msg
                                .split_once("host rejected session:")
                                .map(|(_, r)| r.trim())
                                .unwrap_or(msg.trim());
                            let mut can_watch = false;
                            let (detail, hint) = if let Some(host_msg) =
                                clean_reason.strip_prefix("HOST_DISCONNECTED|")
                            {
                                let m = host_msg.trim();
                                (
                                    if m.is_empty() {
                                        "对方已主动断开远程连接".to_string()
                                    } else {
                                        m.to_string()
                                    },
                                    "被控端主动结束了本次会话，已停止自动重连。如需再次连接，请点击下方「重新连接」或关闭窗口。".to_string(),
                                )
                            } else if let Some(holder) =
                                clean_reason.strip_prefix("CONTROLLER_BUSY|")
                            {
                                can_watch = true;
                                let h = holder.trim();
                                let h_lbl = if h.is_empty() { "另一台设备" } else { h };
                                (
                                    format!("主机正由「{h_lbl}」控制中（防冲突：禁止多端同时控制）"),
                                    "同一台被控电脑同时仅允许 1 台主机操控，但支持多台设备以观看模式同时查看画面。点击下方「改为观看模式加入」即可立即观看。".to_string(),
                                )
                            } else if let Some(reason) = clean_reason.strip_prefix("VDD|") {
                                (reason.to_string(), crate::virtual_screen::GUIDE.to_string())
                            } else if clean_reason.contains("PIN_REQUIRED") {
                                (
                                    "对方主机开启了访问密码保护".to_string(),
                                    "请关闭此窗口，在主界面点击连接后输入对方设定的访问密码。".to_string(),
                                )
                            } else if clean_reason.contains("未开启 UU Lite")
                                || clean_reason.contains("未运行 UU Lite")
                            {
                                (
                                    clean_reason.to_string(),
                                    format!(
                                        "安全保护已拦截后台静默被控：请确认 {} 电脑已运行 UU Lite（最小化到右下角任务栏托盘即可，无需保持前台窗口），或在其「偏好与安全设置」中开启「无人值守：彻底退出软件后仍允许后台被控」后点击「重新连接」。",
                                        peer_lbl_net
                                    ),
                                )
                            } else if clean_reason.contains("已关闭允许远程控制") {
                                (
                                    clean_reason.to_string(),
                                    format!(
                                        "请在 {} 的 UU Lite 设置中重新打开「允许被远程控制」开关，然后点击「重新连接」。",
                                        peer_lbl_net
                                    ),
                                )
                            } else {
                                (
                                    clean_reason.to_string(),
                                    "请确认对方主机在线、房间密钥一致且已更新至新版 UU Lite，然后点击「重新连接」。".to_string(),
                                )
                            };
                            let title = if clean_reason.starts_with("HOST_DISCONNECTED|") {
                                format!("已断开与 {peer_lbl_net} 的连接")
                            } else {
                                format!("无法连接到 {peer_lbl_net}")
                            };
                            let _ = proxy.send_event(ViewerEvent::RejectAlert {
                                title,
                                detail: detail.clone(),
                                hint,
                                can_watch,
                            });
                            // Park until user clicks "重新连接" or closes the window.
                            loop {
                                if stop_net.load(Ordering::Relaxed) {
                                    return;
                                }
                                tokio::select! {
                                    _ = retry_net.notified() => {
                                        attempt = 0;
                                        backoff_secs = 1;
                                        break;
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                                }
                            }
                            continue;
                        }
                        let was_fast = fast_reconnect_net.swap(false, Ordering::AcqRel)
                            || msg.contains("[FAST_RECONNECT]");
                        if was_fast {
                            attempt = 0;
                            backoff_secs = 1;
                            let _ = proxy.send_event(ViewerEvent::StickyToast(
                                "检测到链路波动/延迟跳升，正在快速重连最优路径...".into(),
                            ));
                            tokio::time::sleep(Duration::from_millis(260)).await;
                            continue;
                        }
                        // A healthy session must not inherit a previous cold start's backoff.
                        if session_start.elapsed() > Duration::from_secs(30) {
                            attempt = 0;
                            backoff_secs = 1;
                        }
                        attempt = attempt.saturating_add(1);
                        let toast_msg = if let Some(reason) = msg.strip_prefix("[P2P] ") {
                            format!("{reason}。仅直连，{backoff_secs} 秒后重试（第 {attempt} 次）")
                        } else if msg.contains(FIRST_FRAME_TIMEOUT_TAG) {
                            format!("未收到画面，{backoff_secs} 秒后重连。禁用显示器请勿创建虚拟屏，真正无屏请在连接前勾选。")
                        } else if msg.contains("[PRE_WELCOME]") {
                            format!(
                                "远端握手中断（请确认被控端已更新至最新版 UU Lite），{}秒后自动重连 (第{}次)...",
                                backoff_secs, attempt
                            )
                        } else {
                            format!(
                                "网络波动已断开，{}秒后自动重连 (第{}次)...",
                                backoff_secs, attempt
                            )
                        };
                        let _ = proxy.send_event(ViewerEvent::StickyToast(toast_msg));
                        for _ in 0..(backoff_secs * 10) {
                            if stop_net.load(Ordering::Relaxed) {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        backoff_secs = (backoff_secs * 2).min(if msg.starts_with("[P2P]") { 2 } else { 8 });
                    }
                }
            }
        });
    });

    // Local clipboard watcher for CF_HDROP, text and bitmap changes.
    // Routed over the lower-priority `bulk_tx` channel so screenshots/files never block clicks/keys/ACKs.
    let (paste_tx, paste_rx) = std::sync::mpsc::sync_channel::<u32>(2);
    let paste_seq = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let watch_paste = paste_seq.clone();
    let paste_bulk = bulk_tx.clone();
    let paste_ui = event_loop.create_proxy();
    let paste_control = view_only_flag.clone();
    std::thread::spawn(move || {
        while let Ok(seq) = paste_rx.recv() {
            if let Some(jpeg) = clipboard::read_image_jpeg()
                .filter(|_| clipboard::sequence() == seq && !paste_control.load(Ordering::Acquire)) {
                if paste_bulk.blocking_send(ControlMsg::PasteImage { jpeg }).is_ok() { continue; }
            }
            let _ = paste_ui.send_event(ViewerEvent::Toast("图片读取失败或剪贴板已变化，请重试".into()));
        }
    });
    let clip_tx = bulk_tx.clone();
    let text_tx = ctrl_tx.clone();
    let clip_files_cap_watch = host_clip_files_capable.clone();
    let clip_stop = stop_flag.clone();
    let clip_vo = view_only_flag.clone();
    let clip_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        let mut watch = clipboard::Watch::start();
        while !clip_stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(60));
            let Some((seq, change)) = watch.poll(!clip_vo.load(Ordering::Acquire), false) else {
                continue;
            };
            if clip_vo.load(Ordering::Acquire) { continue; }
            match change {
                clipboard::Change::Files(paths) => {
                    if !clip_files_cap_watch.load(Ordering::Acquire) {
                        let _ = clip_proxy.send_event(ViewerEvent::Toast(
                            "被控端版本低于 v3.9.9，暂不支持剪贴板传文件（可先拖拽或升级被控端）".into(),
                        ));
                    } else if let Some(files) =
                        clipboard::collect_clipboard_files(&paths, clipboard::MAX_CLIP_FILES_BYTES)
                    {
                        if seq != clipboard::sequence() || clip_vo.load(Ordering::Acquire) { continue; }
                        let total_sz: usize = files.iter().map(|(_, d)| d.len()).sum();
                        let label = if files.len() == 1 {
                            files[0].0.clone()
                        } else {
                            format!("{} 等 {} 个文件", files[0].0, files.len())
                        };
                        info!(
                            "viewer: sending {} local clipboard file(s) ({} bytes)",
                            files.len(),
                            total_sz
                        );
                        let _ = clip_proxy.send_event(ViewerEvent::Toast(format!(
                            "已同步剪贴板文件 {label} ({}) -> 远端直接 Ctrl+V 粘贴",
                            fmt_bytes_human(total_sz)
                        )));
                        if clip_tx.blocking_send(ControlMsg::ClipboardFiles { files }).is_err() {
                            break;
                        }
                    } else {
                        let _ = clip_proxy.send_event(ViewerEvent::Toast(
                            "剪贴板文件为空或超过 24MB 限制（大文件请用文件传输）".into(),
                        ));
                    }
                }
                clipboard::Change::Text(text) => {
                    // Keep short text ahead of the following Ctrl+V on the ordered input
                    // stream. Large payloads still use the paced transfer channel.
                    if text.len() <= 4096 {
                        if text_tx.send(ControlMsg::ClipboardText { text }).is_err() { break; }
                    } else if clip_tx.blocking_send(ControlMsg::ClipboardText { text }).is_err() {
                        break;
                    }
                }
                clipboard::Change::Image(jpeg) => {
                    if watch_paste.load(Ordering::Acquire) == seq { continue; }
                    if clip_tx.blocking_send(ControlMsg::ClipboardImage { jpeg }).is_err() { break; }
                }
            }
        }
    });

    let init_sz = window.inner_size();
    let mut win_w = init_sz.width.max(1);
    let mut win_h = init_sz.height.max(1);
    let mut src_w: u32 = opts.width;
    let mut src_h: u32 = opts.height;
    let mut last_mouse_send = Instant::now() - Duration::from_secs(1);
    let mut last_click_at = Instant::now() - Duration::from_secs(1);
    let mut pending_mouse: Option<(f32, f32)> = None;
    let mut last_cursor_norm: Option<(f32, f32)> = None;
    // Win32 clipboard ownership can be held by screenshot tools. Never wait
    // for it, decode images or stage incoming files on the window thread.
    // A single bounded writer keeps text, files and images in receive order.
    let (incoming_clip, clip_jobs) = std::sync::mpsc::sync_channel::<ViewerEvent>(3);
    let clip_notice = event_loop.create_proxy();
    let clip_closed = stop_flag.clone();
    let clip_read_only = view_only_flag.clone();
    std::thread::Builder::new().name("viewer-clipboard".into()).spawn(move || {
        while let Ok(job) = clip_jobs.recv() {
            if clip_closed.load(Ordering::Acquire) { break; }
            if clip_read_only.load(Ordering::Acquire) { continue; }
            match job {
                ViewerEvent::Clipboard(text) => {
                    match clipboard::write_text(&text) {
                        Ok(()) => {}
                        Err(e) => warn!("viewer: clipboard write failed: {e}"),
                    }
                }
                ViewerEvent::ClipboardImage(jpeg) => {
                    match clipboard::write_image_jpeg(&jpeg) {
                        Ok(()) => {}
                        Err(e) => warn!("viewer: clipboard image write failed: {e}"),
                    }
                }
                ViewerEvent::ClipboardFiles(files) => {
                    let label = if files.len() == 1 {
                        files[0].0.clone()
                    } else if !files.is_empty() {
                        format!("{} 等 {} 个文件", files[0].0, files.len())
                    } else {
                        String::new()
                    };
                    match clipboard::stage_clipboard_files(&files) {
                        Ok(paths) => {
                            match clipboard::write_file_paths(&paths) {
                                Ok(()) => {
                                    if !label.is_empty() {
                                        let _ = clip_notice.send_event(ViewerEvent::Toast(
                                            format!("远端文件 {label} 已写入剪贴板，本机直接 Ctrl+V 粘贴")
                                        ));
                                    }
                                }
                                Err(e) => warn!("viewer: CF_HDROP clipboard write failed: {e}"),
                            }
                        }
                        Err(e) => warn!("viewer: stage remote clipboard files failed: {e}"),
                    }
                }
                _ => unreachable!("only incoming clipboard jobs are queued"),
            }
        }
    })?;

    let mut pressed_keys: HashSet<(u16, u16)> = HashSet::new();
    let mut pressed_buttons: HashSet<u8> = HashSet::new();
    let mut is_fullscreen = false;
    let mut stretch = false;
    let mut always_on_top = false;
    let mut stats_mode: u8 = init_stats_mode;
    let mut menu_open = false;
    let mut files_open = false;
    let mut toast_open = true;
    let mut alert_open = false;
    let mut waiting_epoch: Option<u64> = None;
    let mut sticky_toast: Option<String> = Some(format!("正在连接远端主机 {init_peer_label}..."));
    let mut pending_alert: Option<(String, String, String, bool)> = None;
    let mut pending_toast: Option<String> = None;
    // WebView2 COM calls must not run before the HUD has finished navigation. Evaluating JS
    // during startup can re-enter the message pump and deadlock the UI thread, leaving the
    // window frozen on "正在连接..." while the network thread keeps working.
    let mut hud_loaded = false;
    let mut stats_loaded = false;
    let mut watch_loaded = false;
    let mut fs_hidden = false;
    let mut privacy_active = false;
    let mut opacity_pct: u8 = 100;
    let mut target_fps: u32 = opts.fps;
    let mut target_kbps: u32 = opts.kbps;
    let mut quality_mode: u8 = 0;
    let mut sharpness: u8 = opts.sharpness.min(3);
    let mut codec_pref_label = String::from("auto");
    let mut audio_vol: u32 = init_prefs.audio_vol.min(100);
    let mut audio_on = init_prefs.audio_on && audio_vol > 0;
    let mut audio_prefs_dirty = false;
    let mut last_prefs_save = Instant::now() - Duration::from_secs(1);
    let mut compat_gdi = false;
    let gain_path = viewer_prefs_path().with_file_name("mouse")
        .join(format!("peer-{}.json", viewer_target_mutex_key(target)));
    let mut mouse_gain = crate::remote_mouse::Gain::load(&gain_path);
    let mut pointer = crate::remote_mouse::Pointer::default();
    let mut fps_mouse = false;
    let mut auto_rel_mouse = false;
    let mut auto_rel_grabbed = false;
    let mut auto_rel_suppressed = false;
    let mut auto_rel_since = Instant::now();
    let mut auto_rel_moves: u32 = 0;
    let mut rel_acc_x: f64 = 0.0;
    let mut rel_acc_y: f64 = 0.0;
    let mut last_rel_send = Instant::now() - Duration::from_secs(1);
    let mut grab_keys = true;
    let mut gamepad_on = false;
    let mut encoder_reports = false;
    let mut active_codec = VideoCodec::TileJpeg;
    let mut active_backend = None;
    let mut diag_samples = std::collections::VecDeque::<SessionDiagSample>::with_capacity(45);
    let mut last_diag_sample = None::<Instant>;
    let mut last_peer_telemetry = None::<Instant>;
    let mut host_tel = HostTelemetry {
        target_fps: opts.fps,
        target_kbps: opts.kbps,
        is_dxgi: true,
        ..Default::default()
    };
    let mut top_inset_px: u32 = init_top_inset;
    let mut remote_host_name = init_peer_label;
    let mut link_mode_label = uu_proto::classify_link_addr(&target).to_string();
    let mut image_paste_down = false;
    let mut mod_ctrl = false;
    let mut mod_alt = false;
    let mut mod_shift = false;
    let mut last_present = None::<Instant>;
    let mut present_gaps = std::collections::VecDeque::<u32>::with_capacity(512);
    let mut hud_stats = HudStats {
        w: opts.width,
        h: opts.height,
        fps: 0,
        kbps: 0,
        rtt: -1,
        jitter: 0.0,
        age_ms: 0,
        dec_ms: 0.0,
        pres_ms: 0.0,
        gap_ms: [0; 2],
        local_drops: 0,
        decode_wait_ms: 0,
        elapsed: 0,
        d3d: d3d_presenter.is_some(),
    };
    let mut cached_displays: Option<(Vec<DisplayInfo>, u32)> = None;
    let mut sb_nv12_scratch: Vec<u8> = Vec::new();
    let mut view_only = opts.view_only;
    let mut watch_zoom: f32 = 1.0;
    let mut watch_pan_x: f32 = 0.5;
    let mut watch_pan_y: f32 = 0.5;
    let mut rc_visible = false;
    let mut rc_shape: u8 = CURSOR_ARROW;
    let mut rc_x: f32 = 0.5;
    let mut rc_y: f32 = 0.5;
    let mut last_rc_at = Instant::now() - Duration::from_secs(10);

    macro_rules! sync_remote_cursor {
        () => {
            if let Some(ref mut rco) = remote_cursor_ov {
                let (mapped_x, mapped_y, in_view) = if watch_zoom > 1.001 {
                    let half = 0.5 / watch_zoom;
                    let cx = watch_pan_x.clamp(half, 1.0 - half);
                    let cy = watch_pan_y.clamp(half, 1.0 - half);
                    let span = 1.0 / watch_zoom;
                    let mx = (rc_x - (cx - half)) / span;
                    let my = (rc_y - (cy - half)) / span;
                    (mx, my, (0.0..=1.0).contains(&mx) && (0.0..=1.0).contains(&my))
                } else {
                    (rc_x, rc_y, true)
                };
                rco.update(
                    &window,
                    view_only && rc_visible && in_view && !menu_open && !files_open && !alert_open,
                    rc_shape,
                    mapped_x,
                    mapped_y,
                    src_w,
                    src_h,
                    win_w,
                    win_h,
                    top_inset_px,
                    stretch,
                );
            }
        };
    }

    macro_rules! sync_watch_overlay {
        () => {
            if watch_loaded {
                if let Some(ref wov) = watch_ov {
                wov.sync(
                    &window,
                    view_only && !menu_open && !files_open && !alert_open,
                    src_w,
                    src_h,
                    win_w,
                    win_h,
                    top_inset_px,
                    stretch,
                    watch_zoom,
                    watch_pan_x,
                    watch_pan_y,
                );
                }
            }
        };
    }

    macro_rules! reset_watch_view {
        () => {{
            watch_zoom = 1.0;
            watch_pan_x = 0.5;
            watch_pan_y = 0.5;
            if let Some(ref mut d3d) = d3d_presenter {
                d3d.set_view_transform(1.0, 0.5, 0.5);
            }
            if let Some(ref wov) = watch_ov {
                wov.clear_strokes();
            }
            let _ = ctrl_tx.send(ControlMsg::WatchAnnotation {
                points: Vec::new(),
                color: 0,
                width: 0,
                fade_ms: 0,
                clear: true,
            });
        }};
    }

    macro_rules! cur_layout {
        () => {
            HudLayout {
                fullscreen: is_fullscreen,
                fs_hidden,
                menu_open,
                files_open,
                view_only,
                toast_open,
                connection_open: sticky_toast.is_some(),
                alert_open,
            }
        };
    }

    macro_rules! push_hud {
        () => {
            grab_sys_keys_flag.store(grab_keys && !menu_open && !files_open, Ordering::Release);
            if hud_loaded {
                if let Some(ref h_ui) = hud {
                let c_lbl = codec_detail_label(active_codec, active_backend);
                h_ui.push_state(HudStatePush {
                    host: &remote_host_name,
                    codec: &c_lbl,
                    codec_pref: &codec_pref_label,
                    lossless_available: encoder_reports && !view_only
                        && (link_mode_label.contains("局域网") || link_mode_label == "本机回环"),
                    stats: hud_stats,
                    stretch,
                    view_only,
                    fullscreen: is_fullscreen,
                    always_on_top,
                    stats_mode,
                    menu_open,
                    files_open,
                    fs_hidden,
                    privacy: privacy_active,
                    opacity: opacity_pct,
                    target_fps,
                    target_kbps,
                    quality_mode,
                    sharpness,
                    audio_on,
                    audio_vol,
                    compat_gdi,
                    fps_mouse,
                    mouse_gain,
                    grab_keys,
                    gamepad_on,
                });
                }
            }
        };
    }

    macro_rules! push_stats {
        () => {
            if stats_loaded {
                if let Some(ref ov) = stats_ov {
                let cas_on = d3d_presenter
                    .as_ref()
                    .map(|d| d.cas_active())
                    .unwrap_or(false);
                ov.push_stats(
                    stats_mode,
                    hud_stats,
                    &host_tel,
                    active_codec,
                    active_backend,
                    privacy_active,
                    cas_on,
                    &link_mode_label,
                );
                }
            }
        };
    }

    if let Some(ref h_ui) = hud {
        h_ui.reposition(&window, cur_layout!());
    }
    // Deliberately do NOT evaluate_script here (before event_loop.run). The HUD sends
    // "hud_ready" from the page itself; that handler performs the first state push safely.

    info!("viewer startup event_loop");
    event_loop.run(move |event, _, control_flow| {
        let _keep_window = &window;
        let _keep_single_instance = &single_instance_guard;
        let _keep_timer = &_timer_guard;
        if fps_mouse || auto_rel_mouse || view_only || menu_open || files_open || alert_open {
            pointer.reset();
        }
        let has_pending_rel = (fps_mouse || auto_rel_mouse)
            && (rel_acc_x.abs() >= 100.0 || rel_acc_y.abs() >= 100.0);
        if has_pending_rel || pending_mouse.is_some() {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(4));
        } else if audio_prefs_dirty {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(180));
        } else if dirty.load(Ordering::Acquire) {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(2));
        } else {
            *control_flow = ControlFlow::Wait;
        }

        macro_rules! flush_rel_mouse {
            ($force:expr) => {{
                if (rel_acc_x.abs() >= 100.0 || rel_acc_y.abs() >= 100.0)
                    && ($force || last_rel_send.elapsed() >= Duration::from_millis(4))
                {
                    let rx = crate::remote_mouse::take_counts(&mut rel_acc_x);
                    let ry = crate::remote_mouse::take_counts(&mut rel_acc_y);
                    last_rel_send = Instant::now();
                    send_mouse_rel_fast(&active_conn, &ctrl_tx, rx, ry);
                }
            }};
        }

        macro_rules! release_auto_rel_mouse {
            ($warp:expr) => {{
                if auto_rel_mouse {
                    let was_grabbed = auto_rel_grabbed;
                    auto_rel_mouse = false;
                    auto_rel_grabbed = false;
                    auto_rel_moves = 0;
                    rel_acc_x = 0.0;
                    rel_acc_y = 0.0;
                    if !fps_mouse {
                        if was_grabbed {
                            unclip_cursor();
                            let _ = window.set_cursor_grab(false);
                        }
                        window.set_cursor_visible(true);
                        if $warp
                            && was_grabbed
                            && rc_visible
                            && last_rc_at.elapsed() < Duration::from_millis(600)
                            && viewer_focused_flag.load(Ordering::Relaxed)
                        {
                            warp_local_cursor_to_norm(
                                &window,
                                rc_x,
                                rc_y,
                                src_w,
                                src_h,
                                win_w,
                                win_h,
                                top_inset_px,
                                stretch,
                            );
                        }
                    }
                }
            }};
        }

        macro_rules! release_all_rel_mouse {
            () => {{
                let was_grabbed = fps_mouse || auto_rel_grabbed;
                let was_rel = fps_mouse || auto_rel_mouse;
                fps_mouse = false;
                auto_rel_mouse = false;
                auto_rel_grabbed = false;
                auto_rel_moves = 0;
                rel_acc_x = 0.0;
                rel_acc_y = 0.0;
                if was_grabbed {
                    unclip_cursor();
                    let _ = window.set_cursor_grab(false);
                }
                if was_rel {
                    window.set_cursor_visible(true);
                }
            }};
        }

        macro_rules! present_latest {
            () => {{
                let t_pres = Instant::now();
                let sz = window.inner_size();
                let (dst_w, dst_h) = (sz.width.max(2), sz.height.max(2));
                win_w = dst_w;
                win_h = dst_h;

                // Fast lock-free GPU path: clone the lightweight COM ID3D11Texture2D handle
                // under a ~10ns lock and drop `fb` immediately so the decode thread NEVER stalls.
                let mut presented_epoch = None;
                let gpu_fast: Option<(uu_media::d3d11_present::DecodedGpuFrame, u64)> =
                    if d3d_presenter.is_some() {
                        fb.try_lock().ok().and_then(|g| match &g.fmt {
                            FrameFormat::GpuNv12(gf) => Some((gf.clone(), g.epoch)),
                            _ => None,
                        })
                    } else {
                        None
                    };

                if let Some((gf, frame_epoch)) = gpu_fast {
                    src_w = gf.width;
                    src_h = gf.height;
                    let mut d3d_failed = false;
                    if let Some(ref mut d3d) = d3d_presenter {
                        let mut res = d3d
                            .resize(dst_w, dst_h)
                            .and_then(|_| d3d.present_gpu_nv12(&gf));
                        if res.is_ok() {
                            presented_epoch = Some(frame_epoch);
                        }
                        if let Err(ref first_err) = res {
                            warn!("viewer: D3D11 GPU present error ({first_err}), attempting GPU recovery");
                            #[cfg(windows)]
                            {
                                use tao::platform::windows::WindowExtWindows;
                                if let Ok(mut fresh) =
                                    D3d11Presenter::new(window.hwnd(), dst_w, dst_h)
                                {
                                    fresh.set_top_inset(top_inset_px);
                                    fresh.set_stretch(stretch);
                                    fresh.set_sharpness(sharpness);
                                    fresh.set_view_transform(watch_zoom, watch_pan_x, watch_pan_y);
                                    res = fresh.clear_dark();
                                    if res.is_ok() {
                                        *d3d = fresh;
                                        info!("viewer: recovered D3D11 SwapChain presenter");
                                    }
                                }
                            }
                        }
                        if let Err(e) = res {
                            warn!(
                                "viewer: D3D11 recovery failed ({e}), switching permanently to softbuffer"
                            );
                            d3d_failed = true;
                        } else {
                            present_us_acc
                                .fetch_add(t_pres.elapsed().as_micros() as u64, Ordering::Relaxed);
                            present_cnt.fetch_add(1, Ordering::Relaxed);
                            record_present(&mut last_present, &mut present_gaps);
                        }
                    }
                    if d3d_failed {
                        d3d_presenter = None;
                        use_d3d_flag.store(false, Ordering::Release);
                        if sb_fallback.is_none() {
                            if let Ok(ctx) = softbuffer::Context::new(window.clone()) {
                                if let Ok(surf) = softbuffer::Surface::new(&ctx, window.clone()) {
                                    sb_fallback = Some((ctx, surf));
                                }
                            }
                        }
                    }
                } else if let Ok(guard) = fb.try_lock() {
                    let has_frame = guard.dimensions().is_some();
                    if let Some((fw, fh)) = guard.dimensions() {
                        src_w = fw;
                        src_h = fh;
                    }

                    let mut d3d_failed = false;
                    if let Some(ref mut d3d) = d3d_presenter {
                        let mut res = d3d.resize(dst_w, dst_h).and_then(|_| match &guard.fmt {
                            FrameFormat::GpuNv12(gf) => d3d.present_gpu_nv12(gf),
                            FrameFormat::Nv12 {
                                width,
                                height,
                                stride,
                            } => d3d.present_nv12(&guard.data, *width, *height, *stride),
                            FrameFormat::Bgra { width, height } => {
                                d3d.present_bgra(&guard.data, *width, *height)
                            }
                            FrameFormat::Empty => d3d.clear_dark(),
                        });

                        // The recovery path below may only clear the swap chain, so only a
                        // successfully submitted nonempty frame can finish connection setup.
                        if has_frame && res.is_ok() {
                            presented_epoch = Some(guard.epoch);
                        }
                        // Self-heal once on GPU reset / device lost before falling back to softbuffer.
                        if let Err(ref first_err) = res {
                            warn!("viewer: D3D11 present error ({first_err}), attempting GPU recovery");
                            #[cfg(windows)]
                            {
                                use tao::platform::windows::WindowExtWindows;
                                if let Ok(mut fresh) =
                                    D3d11Presenter::new(window.hwnd(), dst_w, dst_h)
                                {
                                    fresh.set_top_inset(top_inset_px);
                                    fresh.set_stretch(stretch);
                                    fresh.set_sharpness(sharpness);
                                    fresh.set_view_transform(watch_zoom, watch_pan_x, watch_pan_y);
                                    res = match &guard.fmt {
                                        FrameFormat::GpuNv12(_) => fresh.clear_dark(),
                                        FrameFormat::Nv12 {
                                            width,
                                            height,
                                            stride,
                                        } => fresh.present_nv12(
                                            &guard.data,
                                            *width,
                                            *height,
                                            *stride,
                                        ),
                                        FrameFormat::Bgra { width, height } => {
                                            fresh.present_bgra(&guard.data, *width, *height)
                                        }
                                        FrameFormat::Empty => fresh.clear_dark(),
                                    };
                                    if res.is_ok() {
                                        *d3d = fresh;
                                        info!("viewer: recovered D3D11 SwapChain presenter");
                                    }
                                }
                            }
                        }

                        if let Err(e) = res {
                            warn!(
                                "viewer: D3D11 recovery failed ({e}), switching permanently to softbuffer"
                            );
                            d3d_failed = true;
                        } else {
                            present_us_acc
                                .fetch_add(t_pres.elapsed().as_micros() as u64, Ordering::Relaxed);
                            present_cnt.fetch_add(1, Ordering::Relaxed);
                            record_present(&mut last_present, &mut present_gaps);
                        }
                    }

                    if d3d_failed {
                        d3d_presenter = None;
                        use_d3d_flag.store(false, Ordering::Release);
                        if sb_fallback.is_none() {
                            if let Ok(ctx) = softbuffer::Context::new(window.clone()) {
                                if let Ok(surf) = softbuffer::Surface::new(&ctx, window.clone()) {
                                    sb_fallback = Some((ctx, surf));
                                }
                            }
                        }
                    }

                    if d3d_presenter.is_none() {
                        if let Some((_, ref mut surface)) = sb_fallback {
                            if let (Some(nw), Some(nh)) =
                                (NonZeroU32::new(dst_w), NonZeroU32::new(dst_h))
                            {
                                let _ = surface.resize(nw, nh);
                                if let Ok(mut buf) = surface.buffer_mut() {
                                    let bgra_view: Option<(&[u8], usize, usize)> = match &guard.fmt {
                                        FrameFormat::Bgra { width, height } => {
                                            Some((&guard.data, *width as usize, *height as usize))
                                        }
                                        FrameFormat::Nv12 {
                                            width,
                                            height,
                                            stride,
                                        } => {
                                            uu_media::mf_codec::nv12_to_bgra_strided(
                                                &guard.data,
                                                *width as usize,
                                                *height as usize,
                                                *stride,
                                                &mut sb_nv12_scratch,
                                            );
                                            Some((
                                                &sb_nv12_scratch,
                                                *width as usize,
                                                *height as usize,
                                            ))
                                        }
                                        FrameFormat::GpuNv12(_) | FrameFormat::Empty => None,
                                    };

                                    let mut rendered_frame = false;
                                    buf.fill(0x000D_111A);
                                    if let Some((data, sw, sh)) = bgra_view {
                                        if sw > 0 && sh > 0 && data.len() >= sw * sh * 4 {
                                            rendered_frame = true;
                                            let inset = top_inset_px.min(dst_h.saturating_sub(1));
                                            let avail_h = dst_h.saturating_sub(inset).max(1);
                                            let (vx, vy, vw, vh) = if stretch {
                                                (0, 0, dst_w as i32, avail_h as i32)
                                            } else {
                                                fit_viewport(sw as u32, sh as u32, dst_w, avail_h)
                                            };
                                            let (vx, vy, vw, vh) = (
                                                vx as usize,
                                                (vy + inset as i32) as usize,
                                                vw as usize,
                                                vh as usize,
                                            );
                                            let dw = dst_w as usize;
                                            for y in 0..vh {
                                                let sy = (y * sh) / vh;
                                                let src_row = sy * sw * 4;
                                                let dst_row = (vy + y) * dw + vx;
                                                for x in 0..vw {
                                                    let sx = (x * sw) / vw;
                                                    let p = src_row + sx * 4;
                                                    let b = data[p] as u32;
                                                    let g = data[p + 1] as u32;
                                                    let r = data[p + 2] as u32;
                                                    buf[dst_row + x] = (r << 16) | (g << 8) | b;
                                                }
                                            }
                                        }
                                    }
                                    if buf.present().is_ok() && rendered_frame {
                                        presented_epoch = Some(guard.epoch);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Never drop a frame due to transient lock contention; retry next tick.
                    dirty.store(true, Ordering::Release);
                }
                // A repaint of the last session (or clearing the back buffer) is not
                // evidence that the new connection has produced a desktop.
                if let Some(epoch) = presented_epoch.filter(|&epoch| Some(epoch) == waiting_epoch) {
                    first_presented_epoch.store(epoch, Ordering::Release);
                    waiting_epoch = None;
                    set_viewer_phase(&window, ViewerPhase::Connected);
                    window.set_title(&format!("UU Lite 远程 - {remote_host_name}"));
                    sticky_toast = None;
                    pending_toast = None;
                    pending_alert = None;
                    toast_open = false;
                    alert_open = false;
                    if hud_loaded {
                        if let Some(ref h_ui) = hud {
                            h_ui.show_toast("");
                            h_ui.show_alert("", "", "", false);
                            h_ui.reposition(&window, cur_layout!());
                        }
                    }
                    sync_watch_overlay!();
                }
            }};
        }

        match event {
            Event::NewEvents(_) | Event::MainEventsCleared => {
                if !view_only {
                    if (fps_mouse || auto_rel_mouse)
                        && !menu_open
                        && !files_open
                        && viewer_focused_flag.load(Ordering::Relaxed)
                    {
                        flush_rel_mouse!(false);
                    }
                    if let Some((nx, ny)) = pending_mouse {
                        let dragging = !pressed_buttons.is_empty()
                            || last_click_at.elapsed() < Duration::from_millis(40);
                        // Keep full 250Hz (4ms) on LAN / Direct IPv6 & during active drags;
                        // over EasyTier userspace overlay tunnels, pace idle hover at 125Hz (8ms)
                        // so 250 pkt/s hover datagrams don't bloat smoltcp alongside video & FrameAcks.
                        let is_overlay = link_mode_label.contains("EasyTier")
                            || link_mode_label.contains("中继");
                        let cadence = if !dragging && is_overlay {
                            Duration::from_millis(8)
                        } else {
                            Duration::from_millis(4)
                        };
                        if last_mouse_send.elapsed() >= cadence {
                            last_mouse_send = Instant::now();
                            pending_mouse = None;
                            if dragging {
                                if !pressed_buttons.is_empty()
                                    && host_drag_capable.load(Ordering::Acquire)
                                {
                                    send_mouse_drag_fast(&active_conn, &ctrl_tx, nx, ny);
                                } else {
                                    let _ = ctrl_tx.send(ControlMsg::MouseMove { x: nx, y: ny });
                                }
                            } else {
                                send_mouse_move_fast(&active_conn, &ctrl_tx, nx, ny);
                            }
                        }
                    }
                } else {
                    pending_mouse = None;
                    rel_acc_x = 0.0;
                    rel_acc_y = 0.0;
                }
                if audio_prefs_dirty && last_prefs_save.elapsed() >= Duration::from_millis(180) {
                    save_viewer_prefs(audio_vol, audio_on);
                    audio_prefs_dirty = false;
                    last_prefs_save = Instant::now();
                }
                if dirty.swap(false, Ordering::AcqRel) {
                    redraw_queued.store(false, Ordering::Release);
                    if d3d_presenter.is_some() {
                        present_latest!();
                    } else {
                        window.request_redraw();
                    }
                }
            }
            Event::UserEvent(ev) => match ev {
                ViewerEvent::FrameReady => {
                    redraw_queued.store(false, Ordering::Release);
                    if dirty.swap(false, Ordering::AcqRel) {
                        // Present directly onto the D3D11 SwapChain without waiting for low-priority
                        // Win32 WM_PAINT, preventing 500-1000Hz WM_MOUSEMOVE from starving video frames!
                        if d3d_presenter.is_some() {
                            present_latest!();
                        } else {
                            window.request_redraw();
                        }
                    }
                }
                ViewerEvent::AwaitingFrame { epoch, host } => {
                    encoder_reports = false;
                    waiting_epoch = Some(epoch);
                    set_viewer_phase(&window, ViewerPhase::WaitingForFrame);
                    if !host.is_empty() {
                        remote_host_name = host;
                    }
                    window.set_title(&format!("UU Lite 远程 - 正在等待桌面画面 {remote_host_name}"));
                    let text = "握手完成，正在等待桌面画面…";
                    sticky_toast = Some(text.into());
                    pending_toast = None;
                    toast_open = true;
                    if hud_loaded {
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                            h_ui.show_toast_sticky(text, true);
                        }
                    }
                    push_hud!();
                    // If the UI already painted an immediate frame before processing this
                    // state event, paint again so a stationary desktop can become ready.
                    window.request_redraw();
                }
                ViewerEvent::LinkMode(mode) => {
                    last_present = None;
                    present_gaps.clear();
                    if !mode.is_empty() {
                        link_mode_label = mode;
                        push_stats!();
                    }
                }
                ViewerEvent::CodecInfo(c, b) => {
                    active_codec = c;
                    active_backend = b;
                    push_hud!();
                    push_stats!();
                }
                ViewerEvent::EncoderReport(codec, backend) => {
                    let first_report = !encoder_reports;
                    encoder_reports = true;
                    if active_codec == codec && (first_report || active_backend != Some(backend)) {
                        active_backend = Some(backend);
                        push_hud!();
                        push_stats!();
                    }
                }
                ViewerEvent::StatsReady => {
                    stats_loaded = true;
                    if let Some(ref ov) = stats_ov {
                        ov.ready.store(true, Ordering::Release);
                    }
                    push_stats!();
                }
                ViewerEvent::Geometry(w, h) => {
                    if w > 0 && h > 0 {
                        let changed = src_w != w || src_h != h;
                        src_w = w;
                        src_h = h;
                        hud_stats.w = w;
                        hud_stats.h = h;
                        push_hud!();
                        push_stats!();
                        if changed {
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            window.request_redraw();
                        }
                    }
                }
                ViewerEvent::Stats(st) => {
                    hud_stats = st;
                    if present_gaps.len() >= 100 && st.d3d {
                        let mut gaps: Vec<_> = present_gaps.iter().copied().collect();
                        gaps.sort_unstable();
                        hud_stats.gap_ms = [95, 99].map(|p| {
                            (gaps[(gaps.len() * p).div_ceil(100) - 1] + 500) / 1000
                        });
                    }
                    if last_diag_sample.map_or(true, |at| at.elapsed() >= Duration::from_millis(800)) {
                        last_diag_sample = Some(Instant::now());
                        let fresh_tel = last_peer_telemetry
                            .filter(|at| at.elapsed() < Duration::from_secs(4))
                            .map(|_| &host_tel);
                        if diag_samples.len() == 45 {
                            diag_samples.pop_front();
                        }
                        diag_samples.push_back(session_diag_sample(hud_stats, fresh_tel));
                        if menu_open {
                            if let Some(ref h_ui) = hud {
                                h_ui.push_session_diag(&diag_samples);
                            }
                        }
                    }
                    push_hud!();
                    push_stats!();
                }
                ViewerEvent::HostTelemetry(tel) => {
                    last_peer_telemetry = Some(Instant::now());
                    privacy_active = tel.privacy_active;
                    compat_gdi = tel.black_screen_guard;
                    if tel.target_fps > 0 {
                        target_fps = tel.target_fps;
                    }
                    if tel.target_kbps > 0 {
                        target_kbps = tel.target_kbps;
                    }
                    quality_mode = tel.quality_mode;
                    host_tel = tel;
                    push_hud!();
                    push_stats!();
                }
                ViewerEvent::DisplayList {
                    displays,
                    active_index,
                } => {
                    if let Some((ref previous, previous_index)) = cached_displays {
                        if confirmed_monitor_changed(previous, previous_index, &displays, active_index) {
                            if let Some(ref watch) = watch_ov {
                                // Previous strokes belong to a different desktop image.
                                // Do not broadcast a remote clear for a local display change.
                                watch.clear_strokes();
                            }
                        }
                    }
                    cached_displays = Some((displays.clone(), active_index));
                    if let Some(ref h_ui) = hud {
                        h_ui.push_displays(&displays, active_index);
                    }
                }
                ViewerEvent::CursorShape(shape) => {
                    rc_shape = shape;
                    if view_only {
                        release_all_rel_mouse!();
                        window.set_cursor_visible(true);
                        window.set_cursor_icon(CursorIcon::Default);
                        sync_remote_cursor!();
                    } else if !fps_mouse {
                        if shape == CURSOR_HIDDEN {
                            if !auto_rel_suppressed
                                && !menu_open
                                && !files_open
                                && viewer_focused_flag.load(Ordering::Relaxed)
                            {
                                if !auto_rel_mouse {
                                    auto_rel_mouse = true;
                                    auto_rel_grabbed = false;
                                    auto_rel_since = Instant::now();
                                    auto_rel_moves = 0;
                                    rel_acc_x = 0.0;
                                    rel_acc_y = 0.0;
                                    pending_mouse = None;
                                }
                                window.set_cursor_visible(false);
                            }
                        } else {
                            auto_rel_suppressed = false;
                            release_auto_rel_mouse!(true);
                            window.set_cursor_visible(true);
                            window.set_cursor_icon(map_cursor_shape(shape));
                        }
                    }
                }
                ViewerEvent::RemoteCursor {
                    visible,
                    shape,
                    x,
                    y,
                } => {
                    rc_visible = visible;
                    rc_shape = shape;
                    rc_x = x;
                    rc_y = y;
                    if visible {
                        last_rc_at = Instant::now();
                    }
                    sync_remote_cursor!();
                }
                ViewerEvent::GamepadStatus(on) => {
                    gamepad_on = on;
                    toast_open = true;
                    if let Some(ref h_ui) = hud {
                        h_ui.reposition(&window, cur_layout!());
                        h_ui.show_toast(if on {
                            "已检测到本地 XInput 手柄，自动透传至远端"
                        } else {
                            "本地手柄已断开"
                        });
                    }
                    push_hud!();
                }
                ViewerEvent::PrivacyState { enabled, error } => {
                    privacy_active = enabled;
                    host_tel.privacy_active = enabled;
                    let msg = if let Some(err) = error {
                        format!("隐私屏开启失败：{err}")
                    } else if enabled {
                        "隐私屏已开启（被控端物理黑屏，远控穿透可见）".to_string()
                    } else {
                        "隐私屏已关闭".to_string()
                    };
                    toast_open = true;
                    if let Some(ref h_ui) = hud {
                        h_ui.reposition(&window, cur_layout!());
                        h_ui.show_toast(&msg);
                    }
                    push_hud!();
                    push_stats!();
                }
                ViewerEvent::FileList {
                    rel_path,
                    entries,
                    error,
                } => {
                    if let Some(ref h_ui) = hud {
                        h_ui.push_file_list(&rel_path, &entries, error.as_deref());
                    }
                }
                #[cfg(windows)]
                ViewerEvent::GrabbedKey { vk, scan, down } => {
                    if down {
                        if view_only || !grab_keys || menu_open || files_open
                            || !viewer_focused_flag.load(Ordering::Acquire) { return; }
                        pressed_keys.insert((vk, scan));
                    } else if !pressed_keys.remove(&(vk, scan)) {
                        return;
                    }
                    let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down });
                }
                #[cfg(windows)]
                ViewerEvent::RemoteScreenshot => {
                    use tao::platform::windows::WindowExtWindows;
                    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
                    if !view_only && grab_keys && !menu_open && !files_open && viewer_focused_flag.load(Ordering::Acquire)
                        && unsafe { GetForegroundWindow() as isize } == window.hwnd()
                        && !pressed_keys.contains(&(0x41, 0x1e))
                    {
                        // The hook can run before Tao dispatches the modifier events.
                        // Pair only missing modifiers, leaving real held keys untouched.
                        let ctrl = !pressed_keys.iter().any(|&(vk, _)| matches!(vk, 0xa2 | 0xa3));
                        let alt = !pressed_keys.iter().any(|&(vk, _)| matches!(vk, 0xa4 | 0xa5));
                        let key = |vk, scan, down| {
                            let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down });
                        };
                        if ctrl { key(0xa2, 0x1d, true); }
                        if alt { key(0xa4, 0x38, true); }
                        key(0x41, 0x1e, true);
                        key(0x41, 0x1e, false);
                        if alt { key(0xa4, 0x38, false); }
                        if ctrl { key(0xa2, 0x1d, false); }
                    }
                }
                ViewerEvent::Toast(msg) => {
                    if sticky_toast.is_some() {
                        return;
                    }
                    toast_open = !msg.is_empty();
                    if hud_loaded {
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                            h_ui.show_toast(&msg);
                        }
                    } else {
                        pending_toast = Some(msg);
                    }
                }
                ViewerEvent::StickyToast(msg) => {
                    last_peer_telemetry = None;
                    waiting_epoch = None;
                    set_viewer_phase(&window, ViewerPhase::Reconnecting);
                    window.set_title("UU Lite 远程 - 正在重连…");
                    if msg.is_empty() {
                        sticky_toast = None;
                        toast_open = false;
                        if hud_loaded {
                            if let Some(ref h_ui) = hud {
                                h_ui.show_toast("");
                                h_ui.reposition(&window, cur_layout!());
                            }
                        }
                    } else {
                        sticky_toast = Some(msg.clone());
                        toast_open = true;
                        if hud_loaded {
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast_sticky(&msg, true);
                            }
                        }
                    }
                }
                ViewerEvent::RejectAlert {
                    title,
                    detail,
                    hint,
                    can_watch,
                } => {
                    waiting_epoch = None;
                    set_viewer_phase(&window, ViewerPhase::Failed);
                    sticky_toast = None;
                    toast_open = false;
                    alert_open = true;
                    window.set_title(&format!("UU Lite 远程 - {title}"));
                    pending_alert = Some((title.clone(), detail.clone(), hint.clone(), can_watch));
                    if hud_loaded {
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                            h_ui.show_alert(&title, &detail, &hint, can_watch);
                        }
                    }
                    sync_watch_overlay!();
                }
                ViewerEvent::WatchAction(wmsg) => match wmsg.action.as_str() {
                    "watch_ready" => {
                        watch_loaded = true;
                        if let Some(ref wov) = watch_ov {
                            wov.ready.store(true, Ordering::Release);
                        }
                        sync_watch_overlay!();
                    }
                    "watch_transform" if view_only => {
                        watch_zoom = if wmsg.zoom.is_finite() {
                            wmsg.zoom.clamp(1.0, 4.0)
                        } else {
                            1.0
                        };
                        let half = 0.5 / watch_zoom;
                        watch_pan_x = if wmsg.pan_x.is_finite() {
                            wmsg.pan_x.clamp(half, 1.0 - half)
                        } else {
                            0.5
                        };
                        watch_pan_y = if wmsg.pan_y.is_finite() {
                            wmsg.pan_y.clamp(half, 1.0 - half)
                        } else {
                            0.5
                        };
                        if let Some(ref mut d3d) = d3d_presenter {
                            d3d.set_view_transform(watch_zoom, watch_pan_x, watch_pan_y);
                        }
                        sync_remote_cursor!();
                        if d3d_presenter.is_some() {
                            present_latest!();
                        } else {
                            window.request_redraw();
                        }
                    }
                    "watch_stroke" if view_only => {
                        let pts: Vec<(f32, f32)> = wmsg
                            .points
                            .into_iter()
                            .take(512)
                            .map(|p| (p[0].clamp(0.0, 1.0), p[1].clamp(0.0, 1.0)))
                            .collect();
                        if !pts.is_empty() {
                            let _ = ctrl_tx.send(ControlMsg::WatchAnnotation {
                                points: pts,
                                color: if wmsg.color == 0 { 0xFFEF4444 } else { wmsg.color },
                                width: wmsg.width.clamp(1, 24),
                                fade_ms: wmsg.fade_ms.min(30_000),
                                clear: false,
                            });
                        }
                    }
                    "watch_clear" => {
                        let _ = ctrl_tx.send(ControlMsg::WatchAnnotation {
                            points: Vec::new(),
                            color: 0,
                            width: 0,
                            fade_ms: 0,
                            clear: true,
                        });
                    }
                    "watch_shortcut" => match wmsg.key.as_str() {
                        "toggle_view" => {
                            let _ = ctrl_tx.send(ControlMsg::SetControlMode {
                                want_control: true,
                            });
                        }
                        "cycle_stats" => {
                            stats_mode = match stats_mode {
                                1 => 2,
                                2 => 0,
                                _ => 1,
                            };
                            if let Some(ref ov) = stats_ov {
                                ov.reposition(&window, stats_mode);
                            }
                            push_hud!();
                            push_stats!();
                        }
                        "fullscreen" => {
                            let _ = proxy_ev
                                .send_event(ViewerEvent::HudAction("fullscreen".into(), String::new()));
                        }
                        _ => {}
                    },
                    _ => {}
                },
                ViewerEvent::ControlModeResult {
                    controlling,
                    holder,
                } => {
                    mode_switch_ms.store(now_us() / 1000, Ordering::Relaxed);
                    view_only = !controlling;
                    view_only_flag.store(view_only, Ordering::Release);
                    publish_viewer_view_only(&window, view_only);
                    #[cfg(windows)]
                    {
                        use tao::platform::windows::WindowExtWindows;
                        set_window_ime_suppressed(window.hwnd(), !view_only);
                    }
                    if view_only {
                        pending_mouse = None;
                        release_all_rel_mouse!();
                        release_mouse_capture(&window);
                        window.set_cursor_visible(true);
                        window.set_cursor_icon(CursorIcon::Default);
                        for (vk, scan) in pressed_keys.drain() {
                            let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down: false });
                        }
                        for button in pressed_buttons.drain() {
                            let _ = ctrl_tx.send(ControlMsg::MouseButton { button, down: false });
                        }
                    } else {
                        reset_watch_view!();
                        if d3d_presenter.is_some() {
                            present_latest!();
                        }
                    }
                    let note = if controlling {
                        "已切换为远程控制模式".to_string()
                    } else if let Some(h) = holder.filter(|s| !s.trim().is_empty()) {
                        format!("主机正由「{h}」控制中，当前仅支持观看模式（不可同时双控）")
                    } else {
                        "已切换为观看模式（已释放控制权）".to_string()
                    };
                    toast_open = true;
                    if let Some(ref h_ui) = hud {
                        h_ui.reposition(&window, cur_layout!());
                        h_ui.show_toast(&note);
                    }
                    sync_remote_cursor!();
                    sync_watch_overlay!();
                    push_hud!();
                }
                ViewerEvent::HudAction(action, arg) => {
                    let mut refocus_viewer = true;
                    if view_only
                        && matches!(
                            action.as_str(),
                            "toggle_privacy" | "host_action" | "combo"
                        )
                    {
                        toast_open = true;
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                            h_ui.show_toast(
                                "当前为观看模式，该控制操作需按 Alt+Shift+V 切换控制模式",
                            );
                        }
                        push_hud!();
                        return;
                    }
                    match action.as_str() {
                        "diag_refresh" if menu_open => {
                            if let Some(ref h_ui) = hud {
                                h_ui.push_session_diag(&diag_samples);
                            }
                            refocus_viewer = false;
                        }
                        "diag_save_local" if menu_open => {
                            let ok = !diag_samples.is_empty() && save_session_diag(&diag_samples).is_ok();
                            if let Some(ref h_ui) = hud {
                                h_ui.session_diag_save_status(ok);
                            }
                            refocus_viewer = false;
                        }
                        "hud_ready" => {
                            info!("viewer startup toolbar_ready");
                            hud_loaded = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.ready.store(true, Ordering::Release);
                                h_ui.reposition(&window, cur_layout!());
                                push_hud!();
                                if let Some((ref displays, active_idx)) = cached_displays {
                                    h_ui.push_displays(displays, active_idx);
                                }
                                if let Some((ref t, ref d, ref h, cw)) = pending_alert {
                                    h_ui.show_alert(t, d, h, cw);
                                } else if let Some(msg) = pending_toast.take() {
                                    sticky_toast = None;
                                    toast_open = true;
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast(&msg);
                                    push_hud!();
                                } else if let Some(ref msg) = sticky_toast {
                                    toast_open = true;
                                    h_ui.show_toast_sticky(msg, true);
                                } else {
                                    // Some early events (e.g. gamepad attach) set toast_open before
                                    // the page was ready but their text was intentionally skipped.
                                    // Clear the flag so the HUD does not keep a 110px invisible
                                    // hit-test area that would swallow top-bar mouse input.
                                    toast_open = false;
                                    h_ui.reposition(&window, cur_layout!());
                                    push_hud!();
                                }
                            }
                            refocus_viewer = false;
                        }
                        "reconnect" => {
                            waiting_epoch = None;
                            set_viewer_phase(&window, ViewerPhase::Reconnecting);
                            window.set_title("UU Lite 远程 - 正在重新连接…");
                            fast_reconnect_flag.store(true, Ordering::Release);
                            if let Ok(slot) = active_conn.lock() {
                                if let Some(ref c) = *slot {
                                    c.close(2u32.into(), b"user_reconnect");
                                }
                            }
                            let msg = format!("正在重置网络链路并重连 {remote_host_name}...");
                            sticky_toast = Some(msg.clone());
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast_sticky(&msg, true);
                            }
                            refocus_viewer = false;
                        }
                        "retry_connect" => {
                            waiting_epoch = None;
                            set_viewer_phase(&window, ViewerPhase::Connecting);
                            window.set_title("UU Lite 远程 - 正在重新连接…");
                            pending_alert = None;
                            alert_open = false;
                            let retry_msg = format!("正在重新连接 {remote_host_name}...");
                            sticky_toast = Some(retry_msg.clone());
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.show_alert("", "", "", false);
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast_sticky(&retry_msg, true);
                            }
                            retry_notify.notify_one();
                            refocus_viewer = false;
                        }
                        "retry_view_only" => {
                            waiting_epoch = None;
                            set_viewer_phase(&window, ViewerPhase::Connecting);
                            window.set_title("UU Lite 远程 - 正在重新连接…");
                            pending_alert = None;
                            alert_open = false;
                            view_only = true;
                            view_only_flag.store(true, Ordering::Release);
                            publish_viewer_view_only(&window, true);
                            let retry_msg = format!("正在以观看模式加入 {remote_host_name}...");
                            sticky_toast = Some(retry_msg.clone());
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.show_alert("", "", "", false);
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast_sticky(&retry_msg, true);
                            }
                            sync_remote_cursor!();
                            push_hud!();
                            retry_notify.notify_one();
                            refocus_viewer = false;
                        }
                        "drag" => {
                            let _ = window.drag_window();
                            refocus_viewer = false;
                        }
                        "toast_done" => {
                            // This signal belongs to a transient toast only. A stale timer
                            // must never shrink the foreground connection status.
                            toast_open = false;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            refocus_viewer = false;
                        }
                        "minimize" => {
                            window.set_minimized(true);
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            if let Some(ref ov) = stats_ov {
                                ov.reposition(&window, 0);
                            }
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            refocus_viewer = false;
                        }
                        "maximize" => {
                            if is_fullscreen {
                                is_fullscreen = false;
                                fs_hidden = false;
                                window.set_fullscreen(None);
                            } else {
                                window.set_maximized(!window.is_maximized());
                            }
                            top_inset_px = if is_fullscreen {
                                0
                            } else {
                                (CHROME_BAR_H * window.scale_factor()).round() as u32
                            };
                            if let Some(ref mut d3d) = d3d_presenter {
                                d3d.set_top_inset(top_inset_px);
                            }
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            push_hud!();
                            if let Some(ref ov) = stats_ov {
                                ov.reposition(&window, stats_mode);
                            }
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            window.request_redraw();
                        }
                        "open_main" => {
                            if let Ok(exe) = std::env::current_exe() {
                                let _ = std::process::Command::new(exe).spawn();
                            }
                            refocus_viewer = false;
                        }
                        "set_menu" => {
                            menu_open = arg == "1";
                            if menu_open {
                                files_open = false;
                                release_all_rel_mouse!();
                                release_mouse_capture(&window);
                            }
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            push_hud!();
                            if menu_open {
                                refocus_viewer = false;
                            }
                        }
                        "select_monitor" => {
                            if let Ok(idx) = arg.parse::<u32>() {
                                let _ = ctrl_tx.send(ControlMsg::SelectMonitor { index: idx });
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast(&format!("已切换至显示屏 {}", idx + 1));
                                }
                            }
                        }
                        "toggle_audio" => {
                            audio_on = !audio_on;
                            if audio_on && audio_vol == 0 {
                                audio_vol = 50;
                                audio_player
                                    .ctrl
                                    .volume_pct
                                    .store(audio_vol, Ordering::Relaxed);
                            }
                            audio_player.ctrl.enabled.store(audio_on, Ordering::Relaxed);
                            let _ = ctrl_tx.send(ControlMsg::SetAudio { enabled: audio_on });
                            save_viewer_prefs(audio_vol, audio_on);
                            audio_prefs_dirty = false;
                            last_prefs_save = Instant::now();
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "set_volume" => {
                            audio_vol = arg.parse::<u32>().unwrap_or(85).min(100);
                            audio_on = audio_vol > 0;
                            audio_player
                                .ctrl
                                .volume_pct
                                .store(audio_vol, Ordering::Relaxed);
                            audio_player.ctrl.enabled.store(audio_on, Ordering::Relaxed);
                            let _ = ctrl_tx.send(ControlMsg::SetAudio { enabled: audio_on });
                            if last_prefs_save.elapsed() >= Duration::from_millis(180) {
                                save_viewer_prefs(audio_vol, audio_on);
                                audio_prefs_dirty = false;
                                last_prefs_save = Instant::now();
                            } else {
                                audio_prefs_dirty = true;
                            }
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "set_codec" => {
                            if arg == "lz4" && (view_only || !encoder_reports ||
                                !(link_mode_label.contains("局域网") || link_mode_label == "本机回环")) {
                                let _ = proxy_ev.send_event(ViewerEvent::Toast(
                                    "无损模式需新版被控端、单人控制和局域网直连".into()));
                                refocus_viewer = false;
                            } else if arg == "hevc" && !client_hevc_hw {
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("本机未检测到 HEVC 硬解支持，保留当前编码");
                                }
                                refocus_viewer = false;
                            } else {
                                codec_pref_label = arg.clone();
                                let want_c = match arg.as_str() {
                                    "hevc" => VideoCodec::Hevc,
                                    "h264" => VideoCodec::H264,
                                    "tile" => VideoCodec::TileJpeg,
                                    "lz4" => VideoCodec::Lz4Bgra,
                                    _ => {
                                        if client_hevc_hw {
                                            VideoCodec::Hevc
                                        } else {
                                            VideoCodec::H264
                                        }
                                    }
                                };
                                let _ = ctrl_tx.send(ControlMsg::SetPreferCodec { codec: want_c });
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast(&format!("正在切换编码模式：{arg}"));
                                }
                                push_hud!();
                                refocus_viewer = false;
                            }
                        }
                        "toggle_compat_gdi" => {
                            compat_gdi = !compat_gdi;
                            let _ = ctrl_tx.send(ControlMsg::SetCaptureCompat {
                                force_gdi: compat_gdi,
                            });
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast(if compat_gdi {
                                    "已开启防黑屏兼容采集 (GDI)，适配禁用显示器/独占游戏"
                                } else {
                                    "已恢复默认 DXGI 高性能采集"
                                });
                            }
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "desktop_gain" | "game_gain" | "reset_gain" => {
                            let value = arg.parse::<u32>().unwrap_or(100);
                            match action.as_str() {
                                "desktop_gain" => mouse_gain.desktop = value.clamp(25, 300),
                                "game_gain" => mouse_gain.game = value.clamp(10, 300),
                                _ => mouse_gain = Default::default(),
                            }
                            pointer.reset();
                            rel_acc_x = 0.0;
                            rel_acc_y = 0.0;
                            if let Err(e) = mouse_gain.save(&gain_path) {
                                warn!("viewer mouse preferences: {e}");
                            }
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "toggle_fps_mouse" => {
                            fps_mouse = !fps_mouse;
                            auto_rel_suppressed = false;
                            if fps_mouse && !view_only {
                                auto_rel_mouse = false;
                                auto_rel_grabbed = false;
                                rel_acc_x = 0.0;
                                rel_acc_y = 0.0;
                                pending_mouse = None;
                                clip_cursor_to_video_center(&window, top_inset_px);
                                window.set_cursor_visible(false);
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("FPS 相对锁鼠已开启（按 Ctrl+Alt+G 退出锁定）");
                                }
                            } else {
                                release_all_rel_mouse!();
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("FPS 相对锁鼠已关闭");
                                }
                            }
                            push_hud!();
                        }
                        "toggle_grab_keys" => {
                            grab_keys = !grab_keys;
                            grab_sys_keys_flag.store(grab_keys, Ordering::Relaxed);
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast(if grab_keys {
                                    "组合键透传已开启（聚焦时 Win、Alt+Tab、Ctrl+Alt+A 发往远端）"
                                } else {
                                    "组合键透传已关闭"
                                });
                            }
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "set_files" => {
                            files_open = arg == "1";
                            if files_open {
                                menu_open = false;
                                release_all_rel_mouse!();
                                release_mouse_capture(&window);
                                let rel = last_file_rel
                                    .lock()
                                    .map(|g| g.clone())
                                    .unwrap_or_default();
                                let _ = ctrl_tx.send(ControlMsg::FileListReq { rel_path: rel });
                            }
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            push_hud!();
                            if files_open {
                                refocus_viewer = false;
                            }
                        }
                        "file_list" => {
                            if let Ok(mut g) = last_file_rel.lock() {
                                *g = arg.clone();
                            }
                            let _ = ctrl_tx.send(ControlMsg::FileListReq { rel_path: arg });
                            refocus_viewer = false;
                        }
                        "file_pull" => {
                            enqueue_file(&files, Job::Download(arg.clone()), &proxy_ev);
                            refocus_viewer = false;
                        }
                        "file_cancel" => {
                            if let Ok(slot) = files.lock() {
                                if let Some((_, cancel)) = slot.as_ref() {
                                    let _ = cancel.try_send(());
                                }
                            }
                            refocus_viewer = false;
                        }
                        "file_pick_upload" => {
                            if view_only {
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("观看模式不可上传文件，按 Alt+Shift+V 切换控制模式");
                                }
                            } else {
                                let tx = files.clone();
                                let px = proxy_ev.clone();
                                std::thread::spawn(move || {
                                    if let Some(path) = pick_local_file_win32() {
                                        enqueue_file(&tx, Job::Upload(path), &px);
                                    }
                                });
                            }
                            refocus_viewer = false;
                        }
                        "set_fs_bar" => {
                            fs_hidden = arg == "0";
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            if !fs_hidden {
                                refocus_viewer = false;
                            }
                        }
                        "toggle_top" => {
                            always_on_top = !always_on_top;
                            window.set_always_on_top(always_on_top);
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "cycle_stats" => {
                            stats_mode = match stats_mode {
                                1 => 2,
                                2 => 0,
                                _ => 1,
                            };
                            if let Some(ref ov) = stats_ov {
                                ov.reposition(&window, stats_mode);
                            }
                            push_hud!();
                            push_stats!();
                            refocus_viewer = false;
                        }
                        "set_stats_mode" => {
                            stats_mode = arg.parse::<u8>().unwrap_or(1).min(2);
                            if let Some(ref ov) = stats_ov {
                                ov.reposition(&window, stats_mode);
                            }
                            push_hud!();
                            push_stats!();
                            refocus_viewer = false;
                        }
                        "set_opacity" => {
                            opacity_pct = arg.parse::<u8>().unwrap_or(100).clamp(35, 100);
                            #[cfg(windows)]
                            {
                                use tao::platform::windows::WindowExtWindows;
                                set_window_opacity(window.hwnd(), opacity_pct);
                            }
                            push_hud!();
                            refocus_viewer = false;
                        }
                        "set_res" => {
                            let mut parts = arg.split('x');
                            let rw = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                            let rh = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                            let _ = ctrl_tx.send(ControlMsg::SetStreamParams {
                                width: rw,
                                height: rh,
                                fps: target_fps,
                                kbps: target_kbps,
                                quality_mode,
                            });
                            let label = if rw == 0 || rh == 0 {
                                "已切换为远端原生分辨率".to_string()
                            } else {
                                format!("正在切换远端分辨率至 {rw}×{rh}...")
                            };
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast(&label);
                            }
                            refocus_viewer = false;
                        }
                        "set_fps" => {
                            if let Ok(f) = arg.parse::<u32>() {
                                target_fps = f.clamp(15, 144);
                                let _ = ctrl_tx.send(ControlMsg::SetStreamParams {
                                    width: u32::MAX,
                                    height: u32::MAX,
                                    fps: target_fps,
                                    kbps: target_kbps,
                                    quality_mode,
                                });
                                push_hud!();
                            }
                            refocus_viewer = false;
                        }
                        "set_quality" => {
                            if let Ok(q) = arg.parse::<u8>() {
                                quality_mode = q.min(4);
                                // Keep hardware video codec (H.264/HEVC) on P2P/WAN instead of forcing
                                // high-bandwidth TileJpeg, and boost CAS sharpening for crisp text.
                                if quality_mode == 4 && sharpness < 3 {
                                    sharpness = 3;
                                    if let Some(ref mut d3d) = d3d_presenter {
                                        d3d.set_sharpness(sharpness);
                                    }
                                }
                                let _ = ctrl_tx.send(ControlMsg::SetStreamParams {
                                    width: u32::MAX,
                                    height: u32::MAX,
                                    fps: target_fps,
                                    kbps: target_kbps,
                                    quality_mode,
                                });
                                let qname = match quality_mode {
                                    1 => "流畅模式（低带宽高帧率）",
                                    2 => "均衡模式",
                                    3 => "超清模式",
                                    4 => "文字优先（保持硬解 + 强效锐化）",
                                    _ => "智能自适应模式",
                                };
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast(&format!("画质已切换：{qname}"));
                                }
                                push_hud!();
                            }
                            refocus_viewer = false;
                        }
                        "set_bitrate" => {
                            if let Ok(mbps) = arg.parse::<u32>() {
                                target_kbps = mbps.clamp(4, 60).saturating_mul(1000);
                                let _ = ctrl_tx.send(ControlMsg::SetStreamParams {
                                    width: u32::MAX,
                                    height: u32::MAX,
                                    fps: target_fps,
                                    kbps: target_kbps,
                                    quality_mode,
                                });
                                push_hud!();
                            }
                            refocus_viewer = false;
                        }
                        "toggle_privacy" => {
                            let want = !privacy_active;
                            let _ = ctrl_tx.send(ControlMsg::SetPrivacyScreen { enabled: want });
                            refocus_viewer = false;
                        }
                        "screenshot" => {
                            let snap = fb.lock().ok().and_then(|g| match &g.fmt {
                                FrameFormat::GpuNv12(gf) => d3d_presenter
                                    .as_ref()
                                    .and_then(|d| d.readback_gpu_frame_bgra(gf).ok())
                                    .map(|bgra| (gf.width, gf.height, bgra)),
                                FrameFormat::Bgra { width, height } if !g.data.is_empty() => {
                                    Some((*width, *height, g.data.clone()))
                                }
                                FrameFormat::Nv12 {
                                    width,
                                    height,
                                    stride,
                                } if !g.data.is_empty() => {
                                    let mut bgra = Vec::new();
                                    uu_media::mf_codec::nv12_to_bgra_strided(
                                        &g.data,
                                        *width as usize,
                                        *height as usize,
                                        *stride,
                                        &mut bgra,
                                    );
                                    Some((*width, *height, bgra))
                                }
                                _ => None,
                            });
                            if let Some((sw, sh, bgra)) = snap {
                                let px = proxy_ev.clone();
                                std::thread::spawn(move || {
                                    let dir = local_download_dir();
                                    let ts = SystemTime::now()
                                        .duration_since(UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_secs();
                                    let fname = format!("uulite_shot_{ts}.jpg");
                                    let out_path = dir.join(&fname);
                                    match uu_media::codec::encode_bgra_screenshot_jpg(sw, sh, &bgra)
                                        .and_then(|jpg| Ok(std::fs::write(&out_path, jpg)?))
                                    {
                                        Ok(()) => {
                                            info!("viewer: saved screenshot to {}", out_path.display());
                                            let _ = px.send_event(ViewerEvent::Toast(format!(
                                                "截图已保存至 Downloads\\UULite\\{fname}"
                                            )));
                                        }
                                        Err(e) => {
                                            let _ = px.send_event(ViewerEvent::Toast(format!(
                                                "截图保存失败: {e}"
                                            )));
                                        }
                                    }
                                });
                            } else {
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("暂无画面可截图");
                                }
                            }
                            refocus_viewer = false;
                        }
                        "host_action" if !view_only => {
                            let _ = ctrl_tx.send(ControlMsg::HostAction { action: arg.clone() });
                            let note = match arg.as_str() {
                                "lock" => Some("已发送远端锁屏指令 (Win+L)"),
                                "ctrl_alt_del" => Some("已向远端发送安全注意序列 Ctrl+Alt+Del"),
                                "recover_display" | "wake_display" => {
                                    Some("已向远端发送屏幕唤醒/无屏恢复指令")
                                }
                                "reboot" => Some("已发送远端重启指令（2秒后执行）"),
                                "shutdown" => Some("已发送远端关机指令（2秒后执行）"),
                                _ => None,
                            };
                            if let Some(msg) = note {
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast(msg);
                                }
                            }
                        }
                        "set_stretch" => {
                            stretch = arg == "1";
                            if let Some(ref mut d3d) = d3d_presenter {
                                d3d.set_stretch(stretch);
                            }
                            push_hud!();
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            window.request_redraw();
                            refocus_viewer = false;
                        }
                        "set_sharpness" => {
                            let next = arg.parse::<u8>().unwrap_or(2).min(3);
                            sharpness = next;
                            let cas_ok = if let Some(ref mut d3d) = d3d_presenter {
                                d3d.set_sharpness(sharpness);
                                d3d.cas_active()
                            } else {
                                false
                            };
                            let lbl = match (sharpness, cas_ok) {
                                (0, _) => "已关闭超分锐化（原生双线性直出）",
                                (1, true) => "超分锐化：柔和（GPU Lanczos + CAS）",
                                (2, true) => "超分锐化：标准（GPU Lanczos + CAS）",
                                (_, true) => "超分锐化：强效（GPU Lanczos + CAS）",
                                (_, false) => "当前为软渲染模式，无法启用 GPU 超分锐化",
                            };
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast(lbl);
                            }
                            push_hud!();
                            push_stats!();
                            window.request_redraw();
                            refocus_viewer = false;
                        }
                        "set_view_only" => {
                            let want_view_only = arg == "1";
                            if want_view_only {
                                view_only = true;
                                view_only_flag.store(true, Ordering::Release);
                                publish_viewer_view_only(&window, true);
                                pending_mouse = None;
                                release_all_rel_mouse!();
                                release_mouse_capture(&window);
                                window.set_cursor_visible(true);
                                window.set_cursor_icon(CursorIcon::Default);
                                for (vk, scan) in pressed_keys.drain() {
                                    let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down: false });
                                }
                                for button in pressed_buttons.drain() {
                                    let _ = ctrl_tx.send(ControlMsg::MouseButton { button, down: false });
                                }
                                let _ = ctrl_tx.send(ControlMsg::SetControlMode {
                                    want_control: false,
                                });
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                }
                                sync_remote_cursor!();
                                sync_watch_overlay!();
                                push_hud!();
                            } else if view_only {
                                // Request exclusive control lock in-place from host (0ms, no reconnect).
                                // Host replies with ControlModeResult(controlling=true/false).
                                let _ = ctrl_tx.send(ControlMsg::SetControlMode {
                                    want_control: true,
                                });
                            }
                        }
                        "fullscreen" => {
                            is_fullscreen = !is_fullscreen;
                            fs_hidden = is_fullscreen;
                            menu_open = false;
                            files_open = false;
                            window.set_fullscreen(if is_fullscreen {
                                Some(Fullscreen::Borderless(None))
                            } else {
                                None
                            });
                            top_inset_px = if is_fullscreen {
                                0
                            } else {
                                (CHROME_BAR_H * window.scale_factor()).round() as u32
                            };
                            if let Some(ref mut d3d) = d3d_presenter {
                                d3d.set_top_inset(top_inset_px);
                            }
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            push_hud!();
                            if let Some(ref ov) = stats_ov {
                                ov.reposition(&window, stats_mode);
                            }
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            window.request_redraw();
                        }
                        "keyframe" => {
                            let _ = ctrl_tx.send(ControlMsg::RequestKeyframe);
                        }
                        "open_download_dir" => {
                            let dir = local_download_dir();
                            #[cfg(windows)]
                            let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
                            refocus_viewer = false;
                        }
                        "combo" if !view_only => {
                            send_key_combo(&ctrl_tx, &arg);
                        }
                        "disconnect" => {
                            release_all_rel_mouse!();
                            release_mouse_capture(&window);
                            for (vk, scan) in pressed_keys.drain() {
                                let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down: false });
                            }
                            for button in pressed_buttons.drain() {
                                let _ = ctrl_tx.send(ControlMsg::MouseButton { button, down: false });
                            }
                            let _ = ctrl_tx.send(ControlMsg::Reject {
                                reason: "viewer closed".into(),
                            });
                            if let Ok(mut slot) = active_conn.lock() {
                                if let Some(conn) = slot.take() {
                                    conn.close(0u32.into(), b"viewer closed");
                                }
                            }
                            stop_flag.store(true, Ordering::Relaxed);
                            std::thread::sleep(Duration::from_millis(50));
                            *control_flow = ControlFlow::Exit;
                            return;
                        }
                        _ => {}
                    }
                    if refocus_viewer {
                        window.set_focus();
                    }
                }
                item @ (ViewerEvent::Clipboard(_) | ViewerEvent::ClipboardImage(_)
                    | ViewerEvent::ClipboardFiles(_)) => {
                    if !view_only && incoming_clip.try_send(item).is_err() {
                        warn!("viewer: clipboard writer busy, incoming update skipped");
                        let _ = proxy_ev.send_event(ViewerEvent::Toast("剪贴板繁忙，未同步此次内容，请重新复制".into()));
                    }
                }
                ViewerEvent::DroppedFiles(paths, at) => {
                    if view_only {
                        toast_open = true;
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                            h_ui.show_toast("观看模式不可拖拽上传文件，按 Alt+Shift+V 切换控制模式");
                        }
                    } else {
                        for path in paths {
                            let job = drop_job(path, at, drop_cap.load(Ordering::Acquire),
                                src_w, src_h, win_w, win_h, top_inset_px, stretch);
                            enqueue_file(&files, job, &proxy_ev);
                        }
                    }
                }
            },
            Event::DeviceEvent {
                event: DeviceEvent::MouseMotion { delta: (dx, dy), .. },
                ..
            } => {
                if (fps_mouse || auto_rel_mouse)
                    && !view_only
                    && !menu_open
                    && !files_open
                    && viewer_focused_flag.load(Ordering::Relaxed)
                {
                    if auto_rel_mouse && !auto_rel_grabbed {
                        auto_rel_moves = auto_rel_moves.saturating_add(1);
                        if !pressed_buttons.is_empty()
                            || (auto_rel_moves >= 3
                                && auto_rel_since.elapsed() >= Duration::from_millis(120))
                        {
                            auto_rel_grabbed = true;
                            clip_cursor_to_video_center(&window, top_inset_px);
                        }
                    }
                    rel_acc_x += dx * f64::from(mouse_gain.game);
                    rel_acc_y += dy * f64::from(mouse_gain.game);
                    flush_rel_mouse!(false);
                }
            }
            Event::RedrawRequested(wid) if wid == viewer_win_id => {
                present_latest!();
            }
            Event::WindowEvent {
                window_id, event, ..
            } if window_id == viewer_win_id => match event {
                WindowEvent::CloseRequested => {
                    if audio_prefs_dirty {
                        save_viewer_prefs(audio_vol, audio_on);
                        audio_prefs_dirty = false;
                    }
                    release_all_rel_mouse!();
                    release_mouse_capture(&window);
                    for (vk, scan) in pressed_keys.drain() {
                        let _ = ctrl_tx.send(ControlMsg::KeyEvent {
                            vk,
                            scan,
                            down: false,
                        });
                    }
                    for button in pressed_buttons.drain() {
                        let _ = ctrl_tx.send(ControlMsg::MouseButton {
                            button,
                            down: false,
                        });
                    }
                    let _ = ctrl_tx.send(ControlMsg::Reject {
                        reason: "viewer closed".into(),
                    });
                    if let Ok(mut slot) = active_conn.lock() {
                        if let Some(conn) = slot.take() {
                            conn.close(0u32.into(), b"viewer closed");
                        }
                    }
                    stop_flag.store(true, Ordering::Relaxed);
                    // Allow Quinn reactor a brief window to flush CONNECTION_CLOSE before process exit.
                    std::thread::sleep(Duration::from_millis(50));
                    *control_flow = ControlFlow::Exit;
                }
                WindowEvent::DroppedFile(path) => {
                    if view_only {
                        toast_open = true;
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                            h_ui.show_toast("观看模式不可拖拽上传文件，按 Alt+Shift+V 切换控制模式");
                        }
                    } else {
                        let job = drop_job(path, query_client_cursor_pos(&window), drop_cap.load(Ordering::Acquire),
                            src_w, src_h, win_w, win_h, top_inset_px, stretch);
                        enqueue_file(&files, job, &proxy_ev);
                    }
                }
                WindowEvent::Moved(_) => {
                    pointer.reset();
                    if let Some(ref h_ui) = hud {
                        h_ui.reposition(&window, cur_layout!());
                    }
                    if let Some(ref ov) = stats_ov {
                        ov.reposition(&window, stats_mode);
                    }
                    if fps_mouse || auto_rel_grabbed {
                        clip_cursor_to_video_center(&window, top_inset_px);
                    }
                    sync_remote_cursor!();
                    sync_watch_overlay!();
                }
                WindowEvent::Focused(true) => {
                    viewer_focused_flag.store(true, Ordering::Relaxed);
                    #[cfg(windows)]
                    {
                        use tao::platform::windows::WindowExtWindows;
                        set_window_ime_suppressed(window.hwnd(), !view_only);
                    }
                    if !view_only
                        && !menu_open
                        && !files_open
                        && !fps_mouse
                        && !auto_rel_suppressed
                        && rc_shape == CURSOR_HIDDEN
                    {
                        auto_rel_mouse = true;
                        auto_rel_grabbed = false;
                        auto_rel_since = Instant::now();
                        auto_rel_moves = 0;
                        rel_acc_x = 0.0;
                        rel_acc_y = 0.0;
                        pending_mouse = None;
                        window.set_cursor_visible(false);
                    }
                }
                WindowEvent::CursorLeft { .. } => pointer.reset(),
                WindowEvent::Focused(false) => {
                    pointer.reset();
                    viewer_focused_flag.store(false, Ordering::Relaxed);
                    let had_fps = fps_mouse;
                    release_all_rel_mouse!();
                    release_mouse_capture(&window);
                    if had_fps {
                        push_hud!();
                    }
                    image_paste_down = false;
                    pending_mouse = None;
                    mod_ctrl = false;
                    mod_alt = false;
                    mod_shift = false;
                    if !view_only {
                        // Release all held keys & mouse buttons when viewer loses focus to prevent stuck modifiers.
                        for (vk, scan) in pressed_keys.drain() {
                            let _ = ctrl_tx.send(ControlMsg::KeyEvent {
                                vk,
                                scan,
                                down: false,
                            });
                        }
                        for button in pressed_buttons.drain() {
                            let _ = ctrl_tx.send(ControlMsg::MouseButton {
                                button,
                                down: false,
                            });
                        }
                    }
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    top_inset_px = if is_fullscreen {
                        0
                    } else {
                        (CHROME_BAR_H * scale_factor).round() as u32
                    };
                    if let Some(ref mut d3d) = d3d_presenter {
                        d3d.set_top_inset(top_inset_px);
                    }
                    if let Some(ref h_ui) = hud {
                        h_ui.reposition(&window, cur_layout!());
                    }
                    if let Some(ref ov) = stats_ov {
                        ov.reposition(&window, stats_mode);
                    }
                    sync_remote_cursor!();
                    sync_watch_overlay!();
                    window.request_redraw();
                }
                WindowEvent::Resized(size) => {
                    pointer.reset();
                    win_w = size.width.max(1);
                    win_h = size.height.max(1);
                    top_inset_px = if is_fullscreen {
                        0
                    } else {
                        (CHROME_BAR_H * window.scale_factor()).round() as u32
                    };
                    if let Some(ref mut d3d) = d3d_presenter {
                        d3d.set_top_inset(top_inset_px);
                        let _ = d3d.resize(size.width.max(2), size.height.max(2));
                    }
                    if let Some(ref h_ui) = hud {
                        h_ui.reposition(&window, cur_layout!());
                    }
                    if let Some(ref ov) = stats_ov {
                        ov.reposition(&window, stats_mode);
                    }
                    if fps_mouse || auto_rel_grabbed {
                        clip_cursor_to_video_center(&window, top_inset_px);
                    }
                    sync_remote_cursor!();
                    sync_watch_overlay!();
                    // Redraw cached frame at new viewport dimensions with zero network overhead.
                    window.request_redraw();
                }
                WindowEvent::CursorMoved { position, .. } if !view_only => {
                    if fps_mouse || auto_rel_mouse {
                        return;
                    }
                    if position.y < top_inset_px as f64 && pressed_buttons.is_empty() {
                        pointer.reset();
                        return;
                    }
                    let pos = (position.x, position.y);
                    #[cfg(windows)]
                    let pos = if mouse_gain.desktop != 100 && !menu_open && !files_open && !alert_open
                        && viewer_focused_flag.load(Ordering::Relaxed) && win_h > top_inset_px
                        && src_w > 0 && src_h > 0
                    {
                        let h = win_h - top_inset_px;
                        let (x, y, w, h) = if stretch { (0, 0, win_w as i32, h as i32) }
                            else { fit_viewport(src_w, src_h, win_w, h) };
                        pointer.adjust(&window, mouse_gain.desktop, (x, y + top_inset_px as i32, w, h))
                            .unwrap_or(pos)
                    } else { pos };
                    let (nx, ny) = map_window_pos_to_norm(
                        pos.0,
                        pos.1,
                        src_w,
                        src_h,
                        win_w,
                        win_h,
                        top_inset_px,
                        stretch,
                    );
                    last_cursor_norm = Some((nx, ny));
                    let dragging = !pressed_buttons.is_empty()
                        || last_click_at.elapsed() < Duration::from_millis(40);
                    let cadence = Duration::from_millis(4);
                    if last_mouse_send.elapsed() >= cadence {
                        last_mouse_send = Instant::now();
                        pending_mouse = None;
                        if dragging {
                            if !pressed_buttons.is_empty()
                                && host_drag_capable.load(Ordering::Acquire)
                            {
                                send_mouse_drag_fast(&active_conn, &ctrl_tx, nx, ny);
                            } else {
                                let _ = ctrl_tx.send(ControlMsg::MouseMove { x: nx, y: ny });
                            }
                        } else {
                            send_mouse_move_fast(&active_conn, &ctrl_tx, nx, ny);
                        }
                    } else {
                        pending_mouse = Some((nx, ny));
                    }
                }
                WindowEvent::MouseInput { state, button, .. } if !view_only => {
                    let btn = match button {
                        MouseButton::Left => 0,
                        MouseButton::Right => 1,
                        MouseButton::Middle => 2,
                        MouseButton::Other(1) => 3, // XButton1 (Back)
                        MouseButton::Other(2) => 4, // XButton2 (Forward)
                        _ => return,
                    };
                    let down = state == ElementState::Pressed;
                    let rel_mode = fps_mouse || auto_rel_mouse;
                    if rel_mode {
                        flush_rel_mouse!(true);
                        if auto_rel_mouse
                            && !auto_rel_grabbed
                            && down
                            && !menu_open
                            && !files_open
                            && viewer_focused_flag.load(Ordering::Relaxed)
                        {
                            auto_rel_grabbed = true;
                            clip_cursor_to_video_center(&window, top_inset_px);
                        }
                    } else {
                        // Always send exact live cursor position over the reliable stream before a
                        // click/drag so clicks land on the exact pixel even when hover moves use UDP.
                        let exact_norm = query_client_cursor_pos(&window)
                            .map(|(cx, cy)| {
                                map_window_pos_to_norm(
                                    cx,
                                    cy,
                                    src_w,
                                    src_h,
                                    win_w,
                                    win_h,
                                    top_inset_px,
                                    stretch,
                                )
                            })
                            .or_else(|| pending_mouse.take())
                            .or(last_cursor_norm);
                        pending_mouse = None;
                        if let Some((nx, ny)) = exact_norm {
                            last_cursor_norm = Some((nx, ny));
                            last_mouse_send = Instant::now();
                            let _ = ctrl_tx.send(ControlMsg::MouseMove { x: nx, y: ny });
                        }
                    }
                    last_click_at = Instant::now();
                    if down {
                        let was_empty = pressed_buttons.is_empty();
                        pressed_buttons.insert(btn);
                        if was_empty && !rel_mode {
                            set_mouse_capture(&window);
                        }
                    } else {
                        pressed_buttons.remove(&btn);
                        if pressed_buttons.is_empty() {
                            release_mouse_capture(&window);
                        }
                    }
                    let _ = ctrl_tx.send(ControlMsg::MouseButton { button: btn, down });
                }
                WindowEvent::MouseWheel { delta, .. } if !view_only => {
                    if !(fps_mouse || auto_rel_mouse) {
                        if let Some((nx, ny)) = pending_mouse.take().or(last_cursor_norm) {
                            last_mouse_send = Instant::now();
                            let _ = ctrl_tx.send(ControlMsg::MouseMove { x: nx, y: ny });
                        }
                    }
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => {
                            ((x * 120.0).clamp(-32768.0, 32767.0) as i16, (y * 120.0).clamp(-32768.0, 32767.0) as i16)
                        }
                        MouseScrollDelta::PixelDelta(p) => {
                            (p.x.clamp(-32768.0, 32767.0) as i16, p.y.clamp(-32768.0, 32767.0) as i16)
                        }
                        _ => (0, 0),
                    };
                    if dx != 0 || dy != 0 {
                        let _ = ctrl_tx.send(ControlMsg::MouseWheel { dx, dy });
                    }
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    let down = event.state == ElementState::Pressed;
                    match event.physical_key {
                        KeyCode::ControlLeft | KeyCode::ControlRight => mod_ctrl = down,
                        KeyCode::AltLeft | KeyCode::AltRight => mod_alt = down,
                        KeyCode::ShiftLeft | KeyCode::ShiftRight => mod_shift = down,
                        _ => {}
                    }
                    if event.physical_key == KeyCode::KeyV {
                        if image_paste_down {
                            image_paste_down = down;
                            return;
                        }
                        // A screenshot synced from the host is already there. Forward
                        // ordinary Ctrl+V instead of recompressing it a second time.
                        let seq = clipboard::sequence();
                        if down && !event.repeat && mod_ctrl && !mod_alt && !mod_shift
                            && !view_only && drop_cap.load(Ordering::Acquire)
                            && !clipboard::is_own_write(seq) && clipboard::has_bitmap() {
                            image_paste_down = true;
                            if paste_tx.try_send(seq).is_ok() {
                                paste_seq.store(seq, Ordering::Release);
                            } else {
                                let _ = proxy_ev.send_event(ViewerEvent::Toast("图片粘贴队列已满，请稍后重试".into()));
                            }
                            return;
                        }
                    }
                    // Local shortcut: Ctrl+Alt+G releases active game auto-lock OR toggles manual FPS lock.
                    if down && event.physical_key == KeyCode::KeyG && mod_ctrl && mod_alt && !mod_shift {
                        if !fps_mouse && auto_rel_mouse {
                            auto_rel_suppressed = true;
                            release_all_rel_mouse!();
                            toast_open = true;
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                                h_ui.show_toast("已临时释放游戏锁鼠（再按 Ctrl+Alt+G 开启手动 FPS 锁鼠）");
                            }
                        } else {
                            fps_mouse = !fps_mouse;
                            auto_rel_suppressed = false;
                            if fps_mouse && !view_only {
                                auto_rel_mouse = false;
                                auto_rel_grabbed = false;
                                rel_acc_x = 0.0;
                                rel_acc_y = 0.0;
                                pending_mouse = None;
                                clip_cursor_to_video_center(&window, top_inset_px);
                                window.set_cursor_visible(false);
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("FPS 相对锁鼠已开启（按 Ctrl+Alt+G 退出）");
                                }
                            } else {
                                release_all_rel_mouse!();
                                toast_open = true;
                                if let Some(ref h_ui) = hud {
                                    h_ui.reposition(&window, cur_layout!());
                                    h_ui.show_toast("FPS 相对锁鼠已关闭");
                                }
                            }
                        }
                        push_hud!();
                        return;
                    }
                    // Local shortcut: Alt+Shift+V toggles view-only mode (in-place host lock negotiation).
                    if down && event.physical_key == KeyCode::KeyV && mod_alt && mod_shift && !mod_ctrl {
                        if !view_only {
                            view_only = true;
                            view_only_flag.store(true, Ordering::Release);
                            publish_viewer_view_only(&window, true);
                            release_all_rel_mouse!();
                            release_mouse_capture(&window);
                            pending_mouse = None;
                            window.set_cursor_visible(true);
                            window.set_cursor_icon(CursorIcon::Default);
                            for (vk, scan) in pressed_keys.drain() {
                                let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down: false });
                            }
                            for button in pressed_buttons.drain() {
                                let _ = ctrl_tx.send(ControlMsg::MouseButton { button, down: false });
                            }
                            let _ = ctrl_tx.send(ControlMsg::SetControlMode {
                                want_control: false,
                            });
                            if let Some(ref h_ui) = hud {
                                h_ui.reposition(&window, cur_layout!());
                            }
                            sync_remote_cursor!();
                            sync_watch_overlay!();
                            push_hud!();
                        } else {
                            let _ = ctrl_tx.send(ControlMsg::SetControlMode {
                                want_control: true,
                            });
                        }
                        return;
                    }
                    // Local shortcut: Ctrl+Alt+Shift+S cycles stats HUD (Compact -> Pro -> Off).
                    if down && event.physical_key == KeyCode::KeyS && mod_ctrl && mod_alt && mod_shift {
                        stats_mode = match stats_mode {
                            1 => 2,
                            2 => 0,
                            _ => 1,
                        };
                        if let Some(ref ov) = stats_ov {
                            ov.reposition(&window, stats_mode);
                        }
                        push_hud!();
                        push_stats!();
                        return;
                    }
                    // Local shortcut: Ctrl+Alt+Shift+F toggles borderless fullscreen.
                    if down && event.physical_key == KeyCode::KeyF && mod_ctrl && mod_alt && mod_shift {
                        is_fullscreen = !is_fullscreen;
                        fs_hidden = is_fullscreen;
                        menu_open = false;
                        files_open = false;
                        window.set_fullscreen(if is_fullscreen {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                        top_inset_px = if is_fullscreen {
                            0
                        } else {
                            (CHROME_BAR_H * window.scale_factor()).round() as u32
                        };
                        if let Some(ref mut d3d) = d3d_presenter {
                            d3d.set_top_inset(top_inset_px);
                        }
                        if let Some(ref h_ui) = hud {
                            h_ui.reposition(&window, cur_layout!());
                        }
                        push_hud!();
                        if let Some(ref ov) = stats_ov {
                            ov.reposition(&window, stats_mode);
                        }
                        sync_remote_cursor!();
                        window.request_redraw();
                        return;
                    }
                    if view_only {
                        return;
                    }
                    if let Some((vk, scan)) = keycode_to_vk_scan(event.physical_key) {
                        if down {
                            pressed_keys.insert((vk, scan));
                        } else {
                            pressed_keys.remove(&(vk, scan));
                        }
                        let _ = ctrl_tx.send(ControlMsg::KeyEvent { vk, scan, down });
                    }
                }
                _ => {}
            },
            _ => {}
        }
    });
}

/// Maps physical keys to (Windows VK, PS/2 Set-1 scancode with 0xE000 for extended keys).
/// Preserves distinct Left/Right Shift, Control, Alt, Win, Numpad, and system keys.
fn keycode_to_vk_scan(code: KeyCode) -> Option<(u16, u16)> {
    Some(match code {
        KeyCode::Escape => (0x1B, 0x01),
        KeyCode::Digit1 => (0x31, 0x02),
        KeyCode::Digit2 => (0x32, 0x03),
        KeyCode::Digit3 => (0x33, 0x04),
        KeyCode::Digit4 => (0x34, 0x05),
        KeyCode::Digit5 => (0x35, 0x06),
        KeyCode::Digit6 => (0x36, 0x07),
        KeyCode::Digit7 => (0x37, 0x08),
        KeyCode::Digit8 => (0x38, 0x09),
        KeyCode::Digit9 => (0x39, 0x0A),
        KeyCode::Digit0 => (0x30, 0x0B),
        KeyCode::Minus => (0xBD, 0x0C),
        KeyCode::Equal => (0xBB, 0x0D),
        KeyCode::Backspace => (0x08, 0x0E),
        KeyCode::Tab => (0x09, 0x0F),
        KeyCode::KeyQ => (0x51, 0x10),
        KeyCode::KeyW => (0x57, 0x11),
        KeyCode::KeyE => (0x45, 0x12),
        KeyCode::KeyR => (0x52, 0x13),
        KeyCode::KeyT => (0x54, 0x14),
        KeyCode::KeyY => (0x59, 0x15),
        KeyCode::KeyU => (0x55, 0x16),
        KeyCode::KeyI => (0x49, 0x17),
        KeyCode::KeyO => (0x4F, 0x18),
        KeyCode::KeyP => (0x50, 0x19),
        KeyCode::BracketLeft => (0xDB, 0x1A),
        KeyCode::BracketRight => (0xDD, 0x1B),
        KeyCode::Enter => (0x0D, 0x1C),
        KeyCode::ControlLeft => (0xA2, 0x1D),
        KeyCode::KeyA => (0x41, 0x1E),
        KeyCode::KeyS => (0x53, 0x1F),
        KeyCode::KeyD => (0x44, 0x20),
        KeyCode::KeyF => (0x46, 0x21),
        KeyCode::KeyG => (0x47, 0x22),
        KeyCode::KeyH => (0x48, 0x23),
        KeyCode::KeyJ => (0x4A, 0x24),
        KeyCode::KeyK => (0x4B, 0x25),
        KeyCode::KeyL => (0x4C, 0x26),
        KeyCode::Semicolon => (0xBA, 0x27),
        KeyCode::Quote => (0xDE, 0x28),
        KeyCode::Backquote => (0xC0, 0x29),
        KeyCode::ShiftLeft => (0xA0, 0x2A),
        KeyCode::Backslash => (0xDC, 0x2B),
        KeyCode::KeyZ => (0x5A, 0x2C),
        KeyCode::KeyX => (0x58, 0x2D),
        KeyCode::KeyC => (0x43, 0x2E),
        KeyCode::KeyV => (0x56, 0x2F),
        KeyCode::KeyB => (0x42, 0x30),
        KeyCode::KeyN => (0x4E, 0x31),
        KeyCode::KeyM => (0x4D, 0x32),
        KeyCode::Comma => (0xBC, 0x33),
        KeyCode::Period => (0xBE, 0x34),
        KeyCode::Slash => (0xBF, 0x35),
        KeyCode::ShiftRight => (0xA1, 0x36),
        KeyCode::NumpadMultiply => (0x6A, 0x37),
        KeyCode::AltLeft => (0xA4, 0x38),
        KeyCode::Space => (0x20, 0x39),
        KeyCode::CapsLock => (0x14, 0x3A),
        KeyCode::F1 => (0x70, 0x3B),
        KeyCode::F2 => (0x71, 0x3C),
        KeyCode::F3 => (0x72, 0x3D),
        KeyCode::F4 => (0x73, 0x3E),
        KeyCode::F5 => (0x74, 0x3F),
        KeyCode::F6 => (0x75, 0x40),
        KeyCode::F7 => (0x76, 0x41),
        KeyCode::F8 => (0x77, 0x42),
        KeyCode::F9 => (0x78, 0x43),
        KeyCode::F10 => (0x79, 0x44),
        KeyCode::NumLock => (0x90, 0xE045),
        KeyCode::ScrollLock => (0x91, 0x46),
        KeyCode::Numpad7 => (0x67, 0x47),
        KeyCode::Numpad8 => (0x68, 0x48),
        KeyCode::Numpad9 => (0x69, 0x49),
        KeyCode::NumpadSubtract => (0x6D, 0x4A),
        KeyCode::Numpad4 => (0x64, 0x4B),
        KeyCode::Numpad5 => (0x65, 0x4C),
        KeyCode::Numpad6 => (0x66, 0x4D),
        KeyCode::NumpadAdd => (0x6B, 0x4E),
        KeyCode::Numpad1 => (0x61, 0x4F),
        KeyCode::Numpad2 => (0x62, 0x50),
        KeyCode::Numpad3 => (0x63, 0x51),
        KeyCode::Numpad0 => (0x60, 0x52),
        KeyCode::NumpadDecimal => (0x6E, 0x53),
        KeyCode::F11 => (0x7A, 0x57),
        KeyCode::F12 => (0x7B, 0x58),
        // Extended keys (0xE0 prefix encoded in high byte)
        KeyCode::NumpadEnter => (0x0D, 0xE01C),
        KeyCode::ControlRight => (0xA3, 0xE01D),
        KeyCode::NumpadDivide => (0x6F, 0xE035),
        KeyCode::PrintScreen => (0x2C, 0xE037),
        KeyCode::AltRight => (0xA5, 0xE038),
        KeyCode::Home => (0x24, 0xE047),
        KeyCode::ArrowUp => (0x26, 0xE048),
        KeyCode::PageUp => (0x21, 0xE049),
        KeyCode::ArrowLeft => (0x25, 0xE04B),
        KeyCode::ArrowRight => (0x27, 0xE04D),
        KeyCode::End => (0x23, 0xE04F),
        KeyCode::ArrowDown => (0x28, 0xE050),
        KeyCode::PageDown => (0x22, 0xE051),
        KeyCode::Insert => (0x2D, 0xE052),
        KeyCode::Delete => (0x2E, 0xE053),
        KeyCode::SuperLeft => (0x5B, 0xE05B),
        KeyCode::SuperRight => (0x5C, 0xE05C),
        KeyCode::ContextMenu => (0x5D, 0xE05D),
        // Pause uses VK fallback (scan=0) because PS/2 Pause is a multi-byte E1 sequence.
        KeyCode::Pause => (0x13, 0),
        _ => return None,
    })
}

fn map_cursor_shape(shape: u8) -> CursorIcon {
    match shape {
        CURSOR_IBEAM => CursorIcon::Text,
        CURSOR_WAIT => CursorIcon::Wait,
        CURSOR_CROSS => CursorIcon::Crosshair,
        CURSOR_HAND => CursorIcon::Hand,
        CURSOR_SIZENWSE => CursorIcon::NwseResize,
        CURSOR_SIZENESW => CursorIcon::NeswResize,
        CURSOR_SIZEWE => CursorIcon::EwResize,
        CURSOR_SIZENS => CursorIcon::NsResize,
        CURSOR_SIZEALL => CursorIcon::Move,
        CURSOR_NO => CursorIcon::NotAllowed,
        CURSOR_APPSTARTING => CursorIcon::Progress,
        _ => CursorIcon::Default,
    }
}

#[cfg(windows)]
fn spawn_sys_key_hook(
    viewer_hwnd: isize,
    grab_flag: Arc<AtomicBool>,
    focused_flag: Arc<AtomicBool>,
    view_only_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
) {
    use std::sync::OnceLock;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, PeekMessageW, SetWindowsHookExW,
        TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, PM_REMOVE, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    struct HookCtx {
        proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
        screenshot: AtomicBool,
        hwnd: isize,
        grab: Arc<AtomicBool>,
        focused: Arc<AtomicBool>,
        view_only: Arc<AtomicBool>,
    }
    static HOOK_CTX: OnceLock<HookCtx> = OnceLock::new();
    let _ = HOOK_CTX.set(HookCtx {
        proxy,
        screenshot: AtomicBool::new(false),
        hwnd: viewer_hwnd,
        grab: grab_flag,
        focused: focused_flag,
        view_only: view_only_flag,
    });

    unsafe extern "system" fn ll_kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            if let Some(ctx) = HOOK_CTX.get() {
                if ctx.grab.load(Ordering::Relaxed)
                    && ctx.focused.load(Ordering::Relaxed)
                    && !ctx.view_only.load(Ordering::Relaxed)
                    && GetForegroundWindow() as isize == ctx.hwnd
                {
                    let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
                    let vk = kb.vkCode as u16;
                    let alt_down = (kb.flags & 0x20) != 0; // LLKHF_ALTDOWN
                    // Consume the registered hotkey before Windows dispatches it locally.
                    // Never register it globally. Ignore repeats until the physical A is up.
                    if vk == 0x41 {
                        let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                        if !down {
                            if ctx.screenshot.swap(false, Ordering::Relaxed) { return 1; }
                        } else if ctx.screenshot.load(Ordering::Relaxed) {
                            return 1;
                        } else if (alt_down || GetAsyncKeyState(0x12) < 0)
                            && GetAsyncKeyState(0x11) < 0 && GetAsyncKeyState(0x10) >= 0
                            && GetAsyncKeyState(0x41) >= 0
                        {
                            if !ctx.screenshot.swap(true, Ordering::Relaxed) {
                                let _ = ctx.proxy.send_event(ViewerEvent::RemoteScreenshot);
                            }
                            return 1;
                        }
                    }
                    let intercept =
                        vk == 0x5B || vk == 0x5C || (alt_down && (vk == 0x09 || vk == 0x1B));
                    if intercept {
                        let down = wparam == WM_KEYDOWN as usize || wparam == WM_SYSKEYDOWN as usize;
                        let up = wparam == WM_KEYUP as usize || wparam == WM_SYSKEYUP as usize;
                        if down || up {
                            let ext = if (kb.flags & 0x01) != 0 { 0xE000 } else { 0 };
                            let scan = (kb.scanCode as u16) | ext;
                            let _ = ctx.proxy.send_event(ViewerEvent::GrabbedKey { vk, scan, down });
                            return 1;
                        }
                    }
                } else {
                    ctx.screenshot.store(false, Ordering::Relaxed);
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    std::thread::spawn(move || unsafe {
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_kbd_proc), std::ptr::null_mut(), 0);
        if hook.is_null() {
            warn!("viewer: system shortcut forwarding unavailable: {}", std::io::Error::last_os_error());
            if let Some(ctx) = HOOK_CTX.get() {
                let _ = ctx.proxy.send_event(ViewerEvent::Toast("系统组合键透传不可用，快捷键可能在本机响应".into()));
            }
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while !stop_flag.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            use windows_sys::Win32::UI::WindowsAndMessaging::{MsgWaitForMultipleObjects, QS_ALLINPUT};
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 100, QS_ALLINPUT);
        }
        let _ = UnhookWindowsHookEx(hook);
    });
}

/// Race transport handshakes only. Dropping the other future cancels its dial.
/// Hello (and therefore control ownership) is sent exactly once, after selection.
async fn first_connected<T>(
    primary: impl std::future::Future<Output = Result<T>>,
    alternate: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::pin!(primary, alternate);
    tokio::select! {
        biased;
        a = &mut primary => match a {
            Ok(v) => Ok(v),
            Err(e) => alternate.await.map_err(|other| anyhow::anyhow!("{e}; {other}")),
        },
        b = &mut alternate => match b {
            Ok(v) => Ok(v),
            Err(e) => primary.await.map_err(|other| anyhow::anyhow!("{other}; {e}")),
        },
    }
}

/// Race primary/alternate routes with a bounded grace window so a fast-handshake
/// but lossy route (e.g. udp6 with 25% loss) cannot preempt a cleaner route (e.g. udp4/overlay).
/// Only the selected connection sends the application Hello.
async fn prefer_native_route<T: Clone, Q>(
    native: impl std::future::Future<Output = Result<T>>,
    overlay: impl std::future::Future<Output = Result<T>>,
    grace: Duration,
    sample: impl Fn(T) -> Q,
    better: impl Fn(&Q::Output, &Q::Output) -> bool,
) -> Result<T>
where
    Q: std::future::Future,
{
    tokio::pin!(native, overlay);
    tokio::select! {
        biased;
        n = &mut native => match n {
            Ok(n) => {
                let compare = async {
                    let measure_native = async { Ok::<_, anyhow::Error>(sample(n.clone()).await) };
                    let measure_overlay = async {
                        let o = overlay.await?;
                        let quality = sample(o.clone()).await;
                        Ok::<_, anyhow::Error>((o, quality))
                    };
                    let (native_quality, (o, overlay_quality)) =
                        tokio::try_join!(measure_native, measure_overlay)?;
                    Ok::<_, anyhow::Error>((!better(&native_quality, &overlay_quality)).then_some(o))
                };
                match tokio::time::timeout(grace, compare).await {
                    Ok(Ok(Some(o))) => Ok(o),
                    _ => Ok(n),
                }
            }
            Err(e) => overlay.await.map_err(|other| anyhow::anyhow!("{e}; {other}")),
        },
        o = &mut overlay => match o {
            Ok(o) => {
                let compare = async {
                    let measure_overlay = async { Ok::<_, anyhow::Error>(sample(o.clone()).await) };
                    let measure_native = async {
                        let n = native.await?;
                        let quality = sample(n.clone()).await;
                        Ok::<_, anyhow::Error>((n, quality))
                    };
                    let ((n, native_quality), overlay_quality) =
                        tokio::try_join!(measure_native, measure_overlay)?;
                    Ok::<_, anyhow::Error>(better(&native_quality, &overlay_quality).then_some(n))
                };
                match tokio::time::timeout(grace, compare).await {
                    Ok(Ok(Some(n))) => Ok(n),
                    _ => Ok(o),
                }
            }
            Err(e) => native.await.map_err(|other| anyhow::anyhow!("{other}; {e}")),
        }
    }
}

async fn dial_session(
    ep: &quinn::Endpoint,
    sock: &std::net::UdpSocket,
    local_port: u16,
    target: SocketAddr,
    fallback: Option<SocketAddr>,
    secret: &str,
) -> Result<(quinn::Connection, SocketAddr)> {
    let is_overlay = |a: &SocketAddr| a.ip().is_loopback() && (30001..=30254).contains(&a.port());
    let alt = fallback.filter(|a| *a != target);
    let overlay = alt.filter(is_overlay).or_else(|| is_overlay(&target).then_some(target));
    let port = std::env::var("UULITE_QUIC_PORT").ok()
        .and_then(|s| s.parse::<u16>().ok()).filter(|p| *p != 0).unwrap_or(48200);
    let dial = |addr: SocketAddr| async move {
        let addr_norm = uu_net::normalize_connect_addr(ep, addr);
        let handshake = ep.connect(addr_norm, "uulite-v3.local")?;
        let conn = tokio::time::timeout(Duration::from_millis(5500), handshake)
            .await.map_err(|_| anyhow::anyhow!("QUIC handshake timeout for {addr}"))??;
        Ok::<_, anyhow::Error>((conn, addr))
    };
    let Some(ov) = overlay else {
        return match alt {
            Some(other) => first_connected(dial(target), dial(other)).await,
            None => dial(target).await,
        };
    };

    let primary_native = (!is_overlay(&target)).then_some(target).or(alt.filter(|a| !is_overlay(a)));
    // A peer can advertise native IPv6 even if its current EasyTier path is UDP4.
    // Keep this candidate when the UI also has a LAN address for the same peer.
    let advertised_v6 = std::env::var("UULITE_NATIVE_V6_CANDIDATE").ok()
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|a| Some(*a) != primary_native)
        .filter(|a| matches!(a, SocketAddr::V6(v6) if uu_net::is_global_unicast_ipv6(*v6.ip())));

    let dial_native = |addr: SocketAddr| async move {
        if let SocketAddr::V6(v6) = addr {
            if uu_net::is_global_unicast_ipv6(*v6.ip()) {
                if uu_net::detect_outbound_global_ipv6(v6).is_none() {
                    bail!("no usable local IPv6 route");
                }
                // The transport handshake and authenticated punch signal
                // run together; neither waits for the other to start.
                let attempt = dial(addr);
                tokio::pin!(attempt);
                return tokio::select! {
                    result = &mut attempt => result,
                    _ = try_ipv6_hole_punch(ep, sock, local_port, v6, ov, secret) => attempt.await,
                };
            }
        }
        dial(addr).await
    };
    let discovered_cands = crate::et::probe_route_candidates(ov.port(), port).await;
    let live_v4 = discovered_cands.0.v4
        .filter(|a| Some(*a) != primary_native && Some(*a) != advertised_v6);
    let live_v6 = discovered_cands.0.v6
        .filter(|a| Some(*a) != primary_native && Some(*a) != advertised_v6);
    let v4_cand = primary_native.filter(|a| a.is_ipv4()).or(live_v4);
    let v6_cand = primary_native.filter(|a| a.is_ipv6()).or(advertised_v6).or(live_v6);

    let best_native = async {
        match (v4_cand, v6_cand) {
            (Some(v4), Some(v6)) => {
                prefer_native_route(
                    dial_native(v4),
                    dial_native(v6),
                    Duration::from_millis(650),
                    |(conn, addr)| async move {
                        let q = uu_net::route_quality::sample(&conn).await;
                        info!(
                            "route probe: {} delay={}ms loss={}/{} ({}%) score={}",
                            addr, q.delay_ms, q.loss_signals, q.sent, q.loss_pct(), q.score()
                        );
                        q
                    },
                    uu_net::route_quality::is_better,
                )
                .await
            }
            (Some(a), None) | (None, Some(a)) => dial_native(a).await,
            (None, None) => bail!("no registered native route"),
        }
    };
    let overlay_dial = async {
        if v4_cand.is_some() || v6_cand.is_some() {
            // Let native candidate start slightly ahead without starving overlay comparison.
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        dial(ov).await
    };
    match prefer_native_route(
        best_native,
        overlay_dial,
        Duration::from_millis(650),
        |(conn, addr)| async move {
            let q = uu_net::route_quality::sample(&conn).await;
            info!(
                "route probe: {} delay={}ms loss={}/{} ({}%) score={}",
                addr, q.delay_ms, q.loss_signals, q.sent, q.loss_pct(), q.score()
            );
            q
        },
        uu_net::route_quality::prefer_native,
    ).await {
        Ok(winner) => Ok(winner),
        Err(e) => {
            let (_, tunnel) = crate::et::probe_route(ov.port(), port).await;
            let reason = match tunnel {
                Some(t) if t.proto == "relay" => "设备可见，P2P 打洞尚未成功".to_string(),
                Some(t) => format!("找到 {} 直连，但远端 QUIC 握手失败", t.proto.to_uppercase()),
                None => "未发现远端直连路径，请检查两端网络状态".to_string(),
            };
            warn!("direct connection failed: {reason} ({e})");
            bail!("[P2P] {reason}")
        }
    }
}

/// Executes a 1-RTT bidirectional IPv6 UDP hole-punch via the EasyTier fallback channel so both
/// endpoints' home-router IPv6 SPI firewalls admit direct native IPv6 QUIC packets.
/// Returns `false` immediately (0ms) if this host has no global unicast IPv6 route to `target_v6`.
async fn try_ipv6_hole_punch(
    endpoint: &quinn::Endpoint,
    client_punch_sock: &std::net::UdpSocket,
    local_port: u16,
    target_v6: std::net::SocketAddrV6,
    fallback: SocketAddr,
    room_secret: &str,
) -> bool {
    let Some(my_v6) = uu_net::detect_outbound_global_ipv6(target_v6) else {
        info!("IPv6 punch: no local global unicast IPv6 route to {target_v6}, skipping direct IPv6 dial");
        return false;
    };
    let my_public_ep = std::net::SocketAddrV6::new(my_v6, local_port, 0, 0);
    // Step 1: Open our own router's outbound IPv6 SPI firewall entry for [my_v6]:local_port -> target_v6.
    let _ = client_punch_sock.send_to(b"UUPUNCH!", target_v6);

    // Step 2: Ask the host (over EasyTier fallback) to emit 3 matching UDP probes back to my_public_ep.
    let dial_fb = uu_net::normalize_connect_addr(endpoint, fallback);
    let punch_res = tokio::time::timeout(Duration::from_millis(650), async {
        let conn = endpoint.connect(dial_fb, "uulite-v3.local")?.await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(
            &mut send,
            &ControlMsg::PunchReq {
                room_token: room_secret.to_string(),
                peer_addr: SocketAddr::V6(my_public_ep).to_string(),
            },
        )
        .await?;
        let resp: ControlMsg = read_frame(&mut recv).await?;
        conn.close(0u32.into(), b"punch_done");
        Ok::<bool, anyhow::Error>(matches!(resp, ControlMsg::PunchResp { ok: true }))
    })
    .await;

    match punch_res {
        Ok(Ok(true)) => {
            info!(
                "IPv6 punch: host acknowledged probe toward {} -> dialing direct IPv6 {}",
                my_public_ep, target_v6
            );
            tokio::time::sleep(Duration::from_millis(18)).await;
            let _ = client_punch_sock.send_to(b"UUPUNCH!", target_v6);
        }
        Ok(Ok(false)) => {
            info!("IPv6 punch: host did not punch (older host or invalid addr), still trying direct IPv6");
        }
        other => {
            info!(
                "IPv6 punch signaling via {} skipped/timed out ({:?}), trying direct IPv6",
                fallback,
                other.err()
            );
        }
    }
    true
}

/// Probe only known addresses for this peer, on a separate connection.
/// A successful test must still be followed by a normal authenticated Hello.
async fn alternate_route(
    ep: quinn::Endpoint, active: quinn::Connection, addr: SocketAddr,
    target: SocketAddr, fallback: Option<SocketAddr>,
) -> Option<(quinn::Connection, SocketAddr)> {
    let native = std::env::var("UULITE_NATIVE_V6_CANDIDATE").ok()
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|a| matches!(a, SocketAddr::V6(v) if uu_net::is_global_unicast_ipv6(*v.ip())));
    let ov_port = [Some(target), fallback].into_iter().flatten()
        .find(|a| a.ip().is_loopback() && (30001..=30254).contains(&a.port()))
        .map(|a| a.port());
    let (discovered, tunnel) = match ov_port {
        Some(p) => crate::et::probe_route_candidates(p, 48200).await,
        None => (crate::et::DirectCandidates::default(), None),
    };
    let mut seen = HashSet::from([addr]);
    // Prefer direct IPv4 first when switching away from a lossy path, then other known routes.
    let candidates = [discovered.v4, Some(target), fallback, discovered.v6, native];
    for other in candidates.into_iter().flatten() {
        if !seen.insert(other) { continue; }
        if other.ip().is_loopback() {
            if !(30001..=30254).contains(&other.port()) { continue; }
            if !tunnel.as_ref().is_some_and(|t| matches!(t.proto.as_str(),
                "udp" | "udp6" | "quic" | "quic6" | "wg" | "tcp" | "tcp6")) { continue; }
            // Avoid bouncing from a lossy direct IPv6 path onto an overlay running the same udp6 tunnel
            // when another direct address family is still left to try.
            if addr.is_ipv6() && tunnel.as_ref().is_some_and(|t| t.proto == "udp6")
                && candidates.into_iter().flatten().any(|c| c.is_ipv4() && !c.ip().is_loopback() && c != addr)
            {
                continue;
            }
        }
        if let Ok(Some(conn)) = tokio::time::timeout(Duration::from_millis(800),
            crate::link_health::probe(&ep, &active, other)).await {
            return Some((conn, other));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn quic_client_loop(
    switch: Arc<Mutex<crate::link_health::Switch>>,
    target: SocketAddr,
    epoch: u64,
    presented_epoch: Arc<AtomicU64>,
    viewer_window: std::sync::Weak<Window>,
    room_secret: String,
    opts: ViewerOpts,
    view_only_flag: Arc<AtomicBool>,
    fast_reconnect_flag: Arc<AtomicBool>,
    mode_switch_ms: Arc<AtomicU64>,
    client_hevc_hw: bool,
    use_d3d: Arc<AtomicBool>,
    shared_d3d: Option<SharedD3d11Device>,
    fb: Arc<Mutex<FrameSlot>>,
    dirty: Arc<AtomicBool>,
    redraw_queued: Arc<AtomicBool>,
    host_clip_files_capable: Arc<AtomicBool>,
    host_drag_capable: Arc<AtomicBool>,
    drop_cap: Arc<AtomicBool>,
    active_conn: Arc<Mutex<Option<quinn::Connection>>>,
    present_us_acc: Arc<AtomicU64>,
    present_cnt: Arc<AtomicU32>,
    last_file_rel: Arc<Mutex<String>>,
    audio_player: Arc<WasapiPlayer>,
    ctrl_rx_shared: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<ControlMsg>>>,
    ack_rx_shared: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<ControlMsg>>>,
    files: FileQueue,
    bulk_rx_shared: Arc<tokio::sync::Mutex<mpsc::Receiver<ControlMsg>>>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    ack_tx: mpsc::UnboundedSender<ControlMsg>,
    proxy: tao::event_loop::EventLoopProxy<ViewerEvent>,
) -> Result<()> {
    let dial_started = Instant::now();
    let prepared = switch.lock().ok().and_then(|mut s| s.next.take());
    let (endpoint, conn, active_target) = if let Some(next) = prepared.filter(|p| p.1.close_reason().is_none()) {
        next
    } else {
        let (ep, local, sock) = uu_net::create_quic_endpoint_with_punch(0)?;
        let (conn, addr) = dial_session(
            &ep, &sock, local.port(), target, opts.fallback, &room_secret
        ).await?;
        (ep, conn, addr)
    };
    info!("direct QUIC handshake complete route={} elapsed_ms={} rtt_ms={}",
        uu_proto::classify_link_addr(&active_target), dial_started.elapsed().as_millis(),
        conn.rtt().as_millis());
    if let Ok(mut slot) = active_conn.lock() {
        *slot = Some(conn.clone());
    }
    let link_label = uu_proto::classify_link_addr(&active_target);
    let _ = proxy.send_event(ViewerEvent::LinkMode(link_label.to_string()));
    info!("connected over QUIC to {} ({})", active_target, link_label);

    let (mut send, mut recv) = conn.open_bi().await?;
    let _ = send.set_priority(20);
    let client_name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "uulite-client".into());
    // Persistent machine ID (MachineGuid + hostname SHA-256) distinguishes different physical PCs
    // cleanly for single-controller locking while letting the exact same PC recover after a blip.
    let client_id = crate::service::hwid();
    let cur_view_only = view_only_flag.load(Ordering::Relaxed);
    let virtual_display = std::env::var("UULITE_VIRTUAL_DISPLAY").as_deref() == Ok("1");
    if virtual_display {
        write_frame(&mut send, &ControlMsg::VirtualDisplayRequest).await?;
    }
    let prefer_codec = if client_hevc_hw {
        VideoCodec::Hevc
    } else {
        VideoCodec::H264
    };
    write_frame(
        &mut send,
        &ControlMsg::Hello {
            room_token: room_secret,
            client_id,
            client_name,
            view_only: cur_view_only,
            takeover: false,
            want_width: opts.width,
            want_height: opts.height,
            want_fps: opts.fps,
            want_kbps: opts.kbps,
            prefer_codec,
        },
    )
    .await?;

    let welcome: ControlMsg = tokio::time::timeout(Duration::from_secs(if virtual_display { 30 } else { 12 }), read_frame(&mut recv))
        .await
        .map_err(|_| anyhow::anyhow!("[PRE_WELCOME] timed out waiting for host"))?
        .map_err(|e| if virtual_display {
            anyhow::anyhow!("host rejected session: VDD|未收到虚拟屏请求的响应。请确认被控端已更新并启用无屏主机支持。")
        } else {
            anyhow::anyhow!("[PRE_WELCOME] {e}")
        })?;
    let (init_w, init_h, codec) = match welcome {
        ControlMsg::Welcome {
            host_name,
            width,
            height,
            fps,
            codec,
            backend,
        } => {
            info!(
                "welcome from {} ({}x{}@{}fps, codec={:?}, backend={:?})",
                host_name, width, height, fps, codec, backend
            );
            let _ = proxy.send_event(ViewerEvent::AwaitingFrame { epoch, host: host_name.clone() });
            let _ = proxy.send_event(ViewerEvent::CodecInfo(codec, Some(backend)));
            let _ = proxy.send_event(ViewerEvent::Geometry(width, height));
            (width, height, codec)
        }
        ControlMsg::Reject { reason } => {
            conn.close(0u32.into(), b"rejected");
            bail!("host rejected session: {reason}");
        }
        _ => bail!("unexpected handshake response"),
    };

    let first_frame_deadline = tokio::time::Instant::now() + FIRST_FRAME_TIMEOUT;

    // 3-tier biased writer + dedicated out-of-band bulk uni-stream (`UFC3`):
    // - `writer_handle` handles ONLY interactive input/control (`ctrl_rx`) + `FrameAck` (`ack_rx`)
    //   (plus legacy fallback bulk if connected to a pre-v3.9.14 host).
    // - `bulk_handle` uploads `FilePush` / `ClipboardFiles` / `ClipboardImage` over a dedicated
    //   low-priority QUIC `open_uni()` stream with gentle WAN pacing so dragging a 15-30 MB file
    //   NEVER blocks `FrameAck`, clicks, keys, or video frames!
    host_clip_files_capable.store(false, Ordering::Release);
    drop_cap.store(false, Ordering::Release);
    host_drag_capable.store(false, Ordering::Release);
    let host_bulk_uni_capable = Arc::new(AtomicBool::new(false));
    let host_fast_ack_capable = Arc::new(AtomicBool::new(false));
    let rtt_ms = Arc::new(AtomicU64::new(RTT_UNMEASURED));
    let rtt_jitter_x10 = Arc::new(AtomicU32::new(0));
    let last_ctrl_rx_us = Arc::new(AtomicU64::new(now_us()));
    let bulk_uploading = Arc::new(AtomicBool::new(false));
    let bulk_up_wr = bulk_uploading.clone();
    let (legacy_bulk_tx, mut legacy_bulk_rx) = mpsc::channel::<ControlMsg>(1);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let first_frame_decoded = Arc::new(AtomicBool::new(false));
    let first_frame_timed_out = Arc::new(AtomicBool::new(false));
    {
        // Start this before accepting video: a peer can keep the control channel alive
        // without ever opening a readable video stream. Closing QUIC wakes both readers.
        let mut stop = stop_rx.clone();
        let conn = conn.clone();
        let decoded = first_frame_decoded.clone();
        let timed_out = first_frame_timed_out.clone();
        let refresh = ctrl_tx.clone();
        let mut retry_stop = stop_rx.clone();
        let retry_decoded = first_frame_decoded.clone();
        let retry_conn = conn.clone();
        tokio::spawn(async move {
            for delay in [1500, 3500] {
                tokio::select! {
                    _ = retry_stop.changed() => break,
                    _ = retry_conn.closed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {
                        if retry_decoded.load(Ordering::Acquire) { break; }
                        info!("viewer: waiting for initial decode, requesting a fresh keyframe");
                        if refresh.send(ControlMsg::RequestKeyframe).is_err() { break; }
                    }
                }
            }
        });
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.changed() => {}
                _ = conn.closed() => {}
                _ = tokio::time::sleep_until(first_frame_deadline) => {
                    if *stop.borrow() || conn.close_reason().is_some() {
                        return;
                    }
                    let presented = presented_epoch.load(Ordering::Acquire);
                    let decoded = decoded.load(Ordering::Acquire);
                    let minimized = viewer_window.upgrade().is_some_and(|window| window.is_minimized());
                    if !first_frame_deadline_satisfied(epoch, presented, decoded, minimized) {
                        warn!("viewer: first frame timeout epoch={epoch} decoded={decoded} presented_epoch={presented} minimized={minimized}");
                        timed_out.store(true, Ordering::Release);
                        conn.close(2u32.into(), b"first_frame_timeout");
                    }
                }
            }
        });
    }
    let (jobs, mut jobs_rx) = mpsc::channel::<Job>(16);
    let (cancel, mut cancel_rx) = mpsc::channel::<()>(1);
    if let Ok(mut slot) = files.lock() { *slot = Some((jobs, cancel)); }
    let (reply_tx, mut replies) = mpsc::channel::<ControlMsg>(1);
    let file_cap = Arc::new(AtomicBool::new(false));
    {
        let conn = conn.clone();
        let cap = file_cap.clone();
        let mut stop = stop_rx.clone();
        let legacy = legacy_bulk_tx.clone();
        let ctrl = ctrl_tx.clone();
        let rel = last_file_rel.clone();
        let proxy = proxy.clone();
        tokio::spawn(async move {
            let notify = |s| { let _ = proxy.send_event(ViewerEvent::Toast(s)); };
            let transfers = async {
                let mut legacy_ok = true;
                loop {
                    let job = tokio::select! {
                        biased;
                        _ = cancel_rx.recv() => {
                            while jobs_rx.try_recv().is_ok() {}
                            if cancel_rx.is_closed() { break; }
                            notify("已清空文件队列".into());
                            continue;
                        }
                        next = jobs_rx.recv() => match next { Some(j) => j, None => break }
                    };
                    let is_drop = matches!(&job, Job::Drop(..));
                    let name = match &job {
                        Job::Upload(p) | Job::Drop(p, _) => p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                        Job::Download(n) => n.clone(),
                    };
                    notify(format!("正在传输 {name}"));
                    if !cap.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    let result = if cap.load(Ordering::Acquire) {
                        let downloads = local_download_dir();
                        tokio::select! {
                            _ = cancel_rx.recv() => {
                                while jobs_rx.try_recv().is_ok() {}
                                notify("已请求停止并清空队列；已保存的文件会保留".into());
                                continue;
                            }
                            res = transfer::client(&conn, &job, &downloads, notify) => res,
                        }
                    } else if legacy_ok {
                        // Old replies have no ID. Never apply a late ACK to a different file.
                        tokio::select! {
                            _ = cancel_rx.recv() => {
                                legacy_ok = false;
                                while jobs_rx.try_recv().is_ok() {}
                                notify("已清空队列，旧版传输可能仍会完成，重新连接后可继续传输".into());
                                continue;
                            }
                            result = tokio::time::timeout(Duration::from_secs(120),
                                legacy_transfer(job, &legacy, &ctrl, &mut replies)) => {
                                result.unwrap_or_else(|_| {
                                    legacy_ok = false;
                                    Err(anyhow::anyhow!("旧版传输超时，请重新连接"))
                                })
                            }
                        }
                    } else {
                        Err(anyhow::anyhow!("请重连后继续旧版文件传输"))
                    };
                    match result {
                        Ok(None) => {
                            let rel_path = rel.lock().map(|p| p.clone()).unwrap_or_default();
                            let _ = ctrl.send(ControlMsg::FileListReq { rel_path });
                            if is_drop {
                                notify(format!("{name} 已上传，未自动放入时可在共享目录取回"));
                            } else {
                                notify(format!("已上传 {name} 至远端共享目录"));
                            }
                        }
                        Ok(Some(saved)) => {
                            let file_name = saved.file_name().map(|n| n.to_string_lossy());
                            let file_name = file_name.as_deref().unwrap_or(&name);
                            notify(format!("已下载 {file_name} 至 Downloads/UULite"));
                        }
                        Err(e) => notify(format!("文件传输失败 {name} · {e}")),
                    }
                }
            };
            tokio::select! {
                _ = stop.changed() => {}
                _ = conn.closed() => {}
                _ = transfers => {}
            }
        });
    }
    let mut writer_stop = stop_rx.clone();
    let conn_wr = conn.clone();
    let fast_ack_wr = host_fast_ack_capable.clone();
    let writer_handle = tokio::spawn(async move {
        let mut ack_rx = ack_rx_shared.lock().await;
        let mut ctrl_rx = ctrl_rx_shared.lock().await;
        while ack_rx.try_recv().is_ok() {}
        let mut keep_ctrl = Vec::new();
        while let Ok(m) = ctrl_rx.try_recv() {
            if !matches!(
                m,
                ControlMsg::MouseMove { .. }
                    | ControlMsg::ClipboardText { .. }
                    | ControlMsg::MouseRelative { .. }
                    | ControlMsg::MouseButton { .. }
                    | ControlMsg::MouseWheel { .. }
                    | ControlMsg::KeyEvent { .. }
                    | ControlMsg::Ping { .. }
                    | ControlMsg::GamepadInput(_)
                    | ControlMsg::FrameAck { .. }
                    | ControlMsg::Reject { .. }
            ) {
                keep_ctrl.push(m);
            }
        }
        for m in keep_ctrl {
            if write_frame(&mut send, &m).await.is_err() {
                return;
            }
        }
        // Coalesce while frames arrive. A burst on the return path can
        // otherwise lose the whole credit window including the 24ms tail.
        let mut trailing_ack: Option<(u64, tokio::time::Instant, usize)> = None;
        loop {
            tokio::select! {
                biased;
                _ = writer_stop.changed() => {
                    if *writer_stop.borrow() { break; }
                }
                ctrl = ctrl_rx.recv() => {
                    let Some(msg) = ctrl else { break; };
                    if matches!(msg, ControlMsg::RequestKeyframe)
                        && fast_ack_wr.load(Ordering::Acquire)
                    {
                        let _ = conn_wr.send_datagram(vec![b'U', b'I'].into());
                    }
                    if write_frame(&mut send, &msg).await.is_err() {
                        break;
                    }
                }
                ack = ack_rx.recv() => {
                    let Some(mut msg) = ack else { break; };
                    // Coalesce bursty FrameAcks so reverse control traffic stays minimal.
                    if let ControlMsg::FrameAck { mut seq } = msg {
                        while let Ok(ControlMsg::FrameAck { seq: next }) = ack_rx.try_recv() {
                            seq = seq.max(next);
                        }
                        if fast_ack_wr.load(Ordering::Acquire) {
                            let mut pkt = [0u8; 10];
                            pkt[0] = b'U';
                            pkt[1] = b'K';
                            pkt[2..10].copy_from_slice(&seq.to_le_bytes());
                            let _ = conn_wr.send_datagram(pkt.to_vec().into());
                            trailing_ack =
                                Some((seq, tokio::time::Instant::now() + Duration::from_millis(24), 0));
                            continue;
                        }
                        msg = ControlMsg::FrameAck { seq };
                    }
                    if write_frame(&mut send, &msg).await.is_err() {
                        break;
                    }
                }
                _ = async {
                    if let Some((_, deadline, _)) = trailing_ack {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if let Some((seq, _, n)) = trailing_ack.take() {
                        if fast_ack_wr.load(Ordering::Acquire) {
                            let mut pkt = [0u8; 10];
                            pkt[0] = b'U';
                            pkt[1] = b'K';
                            pkt[2..10].copy_from_slice(&seq.to_le_bytes());
                            let _ = conn_wr.send_datagram(pkt.to_vec().into());
                            if let Some(ms) = uu_net::video_rate::ack_retry_ms(n) {
                                trailing_ack = Some((seq, tokio::time::Instant::now() + Duration::from_millis(ms), n + 1));
                            }
                        }
                    }
                }
                bulk = legacy_bulk_rx.recv() => {
                    let Some(msg) = bulk else { break; };
                    let rtt_ms = conn_wr.rtt().as_millis();
                    let rate = if rtt_ms < 15 { 0 } else { 2_500_000 };
                    bulk_up_wr.store(true, Ordering::Release);
                    let res = write_frame_bulk_paced(&mut send, &msg, rate).await;
                    bulk_up_wr.store(false, Ordering::Release);
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut bulk_stop = stop_rx.clone();
    let conn_bulk = conn.clone();
    let bulk_uni_cap_wr = host_bulk_uni_capable.clone();
    let bulk_handle = tokio::spawn(async move {
        let mut bulk_rx = bulk_rx_shared.lock().await;
        loop {
            tokio::select! {
                _ = bulk_stop.changed() => {
                    if *bulk_stop.borrow() { break; }
                }
                bulk = bulk_rx.recv() => {
                    let Some(msg) = bulk else { break; };
                    if bulk_uni_cap_wr.load(Ordering::Acquire) {
                        match conn_bulk.open_uni().await {
                            Ok(mut uni) => {
                                let _ = uni.set_priority(-10);
                                let rtt_ms = conn_bulk.rtt().as_millis();
                                // Full line speed on LAN; gentle 2.5 MB/s (20 Mbps) pacing on WAN/P2P
                                // so EasyTier UDP buffers never bloat while a 15-30 MB file uploads.
                                let rate = if rtt_ms < 15 { 0 } else { 2_500_000 };
                                if let Err(e) = write_frame_bulk_paced(&mut uni, &msg, rate).await {
                                    warn!("viewer: out-of-band bulk stream write failed: {e}");
                                } else {
                                    let _ = uni.finish();
                                }
                            }
                            Err(e) => {
                                warn!("viewer: open_uni for bulk upload failed: {e}");
                                break;
                            }
                        }
                    } else if legacy_bulk_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Advertise Out-of-Band Bulk Stream (`UFC3`), ClipboardFiles (`UFC2`) & RS-FEC (`UFEC`)
    // 4 times over 650ms so both v3.9.14+ and older hosts negotiate cleanly even under loss!
    {
        let conn_cap = conn.clone();
        let mut cap_stop = stop_rx.clone();
        tokio::spawn(async move {
            for &delay_ms in &[0u64, 150, 200, 300] {
                if delay_ms > 0 {
                    tokio::select! {
                        _ = cap_stop.changed() => { if *cap_stop.borrow() { return; } }
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
                let _ = conn_cap.send_datagram(transfer::DROP_CAP.to_vec().into());
                let _ = conn_cap.send_datagram(transfer::CAP.to_vec().into());
                let _ = conn_cap.send_datagram(crate::log_bundle::CAP.to_vec().into());
                let _ = conn_cap.send_datagram(uu_proto::fec::CAP_PROBE_V3.to_vec().into());
                let _ = conn_cap.send_datagram(uu_proto::fec::CAP_PROBE_V2.to_vec().into());
                let _ = conn_cap.send_datagram(uu_proto::fec::FEC_CAP_PROBE.to_vec().into());
                let _ = conn_cap.send_datagram(uu_proto::fec::DRAG_CAP_PROBE.to_vec().into());
                let _ = conn_cap.send_datagram(uu_proto::fec::FAST_ACK_CAP_PROBE.to_vec().into());
            }
        });
    }

    // Audio + Remote-Cursor + RS-FEC Video + UDP Pong datagram receiver task
    // (zero-HoL-blocking `UF` RS-FEC video shards, `UA` stereo ADPCM, `UC` cursor, `UP` pong & capability echoes).
    let (fec_dg_tx, mut fec_dg_rx) = mpsc::channel(512);
    let fec_queue_drops = Arc::new(AtomicU32::new(0));
    let drops_dg = fec_queue_drops.clone();
    let decode_wait_us = Arc::new(AtomicU64::new(0));
    let wait_st = decode_wait_us.clone();
    let (health_tx, mut health_rx) = tokio::sync::watch::channel(None);
    let conn_dgram = conn.clone();
    let audio_rx_player = audio_player.clone();
    let dgram_proxy = proxy.clone();
    let clip_files_dg = host_clip_files_capable.clone();
    let drag_cap_dg = host_drag_capable.clone();
    let bulk_uni_dg = host_bulk_uni_capable.clone();
    let fast_ack_dg = host_fast_ack_capable.clone();
    let rtt_dg = rtt_ms.clone();
    let jit_dg = rtt_jitter_x10.clone();
    let ctrl_rx_dg = last_ctrl_rx_us.clone();
    let log_bundle_sent = Arc::new(AtomicBool::new(false));
    let mut audio_stop = stop_rx.clone();
    tokio::spawn(async move {
        let mut prev_udp_rtt: Option<u64> = None;
        let mut udp_jitter_ema: f32 = 0.0;
        loop {
            tokio::select! {
                _ = audio_stop.changed() => {
                    if *audio_stop.borrow() { break; }
                }
                dg = conn_dgram.read_datagram() => {
                    match dg {
                        Ok(bytes) => {
                            if let Some((codec, backend)) = crate::link_health::parse_encoder(&bytes) {
                                let _ = dgram_proxy.send_event(ViewerEvent::EncoderReport(codec, backend));
                            } else if let Some(reply) = crate::link_health::parse_reply(&bytes) {
                                health_tx.send_if_modified(|last| {
                                    if last.is_some_and(|(n, _)| n >= reply.0) { return false; }
                                    *last = Some(reply);
                                    true
                                });
                            } else if bytes.as_ref() == transfer::DROP_CAP {
                                file_cap.store(true, Ordering::Release);
                                bulk_uni_dg.store(true, Ordering::Release);
                                drop_cap.store(true, Ordering::Release);
                            } else if bytes.as_ref() == transfer::CAP {
                                file_cap.store(true, Ordering::Release);
                            } else if bytes.as_ref() == crate::log_bundle::CAP {
                                if !log_bundle_sent.swap(true, Ordering::AcqRel) {
                                    let conn_log = conn_dgram.clone();
                                    let proxy_log = dgram_proxy.clone();
                                    let mut log_stop = audio_stop.clone();
                                    tokio::spawn(async move {
                                        // Wait until the session stabilizes so log exchange never starves the first frame
                                        // or amplifies rapid watchdog reconnect loops.
                                        tokio::select! {
                                            _ = log_stop.changed() => { return; }
                                            _ = conn_log.closed() => { return; }
                                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                                        }
                                        if *log_stop.borrow() || conn_log.close_reason().is_some() {
                                            return;
                                        }
                                        match crate::log_bundle::exchange_viewer(&conn_log).await {
                                            Ok(saved) => {
                                                let mb = saved.total_bytes as f64 / (1024.0 * 1024.0);
                                                let note = if saved.truncated_any {
                                                    format!("已接收对端日志 ({mb:.2} MB，部分超大文件取尾部)")
                                                } else {
                                                    format!("已接收对端全部日志 ({mb:.2} MB)")
                                                };
                                                let _ = proxy_log.send_event(ViewerEvent::Toast(note));
                                            }
                                            Err(e) => {
                                                warn!("viewer: full log exchange failed: {e}");
                                            }
                                        }
                                    });
                                }
                            } else if bytes.as_ref() == uu_proto::fec::CAP_PROBE_V3 {
                                clip_files_dg.store(true, Ordering::Release);
                                if !bulk_uni_dg.swap(true, Ordering::AcqRel) {
                                    info!("viewer: host confirmed v3.9.14 Out-of-Band Bulk Stream + ClipboardFiles (UFC3)");
                                }
                            } else if bytes.as_ref() == uu_proto::fec::CAP_PROBE_V2 {
                                if !clip_files_dg.swap(true, Ordering::AcqRel) {
                                    info!("viewer: host confirmed v3.9.9 ClipboardFiles + RS-FEC support (UFC2)");
                                }
                            } else if bytes.as_ref() == uu_proto::fec::DRAG_CAP_PROBE {
                                drag_cap_dg.store(true, Ordering::Release);
                            } else if bytes.as_ref() == uu_proto::fec::FAST_ACK_CAP_PROBE {
                                if !fast_ack_dg.swap(true, Ordering::AcqRel) {
                                    info!("viewer: host confirmed v3.9.29 Zero-HoL FrameAck/Ping/IDR Datagrams (UFK1)");
                                }
                            } else if bytes.len() == 10 && bytes[0] == b'U' && bytes[1] == b'P' {
                                let ts_us = u64::from_le_bytes([
                                    bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                                    bytes[8], bytes[9],
                                ]);
                                let now = now_us();
                                ctrl_rx_dg.store(now, Ordering::Relaxed);
                                let delta_ms = now.saturating_sub(ts_us) / 1000;
                                if let Some(prev) = prev_udp_rtt {
                                    let diff = prev.abs_diff(delta_ms) as f32;
                                    udp_jitter_ema = udp_jitter_ema * 0.72 + diff * 0.28;
                                    jit_dg.store(
                                        (udp_jitter_ema * 10.0).round() as u32,
                                        Ordering::Relaxed,
                                    );
                                }
                                prev_udp_rtt = Some(delta_ms);
                                rtt_dg.store(delta_ms, Ordering::Relaxed);
                            } else if bytes.len() > uu_proto::fec::FEC_HEADER_LEN
                                && bytes[0..2] == uu_proto::fec::FEC_MAGIC
                            {
                                match fec_dg_tx.try_send(bytes) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        drops_dg.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                                }
                            } else if bytes.len() == 12 && bytes[0] == b'U' && bytes[1] == b'C' {
                                let visible = (bytes[2] & 0x80) != 0;
                                let shape = bytes[2] & 0x7F;
                                let x = f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                                let y = f32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
                                if x.is_finite() && y.is_finite() {
                                    let _ = dgram_proxy.send_event(ViewerEvent::RemoteCursor {
                                        visible,
                                        shape,
                                        x,
                                        y,
                                    });
                                }
                            } else {
                                audio_rx_player.push_datagram(bytes.to_vec());
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });

    // Periodic RTT Ping probe (every 1s for smooth sparkline & jitter tracking).
    // Uses zero-HoL `UP` datagram when host supports `UFK1` so RTT reflects real UDP link latency.
    let ping_tx = ctrl_tx.clone();
    let conn_ping = conn.clone();
    let fast_ack_ping = host_fast_ack_capable.clone();
    let mut ping_stop = stop_rx.clone();
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = ping_stop.changed() => {
                    if *ping_stop.borrow() { break; }
                }
                _ = iv.tick() => {
                    let ts = now_us();
                    if fast_ack_ping.load(Ordering::Acquire) {
                        let mut pkt = [0u8; 10];
                        pkt[0] = b'U';
                        pkt[1] = b'P';
                        pkt[2..10].copy_from_slice(&ts.to_le_bytes());
                        let _ = conn_ping.send_datagram(pkt.to_vec().into());
                    } else if ping_tx
                        .send(ControlMsg::Ping { ts_us: ts })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    // Inbound control reader (ClipboardText, ClipboardImage, DisplayList, CursorShape, Pong, HostTelemetry, PrivacyScreenState, Reject, File transfer).
    let latest_host_tel = Arc::new(Mutex::new(HostTelemetry::default()));
    let mid_session_reject: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mid_reject_in = mid_session_reject.clone();
    let conn_in = conn.clone();
    let tel_in = latest_host_tel.clone();
    let ctrl_rx_in = last_ctrl_rx_us.clone();
    let proxy_in = proxy.clone();
    let rtt_in = rtt_ms.clone();
    let jitter_in = rtt_jitter_x10.clone();
    let file_rel_in = last_file_rel.clone();
    tokio::spawn(async move {
        let mut prev_rtt: Option<u64> = None;
        let mut jitter_ema: f32 = 0.0;
        while let Ok(msg) = read_frame::<_, ControlMsg>(&mut recv).await {
            ctrl_rx_in.store(now_us(), Ordering::Relaxed);
            match msg {
                ControlMsg::ClipboardText { text } => {
                    info!("viewer: received remote clipboard ({} bytes)", text.len());
                    let _ = proxy_in.send_event(ViewerEvent::Clipboard(text));
                }
                ControlMsg::ClipboardImage { jpeg } => {
                    info!("viewer: received remote clipboard image ({} bytes)", jpeg.len());
                    let _ = proxy_in.send_event(ViewerEvent::ClipboardImage(jpeg));
                }
                ControlMsg::ClipboardFiles { files } => {
                    info!("viewer: received {} remote clipboard file(s)", files.len());
                    let _ = proxy_in.send_event(ViewerEvent::ClipboardFiles(files));
                }
                ControlMsg::DisplayList {
                    displays,
                    active_index,
                } => {
                    let _ = proxy_in.send_event(ViewerEvent::DisplayList {
                        displays,
                        active_index,
                    });
                }
                ControlMsg::CursorShape { shape } => {
                    let _ = proxy_in.send_event(ViewerEvent::CursorShape(shape));
                }
                ControlMsg::Pong { ts_us } => {
                    let delta_ms = now_us().saturating_sub(ts_us) / 1000;
                    if let Some(prev) = prev_rtt {
                        let diff = prev.abs_diff(delta_ms) as f32;
                        jitter_ema = jitter_ema * 0.72 + diff * 0.28;
                        jitter_in.store((jitter_ema * 10.0).round() as u32, Ordering::Relaxed);
                    }
                    prev_rtt = Some(delta_ms);
                    rtt_in.store(delta_ms, Ordering::Relaxed);
                }
                ControlMsg::HostTelemetry(tel) => {
                    if let Ok(mut g) = tel_in.lock() {
                        *g = tel.clone();
                    }
                    let _ = proxy_in.send_event(ViewerEvent::HostTelemetry(tel));
                }
                ControlMsg::PrivacyScreenState { enabled, error } => {
                    let _ = proxy_in.send_event(ViewerEvent::PrivacyState { enabled, error });
                }
                ControlMsg::ControlModeResult {
                    controlling,
                    holder,
                } => {
                    let _ = proxy_in.send_event(ViewerEvent::ControlModeResult {
                        controlling,
                        holder,
                    });
                }
                ControlMsg::Reject { reason } => {
                    warn!("viewer: received mid-session host Reject: {reason}");
                    if let Ok(mut g) = mid_reject_in.lock() {
                        *g = Some(reason);
                    }
                    conn_in.close(0u32.into(), b"host_rejected");
                    break;
                }
                ControlMsg::FileListResp { entries, error } => {
                    let rel = file_rel_in
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let _ = proxy_in.send_event(ViewerEvent::FileList {
                        rel_path: rel,
                        entries,
                        error,
                    });
                }
                msg @ (ControlMsg::FileData { .. } | ControlMsg::FilePushAck { .. }) => {
                    let _ = reply_tx.try_send(msg);
                }
                _ => {}
            }
        }
    });

    // Receive incoming video frames on Tokio and hand off to a dedicated OS decode thread (`uulite-vdec`)
    // so COM/Media Foundation/D3D11VA stays pinned to a single MTA OS thread and NEVER blocks Tokio
    // network reads, QUIC MAX_STREAM_DATA replenishment, or mouse/audio datagrams.
    let mut video_rx = match conn.accept_uni().await {
        Ok(stream) => stream,
        Err(err) => {
            stop_viewer_io(&stop_tx, &active_conn, writer_handle, bulk_handle).await;
            if let Some(reason) = viewer_session_end_reason(&conn, &mid_session_reject, &first_frame_timed_out) {
                return Err(reason);
            }
            return Err(err.into());
        }
    };

    // Dedicated stats/title updater task (kept separate from `read_frame` so framing is never cancelled mid-packet!).
    let stat_rx_frames = Arc::new(AtomicU32::new(0));
    let stat_decoded_fps = Arc::new(AtomicU32::new(0));
    let stat_bytes_window = Arc::new(AtomicU64::new(0));
    let stat_bytes_total = Arc::new(AtomicU64::new(0));
    let stat_dec_us = Arc::new(AtomicU64::new(0));
    let stat_cur_w = Arc::new(AtomicU32::new(init_w));
    let stat_cur_h = Arc::new(AtomicU32::new(init_h));
    let stat_last_frame_us = Arc::new(AtomicU64::new(now_us()));
    let last_received = Arc::new(AtomicU64::new(now_us()));
    let rx_clock = last_received.clone();
    let stat_fec_rec = Arc::new(AtomicU64::new(0));
    let stat_fec_awaiting_idr = Arc::new(AtomicBool::new(false));
    let stat_fec_pending = Arc::new(AtomicU32::new(0));
    let stat_fec_ready = Arc::new(AtomicU32::new(0));

    {
        let rx_f = stat_rx_frames.clone();
        let dec_f = stat_decoded_fps.clone();
        let b_win = stat_bytes_window.clone();
        let b_tot = stat_bytes_total.clone();
        let d_us = stat_dec_us.clone();
        let p_us = present_us_acc.clone();
        let p_cnt = present_cnt.clone();
        let cw = stat_cur_w.clone();
        let ch = stat_cur_h.clone();
        let last_us = stat_last_frame_us.clone();
        let fec_rec_st = stat_fec_rec.clone();
        let fec_await_st = stat_fec_awaiting_idr.clone();
        let fec_pend_st = stat_fec_pending.clone();
        let fec_rdy_st = stat_fec_ready.clone();
        let ctrl_rx_st = last_ctrl_rx_us.clone();
        let rtt_st = rtt_ms.clone();
        let jit_st = rtt_jitter_x10.clone();
        let d3d_st = use_d3d.clone();
        let conn_st = conn.clone();
        let fast_rec_st = fast_reconnect_flag.clone();
        let mode_sw_st = mode_switch_ms.clone();
        let bulk_up_st = bulk_uploading.clone();
        let ctrl_st_tx = ctrl_tx.clone();
        let tel_st = latest_host_tel.clone();
        let link_st = link_label.to_string();
        let fallback = opts.fallback;
        let ep = endpoint.clone();
        let proxy_st = proxy.clone();
        let mut st_stop = stop_rx.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(1));
            iv.tick().await; // skip immediate t=0 tick
            let session_start = Instant::now();
            let mut fps_window = Instant::now();
            let mut prev_lost: u64 = 0;
            let mut baseline_rtt: Option<u64> = None;
            let mut high_rtt_streak: u32 = 0;
            let mut last_stall_log_s: u64 = 0;
            let mut reverse = crate::link_health::Loss::default();
            let initial = conn_st.stats();
            reverse.delta(&initial);
            let mut silence = crate::link_health::RxSilence::new(initial.udp_rx.datagrams, session_start);
            let mut path_watch = crate::link_health::PathWatch::default();
            let mut tick = 0u32;
            let mut next_probe = Instant::now();
            let mut probe = None::<tokio::task::JoinHandle<Option<(quinn::Connection, SocketAddr)>>>;
            loop {
                tokio::select! {
                    _ = st_stop.changed() => {
                        if *st_stop.borrow() { break; }
                    }
                    _ = iv.tick() => {
                        let elapsed_s = fps_window.elapsed().as_secs_f64().max(0.001);
                        fps_window = Instant::now();
                        let rx = rx_f.swap(0, Ordering::Relaxed);
                        let dfps = dec_f.swap(0, Ordering::Relaxed);
                        let bw = b_win.swap(0, Ordering::Relaxed);
                        let bt = b_tot.load(Ordering::Relaxed);
                        let dec_total_us = d_us.swap(0, Ordering::Relaxed);
                        let pres_total_us = p_us.swap(0, Ordering::Relaxed);
                        let pres_n = p_cnt.swap(0, Ordering::Relaxed);
                        let w = cw.load(Ordering::Relaxed);
                        let h = ch.load(Ordering::Relaxed);
                        let kb_s = ((bw as f64 / 1024.0) / elapsed_s).round() as u64;
                        let total_kb = bt / 1024;
                        let age_ms = now_us().saturating_sub(last_us.load(Ordering::Relaxed)) / 1000;
                        let ctrl_age_ms =
                            now_us().saturating_sub(ctrl_rx_st.load(Ordering::Relaxed)) / 1000;
                        let rtt = rtt_st.load(Ordering::Relaxed);
                        let ht = tel_st.lock().map(|g| g.clone()).unwrap_or_default();

                        let awaiting_idr = fec_await_st.load(Ordering::Relaxed);
                        // A peer can disappear with zero declared QUIC loss. Do not
                        // wait for the 12 s startup grace if even pings stop arriving.
                        let qs = conn_st.stats();
                        let now = Instant::now();
                        silence.observe(qs.udp_rx.datagrams, now);
                        let rx_age = now_us().saturating_sub(rx_clock.load(Ordering::Relaxed)) / 1000;
                        let switching = mode_sw_st.load(Ordering::Relaxed);
                        let blocked = bulk_up_st.load(Ordering::Acquire)
                            || (switching > 0 && now_us().saturating_div(1000).saturating_sub(switching) < 3000);
                        if silence.blackout(now, bt, ctrl_age_ms, rx_age, blocked) {
                            warn!("viewer: no incoming QUIC packets, control or video on {} for 4s, reconnecting", link_st);
                            fast_rec_st.store(true, Ordering::Release);
                            conn_st.close(2u32.into(), b"rx_blackout");
                            break;
                        }
                        // Active stall-breaker: if video has been silent >= 2s while control link is
                        // alive and either host is actively capturing OR FEC is waiting for an IDR,
                        // proactively poke RequestKeyframe!
                        if age_ms >= 2_000
                            && ctrl_age_ms < 4_000
                            && (ht.capture_fps >= 1.5 || awaiting_idr)
                        {
                            let _ = ctrl_st_tx.send(ControlMsg::RequestKeyframe);
                        }

                        // Auto link-recovery watchdog: detect route-hop high-RTT lockups, dead control
                        // channel (>9s no Pong/Telemetry), true video stalls (>11s while host IS actively
                        // capturing >= 2 FPS), OR stuck FEC awaiting_idr (>= 8s with 0 frames delivered).
                        // Never false-reconnects on a healthy static/idle 0-FPS desktop or during file upload!
                        if session_start.elapsed() >= Duration::from_secs(12)
                            && !bulk_up_st.load(Ordering::Acquire)
                        {
                            if should_watchdog_stall_reconnect(
                                ctrl_age_ms,
                                age_ms,
                                bt,
                                ht.capture_fps,
                            ) || (bt > 0 && age_ms >= 14_000 && awaiting_idr)
                            {
                                warn!(
                                    "viewer watchdog: link/video stalled (ctrl_age={}ms video_age={}ms hfps={:.1} awaiting_idr={}) on {}, triggering fast reconnect",
                                    ctrl_age_ms, age_ms, ht.capture_fps, awaiting_idr, link_st
                                );
                                fast_rec_st.store(true, Ordering::Release);
                                conn_st.close(2u32.into(), b"stall_reconnect");
                                break;
                            }
                            if rtt != RTT_UNMEASURED && rtt > 0 {
                                if rtt <= 120 {
                                    baseline_rtt = Some(match baseline_rtt {
                                        Some(b) => b.min(rtt),
                                        None => rtt,
                                    });
                                }
                                if let Some(base) = baseline_rtt {
                                    let thresh = (base * 3).max(260);
                                    let just_switched = (now_us() / 1000)
                                        .saturating_sub(mode_sw_st.load(Ordering::Relaxed))
                                        < 25_000;
                                    let limit_ticks = if just_switched { 5 } else { 8 };
                                    if rtt >= thresh {
                                        high_rtt_streak += 1;
                                        if high_rtt_streak >= limit_ticks {
                                            warn!(
                                                "viewer watchdog: RTT jumped to {}ms (baseline {}ms) for {}s on {}, fast reconnecting",
                                                rtt, base, high_rtt_streak, link_st
                                            );
                                            fast_rec_st.store(true, Ordering::Release);
                                            conn_st.close(2u32.into(), b"rtt_jump_reconnect");
                                            break;
                                        }
                                    } else {
                                        high_rtt_streak = 0;
                                    }
                                }
                            }
                        } else if rtt != RTT_UNMEASURED && rtt > 0 && rtt <= 120 {
                            baseline_rtt = Some(match baseline_rtt {
                                Some(b) => b.min(rtt),
                                None => rtt,
                            });
                        }
                        let jitter = jit_st.load(Ordering::Relaxed) as f32 / 10.0;
                        let dec_ms = if dfps > 0 {
                            (dec_total_us as f32 / dfps as f32) / 1000.0
                        } else {
                            0.0
                        };
                        let pres_ms = if pres_n > 0 {
                            (pres_total_us as f32 / pres_n as f32) / 1000.0
                        } else {
                            0.0
                        };
                        let reverse_sample = reverse.delta(&qs);
                        tick = tick.saturating_add(1);
                        let feedback = crate::link_health::Feedback {
                            tick, reverse: reverse_sample, rx, decoded: dfps, presented: pres_n,
                            decode_us: (dec_ms * 1000.0) as u32, present_us: (pres_ms * 1000.0) as u32,
                            age: rx_age.min(u32::MAX as u64) as u32,
                        };
                        let _ = conn_st.send_datagram(feedback.bytes().into());
                        let forward = *health_rx.borrow_and_update();
                        let impaired = bt > 0 && (awaiting_idr || (ht.capture_fps >= 5.0 &&
                            (rx_age > 240 || (rx as f32) < ht.capture_fps * 0.65)));
                        let bad = path_watch.observe(tick, forward, reverse_sample, impaired, blocked);
                        if !bad {
                            if let Some(task) = probe.take() { task.abort(); }
                        } else if probe.as_ref().is_some_and(|p| p.is_finished()) {
                            if let Ok(Some((next, addr))) = probe.take().unwrap().await {
                                if next.close_reason().is_none() && conn_st.close_reason().is_none() {
                                    if let Ok(mut state) = switch.lock() {
                                        state.next = Some((ep.clone(), next, addr));
                                        state.last = Some(Instant::now());
                                        info!("viewer: persistent directional loss on {}, switching to tested {}",
                                            link_st, uu_proto::classify_link_addr(&addr));
                                        fast_rec_st.store(true, Ordering::Release);
                                        conn_st.close(2u32.into(), b"direct_route_change");
                                        break;
                                    }
                                }
                            }
                        } else if probe.is_none() && forward.is_some() && Instant::now() >= next_probe
                            && switch.lock().is_ok_and(|s| s.last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60))) {
                            next_probe = Instant::now() + Duration::from_secs(10);
                            let endpoint = ep.clone();
                            let current = conn_st.clone();
                            probe = Some(tokio::spawn(async move {
                                tokio::time::timeout(Duration::from_secs(2),
                                    alternate_route(endpoint, current, active_target, target, fallback))
                                    .await.ok().flatten()
                            }));
                        }
                        let lost_d = qs.path.lost_packets.saturating_sub(prev_lost);
                        prev_lost = qs.path.lost_packets;
                        if rx > 0 {
                            let fec_r = fec_rec_st.swap(0, Ordering::Relaxed);
                            info!(
                                "viewer stats: [{}] {}x{} rx={} decoded_fps={} {}KB/s total={}KB age={}ms dec={:.1}ms pres={:.1}ms rtt={} jit={:.1} lost={} fec_rec={} hfps={:.0} henc={:.1}ms hkbps={}",
                                link_st,
                                w,
                                h,
                                rx,
                                dfps,
                                kb_s,
                                total_kb,
                                age_ms,
                                dec_ms,
                                pres_ms,
                                if rtt == RTT_UNMEASURED { -1 } else { rtt as i64 },
                                jitter,
                                lost_d,
                                fec_r,
                                ht.capture_fps,
                                ht.enc_ms,
                                ht.target_kbps
                            );
                        } else if age_ms >= 3_000 && bt > 0 {
                            let el_s = session_start.elapsed().as_secs();
                            if el_s >= last_stall_log_s.saturating_add(5) {
                                last_stall_log_s = el_s;
                                info!(
                                    "viewer stall diag: [{}] age={}ms ctrl_age={}ms rtt={} lost={} awaiting_idr={} fec_pend={} fec_rdy={} hfps={:.1} hkbps={}",
                                    link_st,
                                    age_ms,
                                    ctrl_age_ms,
                                    if rtt == RTT_UNMEASURED { -1 } else { rtt as i64 },
                                    lost_d,
                                    awaiting_idr,
                                    fec_pend_st.load(Ordering::Relaxed),
                                    fec_rdy_st.load(Ordering::Relaxed),
                                    ht.capture_fps,
                                    ht.target_kbps
                                );
                            }
                        }
                        let _ = proxy_st.send_event(ViewerEvent::Stats(HudStats {
                            w,
                            h,
                            fps: dfps,
                            kbps: kb_s,
                            rtt: if rtt == RTT_UNMEASURED { -1 } else { rtt as i64 },
                            jitter,
                            age_ms,
                            dec_ms,
                            pres_ms,
                            gap_ms: [0; 2],
                            local_drops: fec_queue_drops.swap(0, Ordering::Relaxed),
                            decode_wait_ms: wait_st.swap(0, Ordering::Relaxed) / 1000,
                            elapsed: session_start.elapsed().as_secs(),
                            d3d: d3d_st.load(Ordering::Relaxed),
                        }));
                    }
                }
            }
        });
    }

    let (vdec_tx, mut vdec_rx) = mpsc::channel::<VideoFrame>(1);
    let dec_use_d3d = use_d3d.clone();
    let dec_shared_d3d = shared_d3d.clone();
    let dec_fb = fb.clone();
    let dec_dirty = dirty.clone();
    let dec_redraw_queued = redraw_queued.clone();
    let dec_proxy = proxy.clone();
    let dec_ack_tx = ack_tx.clone();
    let dec_stat_us = stat_dec_us.clone();
    let dec_stat_last = stat_last_frame_us.clone();
    let dec_stat_fps = stat_decoded_fps.clone();
    let dec_first_frame = first_frame_decoded;
    let vdec_handle = std::thread::Builder::new()
        .name("uulite-vdec".into())
        .spawn(move || -> Result<()> {
            let mut cur_dec_codec = codec;
            let mut cur_dec_dims: (u32, u32) = (0, 0);
            let mut h264_nv12_dec = if dec_use_d3d.load(Ordering::Acquire)
                && matches!(codec, VideoCodec::H264 | VideoCodec::Hevc)
            {
                MfH264Decoder::new_for_codec_with_d3d(codec, dec_shared_d3d.clone()).ok()
            } else {
                None
            };
            let mut fallback_dec = if h264_nv12_dec.is_none() {
                Some(create_decoder(codec)?)
            } else {
                None
            };
            let mut work_slot = FrameSlot::new();
            let mut published_first_frame = false;

            while let Some(pkt) = vdec_rx.blocking_recv() {
                // Send FrameAck right as decode starts so host RTT overlaps with hardware decode
                // while channel capacity (2) preserves exact backpressure if decode ever falls behind.
                let _ = dec_ack_tx.send(ControlMsg::FrameAck { seq: pkt.seq });

                // Live mid-session decoder hot-swap on codec OR resolution change (e.g. Display 1 2K -> Display 2 1080p)
                // so D3D11VA hardware decoders never stall on MF_E_TRANSFORM_STREAM_CHANGE / stale reference frames.
                let dims_changed = cur_dec_dims.0 > 0
                    && cur_dec_dims.1 > 0
                    && pkt.width > 0
                    && pkt.height > 0
                    && (pkt.width != cur_dec_dims.0 || pkt.height != cur_dec_dims.1);
                if pkt.codec != cur_dec_codec || dims_changed {
                    let codec_changed = pkt.codec != cur_dec_codec;
                    cur_dec_codec = pkt.codec;
                    h264_nv12_dec = if dec_use_d3d.load(Ordering::Acquire)
                        && matches!(cur_dec_codec, VideoCodec::H264 | VideoCodec::Hevc)
                    {
                        MfH264Decoder::new_for_codec_with_d3d(cur_dec_codec, dec_shared_d3d.clone())
                            .ok()
                    } else {
                        None
                    };
                    fallback_dec = if h264_nv12_dec.is_none() {
                        create_decoder(cur_dec_codec).ok()
                    } else {
                        None
                    };
                    if codec_changed {
                        let _ = dec_proxy.send_event(ViewerEvent::CodecInfo(
                            cur_dec_codec,
                            // A frame identifies its codec, never the host's GPU vendor.
                            matches!(cur_dec_codec, VideoCodec::TileJpeg | VideoCodec::Lz4Bgra)
                                .then_some(EncoderBackend::Lz4Fallback),
                        ));
                    }
                }
                if pkt.width > 0 && pkt.height > 0 {
                    cur_dec_dims = (pkt.width, pkt.height);
                }

                let t_dec = Instant::now();
                let want_d3d = dec_use_d3d.load(Ordering::Acquire);
                let updated = if let Some(ref mut dec) = h264_nv12_dec {
                    if want_d3d {
                        match dec.decode_zero_copy(pkt.width, pkt.height, &pkt.data)? {
                            Some(DecodedVideoFrame::Gpu(gpu_frame)) => {
                                work_slot.fmt = FrameFormat::GpuNv12(gpu_frame);
                                {
                                    let mut guard = dec_fb.lock().unwrap();
                                    work_slot.epoch = epoch;
                                    std::mem::swap(&mut *guard, &mut work_slot);
                                }
                                true
                            }
                            Some(DecodedVideoFrame::CpuNv12 {
                                data: nv12,
                                width: dw,
                                height: dh,
                                stride,
                            }) => {
                                work_slot.data.resize(nv12.len(), 0);
                                work_slot.data.copy_from_slice(nv12);
                                work_slot.fmt = FrameFormat::Nv12 {
                                    width: dw as u32,
                                    height: dh as u32,
                                    stride,
                                };
                                {
                                    let mut guard = dec_fb.lock().unwrap();
                                    work_slot.epoch = epoch;
                                    std::mem::swap(&mut *guard, &mut work_slot);
                                }
                                true
                            }
                            None => false,
                        }
                    } else {
                        match dec.decode_to_nv12(pkt.width, pkt.height, &pkt.data)? {
                            Some((nv12, dw, dh, stride)) => {
                                uu_media::mf_codec::nv12_to_bgra_strided(
                                    nv12,
                                    dw,
                                    dh,
                                    stride,
                                    &mut work_slot.data,
                                );
                                work_slot.fmt = FrameFormat::Bgra {
                                    width: dw as u32,
                                    height: dh as u32,
                                };
                                {
                                    let mut guard = dec_fb.lock().unwrap();
                                    work_slot.epoch = epoch;
                                    std::mem::swap(&mut *guard, &mut work_slot);
                                }
                                true
                            }
                            None => false,
                        }
                    }
                } else if let Some(ref mut dec) = fallback_dec {
                    dec.decode_into_bgra(pkt.width, pkt.height, &pkt.data, &mut work_slot.data)?;
                    work_slot.fmt = FrameFormat::Bgra {
                        width: pkt.width,
                        height: pkt.height,
                    };
                    {
                        let mut guard = dec_fb.lock().unwrap();
                        work_slot.epoch = epoch;
                        std::mem::swap(&mut *guard, &mut work_slot);
                    }
                    true
                } else {
                    false
                };

                if updated {
                    if !published_first_frame {
                        published_first_frame = true;
                        dec_first_frame.store(true, Ordering::Release);
                    }
                    dec_stat_us.fetch_add(t_dec.elapsed().as_micros() as u64, Ordering::Relaxed);
                    dec_stat_last.store(now_us(), Ordering::Relaxed);
                    dec_dirty.store(true, Ordering::Release);
                    if !dec_redraw_queued.swap(true, Ordering::AcqRel) {
                        let _ = dec_proxy.send_event(ViewerEvent::FrameReady);
                    }
                    dec_stat_fps.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(())
        })?;

    // Dedicated cancel-safe reader task for reliable QUIC `video_rx`:
    // `read_frame` performs multiple `read_exact` awaits and MUST NEVER be polled directly
    // inside `tokio::select!`, or a 15ms FEC tick / datagram would cancel a half-read frame
    // and corrupt the stream framing ("invalid frame length")!
    let (rel_video_tx, mut rel_video_rx) = mpsc::channel::<Result<VideoFrame>>(32);
    let rel_stop = stop_rx.clone();
    tokio::spawn(async move {
        loop {
            match read_frame::<_, VideoFrame>(&mut video_rx).await {
                Ok(pkt) => {
                    if rel_video_tx.send(Ok(pkt)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = rel_video_tx.send(Err(e)).await;
                    break;
                }
            }
            if *rel_stop.borrow() {
                break;
            }
        }
    });

    let mut fec = uu_proto::fec::FecReassembler::new();
    let mut fec_tick = tokio::time::interval(Duration::from_millis(15));
    fec_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut fec_dg_open = true;

    let loop_res: Result<()> = 'video: loop {
        let cur_rtt = rtt_ms.load(Ordering::Relaxed);
        if cur_rtt != RTT_UNMEASURED && cur_rtt > 0 {
            fec.set_rtt_hint(cur_rtt);
        }
        let fec_out = tokio::select! {
            reason = conn.closed() => break Err(reason.into()),
            rel = rel_video_rx.recv() => {
                match rel {
                    Some(Ok(p)) => fec.on_reliable_frame(p, Instant::now()),
                    Some(Err(e)) => break Err(e),
                    None => break Err(anyhow::anyhow!("video stream closed")),
                }
            }
            dg = fec_dg_rx.recv(), if fec_dg_open => {
                match dg {
                    Some(bytes) => fec.on_fec_datagram(&bytes, Instant::now()),
                    None => {
                        fec_dg_open = false;
                        continue;
                    }
                }
            }
            _ = fec_tick.tick() => fec.poll_timeouts(Instant::now()),
        };

        stat_fec_awaiting_idr.store(fec.is_awaiting_idr(), Ordering::Relaxed);
        stat_fec_pending.store(fec.pending_count() as u32, Ordering::Relaxed);
        stat_fec_ready.store(fec.ready_count() as u32, Ordering::Relaxed);

        if fec_out.recovered_via_fec > 0 {
            stat_fec_rec.fetch_add(fec_out.recovered_via_fec, Ordering::Relaxed);
        }
        if fec_out.request_keyframe {
            let _ = ctrl_tx.send(ControlMsg::RequestKeyframe);
        }
        if let Some(skip_ack) = fec_out.ack_seq {
            let _ = ack_tx.send(ControlMsg::FrameAck { seq: skip_ack });
        }
        for pkt in fec_out.frames {
            last_received.store(now_us(), Ordering::Relaxed);
            stat_rx_frames.fetch_add(1, Ordering::Relaxed);
            let prev_w = stat_cur_w.swap(pkt.width, Ordering::Relaxed);
            let prev_h = stat_cur_h.swap(pkt.height, Ordering::Relaxed);
            if (prev_w != pkt.width || prev_h != pkt.height) && pkt.width > 0 && pkt.height > 0 {
                let _ = proxy.send_event(ViewerEvent::Geometry(pkt.width, pkt.height));
            }
            stat_bytes_window.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
            stat_bytes_total.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
            let wait_start = Instant::now();
            tokio::select! {
                sent = vdec_tx.send(pkt) => {
                    if sent.is_err() { break; }
                }
                reason = conn.closed() => break 'video Err(reason.into()),
            }
            decode_wait_us.fetch_max(wait_start.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if vdec_tx.is_closed() {
            break Err(anyhow::anyhow!("video decoder thread exited"));
        }
    };
    drop(vdec_tx);
    stop_viewer_io(&stop_tx, &active_conn, writer_handle, bulk_handle).await;
    let dec_join = tokio::task::spawn_blocking(move || vdec_handle.join()).await;
    if let Ok(Ok(Err(e))) = dec_join {
        return Err(e);
    }
    if let Some(reason) = viewer_session_end_reason(&conn, &mid_session_reject, &first_frame_timed_out) {
        return Err(reason);
    }
    if let Err(e) = loop_res {
        if let Some(reason) = conn.close_reason() {
            return Err(anyhow::anyhow!("{e} ({reason})"));
        }
        return Err(e);
    }
    Ok(())
}

async fn stop_viewer_io(
    stop: &tokio::sync::watch::Sender<bool>,
    active: &Mutex<Option<quinn::Connection>>,
    mut writer: tokio::task::JoinHandle<()>,
    mut bulk: tokio::task::JoinHandle<()>,
) {
    let _ = stop.send(true);
    if let Ok(mut slot) = active.lock() {
        *slot = None;
    }
    let (w, b) = tokio::join!(
        tokio::time::timeout(Duration::from_millis(400), &mut writer),
        tokio::time::timeout(Duration::from_millis(400), &mut bulk),
    );
    if w.is_err() {
        writer.abort();
    }
    if b.is_err() {
        bulk.abort();
    }
}

fn viewer_session_end_reason(
    conn: &quinn::Connection,
    rejected: &Mutex<Option<String>>,
    first_frame_timed_out: &AtomicBool,
) -> Option<anyhow::Error> {
    if let Ok(mut rejected) = rejected.lock() {
        if let Some(reason) = rejected.take() {
            return Some(anyhow::anyhow!("host rejected session: {reason}"));
        }
    }
    if let Some(quinn::ConnectionError::ApplicationClosed(app)) = conn.close_reason() {
        if app.error_code == 4u32.into() || app.reason.as_ref() == b"host_disconnected" {
            return Some(anyhow::anyhow!("host rejected session: HOST_DISCONNECTED|被控端已主动断开远程连接"));
        }
    }
    first_frame_timed_out.load(Ordering::Acquire).then(|| anyhow::anyhow!(FIRST_FRAME_TIMEOUT_TAG))
}

fn confirmed_monitor_changed(before: &[DisplayInfo], before_index: u32, after: &[DisplayInfo], after_index: u32) -> bool {
    let old = before.iter().find(|display| display.index == before_index);
    let new = after.iter().find(|display| display.index == after_index);
    match (old, new) {
        (Some(old), Some(new)) if !old.name.is_empty() && !new.name.is_empty() => old.name != new.name,
        (Some(_), Some(_)) => before_index != after_index,
        // An empty/intermittent update does not confirm which display is active.
        _ => false,
    }
}

fn first_frame_deadline_satisfied(epoch: u64, presented: u64, decoded: bool, minimized: bool) -> bool {
    presented == epoch || (decoded && minimized)
}

/// Returns `true` only when the viewer's QUIC session is genuinely stalled:
/// - Control channel (Pong + HostTelemetry) has been silent for >= 9s, OR
/// - Host telemetry reports active capture (>= 2 FPS) yet no video frame arrived for >= 11s.
/// A healthy static/idle 0-FPS desktop with live Pong heartbeat must NEVER trigger reconnect!
fn should_watchdog_stall_reconnect(
    ctrl_age_ms: u64,
    video_age_ms: u64,
    total_bytes: u64,
    host_capture_fps: f32,
) -> bool {
    if ctrl_age_ms >= 9_000 {
        return true;
    }
    total_bytes > 0 && video_age_ms >= 11_000 && host_capture_fps >= 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_race_survives_one_error_and_cancels_hung_route() {
        let winner = first_connected(async { bail!("unavailable") }, async { Ok(2) }).await.unwrap();
        assert_eq!(winner, 2);
        let winner = first_connected(async { Ok(1) }, async { bail!("unavailable") }).await.unwrap();
        assert_eq!(winner, 1);
        let raced = first_connected(std::future::pending(), async { Ok(3) });
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), raced).await.unwrap().unwrap(), 3);
        let err = first_connected::<()>(async { bail!("a") }, async { bail!("b") }).await.unwrap_err();
        assert_eq!(err.to_string(), "a; b");
    }

    #[tokio::test]
    async fn overlay_gives_a_faster_native_route_time_to_finish() {
        let measure = |v: (&str, u64)| std::future::ready(v.1);
        let better = |native: &u64, overlay: &u64| native < overlay;
        let native = async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok(("native", 86))
        };
        let winner = prefer_native_route(native, async { Ok(("overlay", 95)) },
            Duration::from_millis(180), measure, better).await.unwrap();
        assert_eq!(winner.0, "native");
    }

    #[tokio::test]
    async fn much_slower_native_does_not_displace_overlay() {
        let measure = |v: (&str, u64)| std::future::ready(v.1);
        let better = |native: &u64, overlay: &u64| native < overlay;
        let native = async {
            tokio::task::yield_now().await;
            Ok(("native", 150))
        };
        let winner = prefer_native_route(native, async { Ok(("overlay", 95)) },
            Duration::from_millis(150), measure, better).await.unwrap();
        assert_eq!(winner.0, "overlay");
    }

    #[tokio::test]
    async fn lossy_native_arriving_first_yields_to_clean_overlay() {
        let measure = |v: (&str, u64)| std::future::ready(v.1);
        let better = |native: &u64, overlay: &u64| native < overlay;
        let overlay = async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok(("overlay", 14))
        };
        let winner = prefer_native_route(
            async { Ok(("native_v6_lossy", 405)) },
            overlay,
            Duration::from_millis(180),
            measure,
            better,
        )
        .await
        .unwrap();
        assert_eq!(winner.0, "overlay");
    }

    #[tokio::test]
    async fn route_grace_is_bounded_and_native_success_beats_stalled_overlay() {
        use std::sync::atomic::AtomicBool;
        struct CancelOnDrop(Arc<AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); }
        }
        let measure = |v: (&str, u64)| std::future::ready(v.1);
        let better = |native: &u64, overlay: &u64| native < overlay;
        let cancelled = Arc::new(AtomicBool::new(false));
        let drop_check = CancelOnDrop(cancelled.clone());
        let stalled_native = async move {
            let _check = drop_check;
            std::future::pending::<Result<(&str, u64)>>().await
        };
        let winner = tokio::time::timeout(Duration::from_secs(1), prefer_native_route(
            stalled_native, async { Ok(("overlay", 95)) }, Duration::from_millis(30), measure, better
        )).await.unwrap().unwrap();
        assert_eq!(winner.0, "overlay");
        assert!(cancelled.load(Ordering::Relaxed));
        let winner = tokio::time::timeout(Duration::from_secs(1), prefer_native_route(
            async { Ok(("native", 5)) }, std::future::pending(), Duration::from_millis(30), measure, better
        )).await.unwrap().unwrap();
        assert_eq!(winner.0, "native");
        let winner = prefer_native_route(async { bail!("native unavailable") },
            async { Ok(("overlay", 95)) }, Duration::from_millis(480), measure, better).await.unwrap();
        assert_eq!(winner.0, "overlay");
    }

    #[test]
    fn test_map_window_pos_to_norm_letterbox() {
        // 16:9 remote inside 1000x1000 square -> viewport is (0, 218, 1000, 563)
        let (x_mid, y_mid) = map_window_pos_to_norm(500.0, 500.0, 1920, 1080, 1000, 1000, 0, false);
        assert!((x_mid - 0.5).abs() < 0.01);
        assert!((y_mid - 0.5).abs() < 0.01);

        // Top black bar clamps cleanly to y=0.0
        let (_, y_top) = map_window_pos_to_norm(500.0, 10.0, 1920, 1080, 1000, 1000, 0, false);
        assert_eq!(y_top, 0.0);

        // Bottom black bar clamps cleanly to y=1.0
        let (_, y_bot) = map_window_pos_to_norm(500.0, 990.0, 1920, 1080, 1000, 1000, 0, false);
        assert_eq!(y_bot, 1.0);

        // Stretch mode maps full 0..1000 cleanly
        let (_, y_str) = map_window_pos_to_norm(500.0, 250.0, 1920, 1080, 1000, 1000, 0, true);
        assert!((y_str - 0.25).abs() < 0.001);

        // With 34px top chrome bar on 1280x754 window -> video sits at y=34..754 (720px tall)
        let (_, y_bar_top) = map_window_pos_to_norm(640.0, 34.0, 2560, 1440, 1280, 754, 34, false);
        assert!(y_bar_top.abs() < 0.001);
        let (_, y_bar_mid) = map_window_pos_to_norm(640.0, 394.0, 2560, 1440, 1280, 754, 34, false);
        assert!((y_bar_mid - 0.5).abs() < 0.005);

        // Verify exact inverse mapping for remote cursor overlay in view-only mode.
        assert_eq!(map_norm_to_window_pos(0.5, 0.5, 2560, 1440, 1280, 754, 34, false), (640, 394));
        assert_eq!(map_norm_to_window_pos(0.0, 0.0, 2560, 1440, 1280, 754, 34, false), (0, 34));
        assert_eq!(map_norm_to_window_pos(0.5, 0.5, 1920, 1080, 1000, 1000, 0, false), (500, 500));
    }

    #[test]
    fn test_keycode_mapping_extended_and_numpad() {
        assert_eq!(keycode_to_vk_scan(KeyCode::ShiftLeft), Some((0xA0, 0x2A)));
        assert_eq!(keycode_to_vk_scan(KeyCode::ShiftRight), Some((0xA1, 0x36)));
        assert_eq!(keycode_to_vk_scan(KeyCode::ControlRight), Some((0xA3, 0xE01D)));
        assert_eq!(keycode_to_vk_scan(KeyCode::NumpadEnter), Some((0x0D, 0xE01C)));
        assert_eq!(keycode_to_vk_scan(KeyCode::PrintScreen), Some((0x2C, 0xE037)));
        assert_eq!(keycode_to_vk_scan(KeyCode::ContextMenu), Some((0x5D, 0xE05D)));
        assert_eq!(keycode_to_vk_scan(KeyCode::Pause), Some((0x13, 0)));
    }

    #[test]
    fn test_viewer_role_decodes_explicit_control_watch_and_legacy_fallback() {
        assert_eq!(decode_viewer_view_only(0), None);
        assert_eq!(decode_viewer_view_only(1), Some(false));
        assert_eq!(decode_viewer_view_only(2), Some(true));
        assert_eq!(decode_viewer_view_only(3), None);
    }

    #[test]
    fn test_confirmed_monitor_change_ignores_same_display_and_unconfirmed_list() {
        let d1 = DisplayInfo { name: "Display 1".into(), index: 0, width: 1920, ..DisplayInfo::default() };
        let d2 = DisplayInfo { name: "Display 2".into(), index: 1, width: 2560, ..DisplayInfo::default() };
        let before = [d1.clone(), d2.clone()];
        assert!(confirmed_monitor_changed(&before, 0, &before, 1));
        let resized = [DisplayInfo { width: 2560, index: 1, ..d1 }];
        assert!(!confirmed_monitor_changed(&before, 0, &resized, 1));
        assert!(!confirmed_monitor_changed(&before, 0, &[], 1));
        let replaced = [DisplayInfo { index: 0, ..d2 }];
        assert!(confirmed_monitor_changed(&before, 0, &replaced, 0));
    }

    #[test]
    fn test_first_frame_deadline_is_per_session_and_tolerates_minimized_rendering() {
        assert!(!first_frame_deadline_satisfied(2, 1, false, false));
        assert!(!first_frame_deadline_satisfied(2, 1, true, false));
        assert!(!first_frame_deadline_satisfied(2, 1, false, true));
        assert!(first_frame_deadline_satisfied(2, 1, true, true));
        assert!(first_frame_deadline_satisfied(2, 2, true, false));
    }

    #[test]
    fn test_fullscreen_connection_hud_keeps_cancel_visible() {
        let collapsed = HudLayout {
            fullscreen: true,
            fs_hidden: true,
            menu_open: false,
            files_open: false,
            view_only: false,
            toast_open: false,
            connection_open: false,
            alert_open: false,
        };
        assert_eq!(collapsed.logical_height(), CHROME_FS_TRIGGER_H);
        assert_eq!(HudLayout { toast_open: true, ..collapsed }.logical_height(), CHROME_FS_TRIGGER_H);
        assert_eq!(HudLayout { connection_open: true, ..collapsed }.logical_height(), CHROME_VIEW_BANNER_H);
        assert_eq!(HudLayout { alert_open: true, ..collapsed }.logical_height(), CHROME_ALERT_H);
    }

    #[test]
    fn test_watchdog_never_false_reconnects_on_static_desktop() {
        // Static desktop (0 FPS on host) with alive Pong/telemetry -> NEVER reconnect!
        assert!(!should_watchdog_stall_reconnect(500, 60_000, 100_000, 0.0));
        assert!(!should_watchdog_stall_reconnect(1_200, 25_000, 100_000, 1.0));
        // Control channel dead (>= 9s) -> MUST reconnect!
        assert!(should_watchdog_stall_reconnect(9_500, 2_000, 100_000, 0.0));
        // Host actively capturing >= 2 FPS but video stream frozen >= 11s -> MUST reconnect!
        assert!(should_watchdog_stall_reconnect(800, 11_500, 100_000, 30.0));
        // Normal active streaming -> NEVER reconnect!
        assert!(!should_watchdog_stall_reconnect(400, 16, 100_000, 60.0));
    }

    #[test]
    fn test_viewer_prefs_roundtrip_and_clamp() {
        let dir = std::env::temp_dir().join(format!(
            "uulite-viewer-prefs-test-{}",
            std::process::id()
        ));
        let path = dir.join("viewer_prefs.json");
        let _ = std::fs::remove_dir_all(&dir);

        // Missing file -> defaults (85%, audio_on=true).
        assert_eq!(
            load_viewer_prefs_from(&path),
            ViewerPrefs {
                audio_vol: 85,
                audio_on: true
            }
        );

        // Saved 25% persists cleanly.
        save_viewer_prefs_to(
            &path,
            &ViewerPrefs {
                audio_vol: 25,
                audio_on: true,
            },
        );
        assert_eq!(
            load_viewer_prefs_from(&path),
            ViewerPrefs {
                audio_vol: 25,
                audio_on: true
            }
        );

        // Saved muted state preserves last non-zero volume while keeping audio_on=false.
        save_viewer_prefs_to(
            &path,
            &ViewerPrefs {
                audio_vol: 35,
                audio_on: false,
            },
        );
        assert_eq!(
            load_viewer_prefs_from(&path),
            ViewerPrefs {
                audio_vol: 35,
                audio_on: false
            }
        );

        // Volume > 100 clamps cleanly to 100.
        save_viewer_prefs_to(
            &path,
            &ViewerPrefs {
                audio_vol: 180,
                audio_on: true,
            },
        );
        assert_eq!(
            load_viewer_prefs_from(&path),
            ViewerPrefs {
                audio_vol: 100,
                audio_on: true
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_explicit_viewer_phase_matches_dashboard() {
        for phase in [ViewerPhase::Connecting, ViewerPhase::WaitingForFrame, ViewerPhase::Reconnecting] {
            assert_eq!(ViewerPhase::dashboard_state(phase as usize), Some("connecting"));
        }
        assert_eq!(ViewerPhase::dashboard_state(ViewerPhase::Connected as usize), Some("connected"));
        assert_eq!(ViewerPhase::dashboard_state(ViewerPhase::Failed as usize), Some("failed"));
        assert_eq!(ViewerPhase::dashboard_state(0), None);
    }

    #[test]
    fn test_classify_viewer_title_state() {
        assert_eq!(
            classify_viewer_title_state("UU Lite 远程 - 正在连接 DEMO-PC..."),
            "connecting"
        );
        assert_eq!(classify_viewer_title_state("UU Lite 远程"), "connecting");
        assert_eq!(classify_viewer_title_state("UU Lite 远程 - 正在优化重连…"), "connecting");
        assert_eq!(classify_viewer_title_state("UU Lite 远程 - 正在等待桌面画面 DEMO-PC"), "connecting");
        assert_eq!(
            classify_viewer_title_state("UU Lite 远程 - 无法连接到 DEMO-PC"),
            "failed"
        );
        assert_eq!(
            classify_viewer_title_state("UU Lite 远程 - 对方未运行 UU Lite（未检测到托盘运行）"),
            "failed"
        );
        assert_eq!(
            classify_viewer_title_state("UU Lite 远程 - 已断开与 DEMO-PC 的连接"),
            "failed"
        );
        assert_eq!(classify_viewer_title_state("UU Lite 远程 - DEMO-PC"), "connected");
    }
}
