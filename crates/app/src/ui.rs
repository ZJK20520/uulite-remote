use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Deserialize;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use uu_proto::{read_frame, write_frame, ControlMsg, HostInfo};
use wry::{WebContext, WebViewBuilder};

use crate::service::{default_config_path, AppConfig};

const UI_HTML: &str = include_str!("ui.html");
const UI_WINDOW_TITLE: &str = "UU Lite 远程";

#[derive(Debug)]
enum UiEvent {
    DragWindow,
    Minimize,
    HideToTray,
    RestoreFromTray,
    ToggleMaximize,
    Close,
    SetTheme(bool),
    TrayBalloon { title: String, body: String },
    Toast { msg: String, kind: String },
    Wallpaper { peer_id: String, data_url: String },
    HostInfo { peer_id: String, info_json: String },
    LocalConfig(String),
    ExportedConfig { kind: String, json: String },
    LocalImportResult(String),
    CustomWallpaper { data_url: String, activate: bool },
    PrivacyWallpaper { data_url: String },
    ActiveViewers(String),
    UpdateResult { json: String, manual: bool },
    UpdateProgress(u8, Option<String>),
    IncomingDiagnostics(String),
}

#[cfg(windows)]
fn open_external_url(url: &str) -> bool {
    if !crate::service::is_allowed_external_url(url) {
        return false;
    }
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    (rc as isize) > 32
}

#[cfg(not(windows))]
fn open_external_url(url: &str) -> bool {
    if !crate::service::is_allowed_external_url(url) {
        return false;
    }
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(cmd).arg(url).spawn().is_ok()
}

struct ActiveViewerEntry {
    peer_id: String,
    peer_name: String,
    view_only: bool,
    pid: u32,
    child: Child,
}

fn serialize_active_viewers(map: &HashMap<String, ActiveViewerEntry>) -> String {
    let mut obj = serde_json::Map::new();
    for (k, v) in map {
        let (state, live_view_only) = crate::viewer::query_viewer_state_by_pid(v.pid);
        obj.insert(
            k.clone(),
            serde_json::json!({
                "peer_id": v.peer_id,
                "peer_name": v.peer_name,
                "view_only": live_view_only.unwrap_or(v.view_only),
                "pid": v.pid,
                "state": state,
            }),
        );
    }
    serde_json::Value::Object(obj).to_string()
}

fn default_sharpness() -> u8 {
    2
}

#[derive(Deserialize)]
struct IpcMsg {
    action: String,
    #[serde(default)]
    peer_id: String,
    #[serde(default)]
    quic_addr: String,
    #[serde(default)]
    lan_addr: String,
    #[serde(default)]
    ipv6_addr: String,
    #[serde(default)]
    pin: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    lang: String,
    #[serde(default)]
    view_only: bool,
    #[serde(default)]
    virtual_display: bool,
    #[serde(default)]
    pro_stats: bool,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    fps: u32,
    #[serde(default)]
    kbps: u32,
    #[serde(default = "default_sharpness")]
    sharpness: u8,
}

fn custom_ui_wallpaper_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("UULite");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("ui_wallpaper.dat")
}

fn privacy_wallpaper_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(windows) {
        out.push(PathBuf::from(r"C:\ProgramData\UULite\privacy_wallpaper.img"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(local).join("UULite");
        let _ = std::fs::create_dir_all(&dir);
        out.push(dir.join("privacy_wallpaper.img"));
    }
    out
}

fn read_privacy_wallpaper_data_url() -> String {
    for p in privacy_wallpaper_paths() {
        if let Ok(bytes) = std::fs::read(&p) {
            if !bytes.is_empty() && bytes.len() <= 15 * 1024 * 1024 {
                if let Some(mime) = sniff_image_mime(&bytes) {
                    return format!("data:{mime};base64,{}", encode_base64(&bytes));
                }
            }
        }
    }
    String::new()
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        Some("image/bmp")
    } else {
        None
    }
}

#[cfg(windows)]
fn pick_local_image_win32() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buf = vec![0u16; 4096];
    let filter: Vec<u16> = "图片壁纸 (*.png;*.jpg;*.jpeg;*.webp;*.bmp)\0*.png;*.jpg;*.jpeg;*.webp;*.bmp\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "选择主页面自定义壁纸\0".encode_utf16().collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if nul == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..nul])))
}

#[cfg(not(windows))]
fn pick_local_image_win32() -> Option<PathBuf> {
    None
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn build_probe_candidates(
    lan_opt: Option<SocketAddr>,
    ipv6_opt: Option<SocketAddr>,
    quic_opt: Option<SocketAddr>,
    quic_port: u16,
) -> Vec<(SocketAddr, bool)> {
    let mut out: Vec<(SocketAddr, bool)> = Vec::new();
    let mut push = |a: SocketAddr, is_lan: bool| {
        if !out.iter().any(|(x, _)| *x == a) {
            out.push((a, is_lan));
        }
    };
    if let Some(la) = lan_opt {
        push(la, true);
    }
    let live_v6 = quic_opt.and_then(|qa| {
        if qa.ip().is_loopback() && (30001..=30254).contains(&qa.port()) {
            crate::et::lookup_peer_direct_ipv6(qa.port(), quic_port)
        } else {
            None
        }
    });
    if let Some(v6) = live_v6.or(ipv6_opt) {
        let reachable = match v6 {
            SocketAddr::V6(sa6) => {
                uu_net::is_global_unicast_ipv6(*sa6.ip())
                    && uu_net::detect_outbound_global_ipv6(sa6).is_some()
            }
            _ => false,
        };
        if reachable {
            push(v6, false);
        }
    }
    if let Some(qa) = quic_opt {
        push(qa, false);
    }
    out
}

async fn race_fetch_wallpaper(
    candidates: Vec<(SocketAddr, bool)>,
    room_secret: String,
) -> Option<Vec<u8>> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return fetch_remote_wallpaper(candidates[0].0, room_secret, 4500).await;
    }
    let has_direct = candidates.iter().any(|(a, _)| !a.ip().is_loopback());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(candidates.len());
    let mut handles = Vec::with_capacity(candidates.len());
    for (target, _is_lan) in candidates {
        let tx = tx.clone();
        let sec = room_secret.clone();
        let stagger_ms = if has_direct && target.ip().is_loopback() {
            240
        } else {
            0
        };
        handles.push(tokio::spawn(async move {
            if stagger_ms > 0 {
                tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
            }
            let res = fetch_remote_wallpaper(target, sec, 4500).await;
            let _ = tx.send(res).await;
        }));
    }
    drop(tx);
    while let Some(item) = rx.recv().await {
        if let Some(jpg) = item {
            for h in handles {
                h.abort();
            }
            return Some(jpg);
        }
    }
    None
}

async fn race_fetch_host_info(
    candidates: Vec<(SocketAddr, bool)>,
    room_secret: String,
) -> Option<(HostInfo, uu_proto::HostHardwareExtra, u64, SocketAddr, bool)> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        let (target, is_lan) = candidates[0];
        let (info, extra, rtt) = fetch_remote_host_info(target, room_secret, 4500).await?;
        return Some((info, extra, rtt, target, is_lan));
    }
    let has_direct = candidates.iter().any(|(a, _)| !a.ip().is_loopback());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<
        Option<(HostInfo, uu_proto::HostHardwareExtra, u64, SocketAddr, bool)>,
    >(candidates.len());
    let mut handles = Vec::with_capacity(candidates.len());
    for (target, is_lan) in candidates {
        let tx = tx.clone();
        let sec = room_secret.clone();
        let stagger_ms = if has_direct && target.ip().is_loopback() {
            240
        } else {
            0
        };
        handles.push(tokio::spawn(async move {
            if stagger_ms > 0 {
                tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
            }
            let res = fetch_remote_host_info(target, sec, 4500)
                .await
                .map(|(info, extra, rtt)| (info, extra, rtt, target, is_lan));
            let _ = tx.send(res).await;
        }));
    }
    drop(tx);
    while let Some(item) = rx.recv().await {
        if let Some(ok) = item {
            for h in handles {
                h.abort();
            }
            return Some(ok);
        }
    }
    None
}

async fn fetch_remote_wallpaper(
    target: SocketAddr,
    room_secret: String,
    connect_timeout_ms: u64,
) -> Option<Vec<u8>> {
    let (endpoint, _) = uu_net::create_quic_endpoint(0).ok()?;
    let dial = uu_net::normalize_connect_addr(&endpoint, target);
    let connecting = endpoint.connect(dial, "uulite-v3.local").ok()?;
    let conn = tokio::time::timeout(Duration::from_millis(connect_timeout_ms), connecting)
        .await
        .ok()?
        .ok()?;
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_millis(2000), conn.open_bi())
        .await
        .ok()?
        .ok()?;
    write_frame(&mut send, &ControlMsg::WallpaperReq { room_token: room_secret })
        .await
        .ok()?;
    let resp: ControlMsg = tokio::time::timeout(Duration::from_millis(6500), read_frame(&mut recv))
        .await
        .ok()?
        .ok()?;
    conn.close(0u32.into(), b"done");
    match resp {
        ControlMsg::WallpaperResp { jpeg } if jpeg.len() >= 4 && jpeg[0] == 0xFF && jpeg[1] == 0xD8 => {
            Some(jpeg)
        }
        _ => None,
    }
}

async fn fetch_remote_host_info(
    target: SocketAddr,
    room_secret: String,
    connect_timeout_ms: u64,
) -> Option<(HostInfo, uu_proto::HostHardwareExtra, u64)> {
    let (endpoint, _) = uu_net::create_quic_endpoint(0).ok()?;
    let dial = uu_net::normalize_connect_addr(&endpoint, target);
    let connecting = endpoint.connect(dial, "uulite-v3.local").ok()?;
    let conn = tokio::time::timeout(Duration::from_millis(connect_timeout_ms), connecting)
        .await
        .ok()?
        .ok()?;
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_millis(2000), conn.open_bi())
        .await
        .ok()?
        .ok()?;
    let t0 = Instant::now();
    write_frame(&mut send, &ControlMsg::HostInfoReq { room_token: room_secret })
        .await
        .ok()?;
    let resp: ControlMsg = tokio::time::timeout(Duration::from_millis(4000), read_frame(&mut recv))
        .await
        .ok()?
        .ok()?;
    let rtt_ms = t0.elapsed().as_millis() as u64;
    let extra = match tokio::time::timeout(
        Duration::from_millis(350),
        read_frame::<_, ControlMsg>(&mut recv),
    )
    .await
    {
        Ok(Ok(ControlMsg::HostHardwareExtra(ex))) => ex,
        _ => uu_proto::HostHardwareExtra::default(),
    };
    conn.close(0u32.into(), b"done");
    match resp {
        ControlMsg::HostInfoResp(info) => Some((info, extra, rtt_ms)),
        _ => None,
    }
}

#[cfg(windows)]
pub(crate) fn apply_embedded_window_icon(hwnd: isize) {
    use std::ptr;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED,
        WM_SETICON,
    };

    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        if hinst.is_null() {
            return;
        }
        // Resource ID 1 matches `1 ICON "uulite.ico"` in assets/uulite.rc.
        let res_id = 1usize as *const u16;
        let big = LoadImageW(hinst, res_id, IMAGE_ICON, 32, 32, LR_SHARED);
        if !big.is_null() {
            SendMessageW(
                hwnd as *mut core::ffi::c_void,
                WM_SETICON,
                ICON_BIG as usize,
                big as isize,
            );
        }
        let small = LoadImageW(hinst, res_id, IMAGE_ICON, 16, 16, LR_SHARED);
        let small_use = if !small.is_null() {
            small
        } else {
            LoadImageW(hinst, res_id, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE | LR_SHARED)
        };
        if !small_use.is_null() {
            SendMessageW(
                hwnd as *mut core::ffi::c_void,
                WM_SETICON,
                ICON_SMALL as usize,
                small_use as isize,
            );
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn apply_embedded_window_icon(_hwnd: isize) {}

#[cfg(windows)]
pub(crate) fn apply_win11_rounded_corners(hwnd: isize) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut core::ffi::c_void,
            dwattribute: u32,
            pvattribute: *const core::ffi::c_void,
            cbattribute: u32,
        ) -> i32;
    }
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    let pref = DWMWCP_ROUND;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd as *mut core::ffi::c_void,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32) as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Syncs Win11 DWM dark-mode frame and 1px accent border with the in-app Porcelain/Obsidian theme.
#[cfg(windows)]
pub(crate) fn apply_win11_theme_frame(hwnd: isize, dark: bool) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut core::ffi::c_void,
            dwattribute: u32,
            pvattribute: *const core::ffi::c_void,
            cbattribute: u32,
        ) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_BORDER_COLOR: u32 = 34;
    let dark_val: u32 = if dark { 1 } else { 0 };
    // COLORREF is 0x00BBGGRR: #242E42 in dark mode, #D8DFEB in light mode.
    let border_rgb: u32 = if dark { 0x00422E24 } else { 0x00EBDFD8 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd as *mut core::ffi::c_void,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const u32) as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd as *mut core::ffi::c_void,
            DWMWA_BORDER_COLOR,
            (&border_rgb as *const u32) as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Strips browser-like affordances (default right-click menu, DevTools, status bar, zoom, error page)
/// directly at the WebView2 COM settings layer so every window behaves like a native desktop app.
#[cfg(windows)]
pub(crate) fn harden_native_webview(webview: &wry::WebView) {
    use wry::WebViewExtWindows;
    unsafe {
        let ctrl = webview.controller();
        if let Ok(core) = ctrl.CoreWebView2() {
            if let Ok(settings) = core.Settings() {
                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                let _ = settings.SetAreDevToolsEnabled(false);
                let _ = settings.SetIsStatusBarEnabled(false);
                let _ = settings.SetIsZoomControlEnabled(false);
                let _ = settings.SetIsBuiltInErrorPageEnabled(false);
            }
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn harden_native_webview(_webview: &wry::WebView) {}

#[cfg(windows)]
fn focus_existing_window() {
    use std::ptr;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };
    let title: Vec<u16> = format!("{UI_WINDOW_TITLE}\0").encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(ptr::null(), title.as_ptr());
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(windows)]
fn wake_service_if_needed(http_addr: &str) {
    use std::os::windows::process::CommandExt;
    let addr: SocketAddr = http_addr
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 8790)));
    if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok() {
        return;
    }
    let _ = Command::new("sc.exe")
        .args(["start", "UULiteService"])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .status();
}

#[cfg(not(windows))]
fn wake_service_if_needed(_http_addr: &str) {}

#[cfg(windows)]
fn acquire_single_instance() -> bool {
    use std::ptr;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // Use session-local mutex so non-admin and elevated sessions never collide with ACCESS_DENIED.
    let name: Vec<u16> = "Local\\UULite_v3_UI_SingleInstance\0"
        .encode_utf16()
        .collect();
    unsafe {
        let handle = CreateMutexW(ptr::null(), 1, name.as_ptr());
        if handle.is_null() {
            return true;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            focus_existing_window();
            return false;
        }
        true
    }
}

#[cfg(not(windows))]
fn acquire_single_instance() -> bool {
    true
}

/// Returns a writable per-user WebView2 data directory (`%LOCALAPPDATA%\UULite\WebView2`).
/// Without this, WebView2 defaults to `C:\Program Files\UULite\uulite.exe.WebView2`
/// and fails with `HRESULT(0x80070005) E_ACCESSDENIED` for standard users.
fn webview_data_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("UULite").join("WebView2");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn post_ui_bye(api_base: &str) {
    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        let url = format!("{api_base}/ui-bye");
        let _ = rt.block_on(async move {
            if let Ok(cli) = uu_net::isolated_http_client(1) {
                let _ = tokio::time::timeout(
                    Duration::from_millis(450),
                    cli.post(url).send(),
                )
                .await;
            }
        });
    }
}

pub fn run(start_minimized: bool) -> Result<()> {
    uu_media::input::set_per_monitor_dpi_aware();
    if !acquire_single_instance() {
        return Ok(());
    }

    let http_addr = AppConfig::load(&default_config_path())
        .map(|c| c.http_addr)
        .unwrap_or_else(|_| "127.0.0.1:8790".into());
    {
        let addr_bg = http_addr.clone();
        std::thread::spawn(move || wake_service_if_needed(&addr_bg));
    }

    let api_base = format!("http://{}", http_addr.trim());
    let hb_stop = Arc::new(AtomicBool::new(false));
    let close_to_tray = Arc::new(AtomicBool::new(true));
    {
        // Dedicated non-blocking UI heartbeat thread: proves the tray/UI process is alive to
        // Session-0 UULiteService every 2.5s. NEVER performs wallpaper/disk I/O on this thread so
        // slow Wallpaper Engine snapshots can never cause false "未运行 UU Lite" rejections!
        let hb_stop_bg = hb_stop.clone();
        let api_bg = api_base.clone();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let Ok(cli) = uu_net::isolated_http_client(2) else {
                return;
            };
            let url = format!("{api_bg}/ui-heartbeat");
            let mut tick: u32 = 0;
            while !hb_stop_bg.load(Ordering::Acquire) {
                // Report real interactive Session-1 monitors & display mode on startup & every ~15s
                // so Session-0 UULiteService never advertises bogus 1024x768 WinDisc geometry.
                let body = if tick % 6 == 0 {
                    let displays = uu_media::display::list_displays();
                    let (w, h, hz) = uu_media::privacy::query_display_mode();
                    serde_json::json!({
                        "displays": displays,
                        "width": w,
                        "height": h,
                        "refresh_hz": hz,
                    })
                } else {
                    serde_json::json!({})
                };
                tick = tick.wrapping_add(1);
                let _ = rt.block_on(async {
                    let _ = cli.post(&url).json(&body).send().await;
                });
                for _ in 0..25 {
                    if hb_stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
    }
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let active_viewers: Arc<Mutex<HashMap<String, ActiveViewerEntry>>> =
        Arc::new(Mutex::new(HashMap::new()));
    {
        let viewers_bg = active_viewers.clone();
        let proxy_bg = proxy.clone();
        let stop_bg = hb_stop.clone();
        std::thread::spawn(move || {
            let mut last_json = "{}".to_string();
            while !stop_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(400));
                let cur_json = {
                    let Ok(mut map) = viewers_bg.lock() else {
                        continue;
                    };
                    map.retain(|_, v| matches!(v.child.try_wait(), Ok(None)));
                    serialize_active_viewers(&map)
                };
                if cur_json != last_json {
                    last_json = cur_json.clone();
                    let _ = proxy_bg.send_event(UiEvent::ActiveViewers(cur_json));
                }
            }
        });
    }

    let mut wb = WindowBuilder::new()
        .with_title(UI_WINDOW_TITLE)
        .with_decorations(false)
        .with_visible(!start_minimized)
        .with_inner_size(LogicalSize::new(1080.0, 780.0))
        .with_min_inner_size(LogicalSize::new(880.0, 640.0));
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_undecorated_shadow(true);
    }
    let window = wb.build(&event_loop)?;

    #[cfg(windows)]
    {
        use tao::platform::windows::WindowExtWindows;
        let hwnd = window.hwnd();
        apply_win11_rounded_corners(hwnd);
        apply_win11_theme_frame(hwnd, false);
        apply_embedded_window_icon(hwnd);
    }

    let proxy_tray = proxy.clone();
    let tray = crate::tray::TrayHandle::spawn(move |act| match act {
        crate::tray::TrayAction::ShowMain => {
            let _ = proxy_tray.send_event(UiEvent::RestoreFromTray);
        }
        crate::tray::TrayAction::Quit => {
            let _ = proxy_tray.send_event(UiEvent::Close);
        }
    });

    let mut web_context = WebContext::new(Some(webview_data_dir()));
    let mut wvb = WebViewBuilder::with_web_context(&mut web_context)
        .with_devtools(false)
        .with_hotkeys_zoom(false)
        .with_back_forward_navigation_gestures(false)
        .with_background_color((239, 243, 249, 255))
        .with_navigation_handler(|url| {
            url.is_empty() || url.starts_with("about:") || url.starts_with("data:")
        })
        .with_new_window_req_handler(|_| false)
        .with_html(
            UI_HTML
                .replace("__UULITE_VER__", crate::APP_VERSION)
                .replace("__UULITE_BUILD__", crate::APP_BUILD),
        );
    #[cfg(windows)]
    {
        use wry::WebViewBuilderExtWindows;
        wvb = wvb
            .with_browser_accelerator_keys(false)
            .with_theme(wry::Theme::Light);
    }
    let viewers_ipc = active_viewers.clone();
    let close_to_tray_ipc = close_to_tray.clone();
    let webview = wvb
        .with_ipc_handler(move |req| {
            let body = req.body();
            let Ok(msg) = serde_json::from_str::<IpcMsg>(body) else {
                return;
            };
            match msg.action.as_str() {
                "drag" => {
                    let _ = proxy.send_event(UiEvent::DragWindow);
                }
                "minimize" => {
                    let _ = proxy.send_event(UiEvent::Minimize);
                }
                "maximize" => {
                    let _ = proxy.send_event(UiEvent::ToggleMaximize);
                }
                "close" => {
                    let _ = proxy.send_event(UiEvent::Close);
                }
                "hide_to_tray" => {
                    let _ = proxy.send_event(UiEvent::HideToTray);
                }
                "set_close_to_tray" => {
                    close_to_tray_ipc.store(msg.enabled, Ordering::Release);
                }
                "set_theme" => {
                    let dark = msg.body.eq_ignore_ascii_case("dark");
                    let _ = proxy.send_event(UiEvent::SetTheme(dark));
                }
                "read_incoming_diagnostics" => {
                    let path = default_config_path().with_file_name("uulite.log");
                    let payload = match crate::incoming_diagnostics::read_recent(&path) {
                        Ok(rows) => serde_json::json!({"rows": rows}),
                        Err(e) => serde_json::json!({"unavailable": if e.kind() == std::io::ErrorKind::NotFound { "missing" } else { "unreadable" }}),
                    };
                    let _ = proxy.send_event(UiEvent::IncomingDiagnostics(payload.to_string()));
                }
                "load_ui_wallpaper" => {
                    let p = custom_ui_wallpaper_path();
                    if let Ok(raw) = std::fs::read_to_string(&p) {
                        if raw.starts_with("data:image/") && raw.len() <= 24 * 1024 * 1024 {
                            let _ = proxy.send_event(UiEvent::CustomWallpaper {
                                data_url: raw,
                                activate: false,
                            });
                        }
                    }
                }
                "pick_ui_wallpaper" => {
                    let px = proxy.clone();
                    std::thread::spawn(move || {
                        let Some(path) = pick_local_image_win32() else {
                            return;
                        };
                        match std::fs::read(&path) {
                            Ok(bytes) => {
                                if bytes.is_empty() || bytes.len() > 15 * 1024 * 1024 {
                                    let _ = px.send_event(UiEvent::Toast {
                                        msg: "壁纸图片需小于 15 MB".into(),
                                        kind: "warn".into(),
                                    });
                                    return;
                                }
                                let Some(mime) = sniff_image_mime(&bytes) else {
                                    let _ = px.send_event(UiEvent::Toast {
                                        msg: "不支持该图片格式，请选择 PNG / JPG / WebP / BMP".into(),
                                        kind: "warn".into(),
                                    });
                                    return;
                                };
                                let data_url =
                                    format!("data:{mime};base64,{}", encode_base64(&bytes));
                                let _ = std::fs::write(custom_ui_wallpaper_path(), &data_url);
                                let _ = px.send_event(UiEvent::CustomWallpaper {
                                    data_url,
                                    activate: true,
                                });
                                let _ = px.send_event(UiEvent::Toast {
                                    msg: "已应用自定义本地壁纸".into(),
                                    kind: "ok".into(),
                                });
                            }
                            Err(e) => {
                                let _ = px.send_event(UiEvent::Toast {
                                    msg: format!("读取壁纸失败: {e}"),
                                    kind: "err".into(),
                                });
                            }
                        }
                    });
                }
                "save_ui_wallpaper" => {
                    let data_url = msg.body.trim().to_string();
                    if data_url.starts_with("data:image/") && data_url.len() <= 24 * 1024 * 1024 {
                        let _ = std::fs::write(custom_ui_wallpaper_path(), &data_url);
                        let _ = proxy.send_event(UiEvent::CustomWallpaper {
                            data_url,
                            activate: true,
                        });
                    }
                }
                "clear_ui_wallpaper" => {
                    let _ = std::fs::remove_file(custom_ui_wallpaper_path());
                    let _ = proxy.send_event(UiEvent::CustomWallpaper {
                        data_url: String::new(),
                        activate: true,
                    });
                }
                "load_privacy_wallpaper" => {
                    let data_url = read_privacy_wallpaper_data_url();
                    let _ = proxy.send_event(UiEvent::PrivacyWallpaper { data_url });
                }
                "pick_privacy_wallpaper" => {
                    let px = proxy.clone();
                    std::thread::spawn(move || {
                        let Some(path) = pick_local_image_win32() else {
                            return;
                        };
                        match std::fs::read(&path) {
                            Ok(bytes) => {
                                if bytes.is_empty() || bytes.len() > 15 * 1024 * 1024 {
                                    let _ = px.send_event(UiEvent::Toast {
                                        msg: "防窥屏壁纸图片需小于 15 MB".into(),
                                        kind: "warn".into(),
                                    });
                                    return;
                                }
                                let Some(mime) = sniff_image_mime(&bytes) else {
                                    let _ = px.send_event(UiEvent::Toast {
                                        msg: "不支持该图片格式，请选择 PNG / JPG / WebP / BMP".into(),
                                        kind: "warn".into(),
                                    });
                                    return;
                                };
                                let mut saved_any = false;
                                for dst in privacy_wallpaper_paths() {
                                    if let Some(parent) = dst.parent() {
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                    if std::fs::write(&dst, &bytes).is_ok() {
                                        saved_any = true;
                                    }
                                }
                                if saved_any {
                                    let data_url =
                                        format!("data:{mime};base64,{}", encode_base64(&bytes));
                                    let _ = px.send_event(UiEvent::PrivacyWallpaper { data_url });
                                    let _ = px.send_event(UiEvent::Toast {
                                        msg: "已设置自定义防窥屏壁纸".into(),
                                        kind: "ok".into(),
                                    });
                                } else {
                                    let _ = px.send_event(UiEvent::Toast {
                                        msg: "保存防窥屏壁纸失败（权限不足）".into(),
                                        kind: "err".into(),
                                    });
                                }
                            }
                            Err(e) => {
                                let _ = px.send_event(UiEvent::Toast {
                                    msg: format!("读取图片失败: {e}"),
                                    kind: "err".into(),
                                });
                            }
                        }
                    });
                }
                "clear_privacy_wallpaper" => {
                    for dst in privacy_wallpaper_paths() {
                        let _ = std::fs::remove_file(dst);
                    }
                    let _ = proxy.send_event(UiEvent::PrivacyWallpaper {
                        data_url: String::new(),
                    });
                    let _ = proxy.send_event(UiEvent::Toast {
                        msg: "已恢复默认纯黑防窥屏背景".into(),
                        kind: "info".into(),
                    });
                }
                "get_active_viewers" => {
                    if let Ok(mut map) = viewers_ipc.lock() {
                        map.retain(|_, v| matches!(v.child.try_wait(), Ok(None)));
                        let json = serialize_active_viewers(&map);
                        let _ = proxy.send_event(UiEvent::ActiveViewers(json));
                    }
                }
                "focus_viewer" => {
                    let pid_opt = viewers_ipc.lock().ok().and_then(|mut map| {
                        map.retain(|_, v| matches!(v.child.try_wait(), Ok(None)));
                        map.get(&msg.peer_id).map(|v| v.pid)
                    });
                    if let Some(pid) = pid_opt {
                        crate::viewer::focus_viewer_window_by_pid(pid);
                    }
                }
                "close_viewer" => {
                    let removed: Vec<ActiveViewerEntry> = {
                        let Ok(mut map) = viewers_ipc.lock() else {
                            return;
                        };
                        map.retain(|_, v| matches!(v.child.try_wait(), Ok(None)));
                        let list = if msg.peer_id == "*" || msg.peer_id.is_empty() {
                            map.drain().map(|(_, v)| v).collect()
                        } else if let Some(v) = map.remove(&msg.peer_id) {
                            vec![v]
                        } else {
                            Vec::new()
                        };
                        let json = serialize_active_viewers(&map);
                        let _ = proxy.send_event(UiEvent::ActiveViewers(json));
                        list
                    };
                    if !removed.is_empty() {
                        std::thread::spawn(move || {
                            for mut entry in removed {
                                let _ = crate::viewer::close_viewer_window_by_pid(entry.pid);
                                let deadline = Instant::now() + Duration::from_millis(700);
                                let mut exited = false;
                                while Instant::now() < deadline {
                                    if !matches!(entry.child.try_wait(), Ok(None)) {
                                        exited = true;
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(40));
                                }
                                if !exited {
                                    let _ = entry.child.kill();
                                    let _ = entry.child.wait();
                                }
                            }
                        });
                    }
                }
                "read_local_config" => {
                    if let Ok(cfg) = AppConfig::load(&default_config_path()) {
                        let payload = serde_json::json!({
                            "server": cfg.server,
                            "room": cfg.room,
                            "hostname": cfg.hostname,
                            "quic_port": cfg.quic_port,
                            "secret_set": !cfg.secret.is_empty(),
                            "lan_only_mode": cfg.server.trim().is_empty(),
                        });
                        let _ = proxy.send_event(UiEvent::LocalConfig(payload.to_string()));
                    }
                }
                "export_local_config" => {
                    let kind = if msg.title.is_empty() {
                        "uri".to_string()
                    } else {
                        msg.title.clone()
                    };
                    if let Ok(cfg) = AppConfig::load(&default_config_path()) {
                        let share_uri = crate::service::encode_share_uri(
                            &cfg.server,
                            &cfg.room,
                            &cfg.secret,
                            cfg.quic_port,
                        );
                        let payload = serde_json::json!({
                            "ok": true,
                            "share_uri": share_uri,
                            "config": {
                                "server": cfg.server,
                                "room": cfg.room,
                                "secret": cfg.secret,
                                "quic_port": cfg.quic_port,
                            }
                        });
                        let _ = proxy.send_event(UiEvent::ExportedConfig {
                            kind,
                            json: payload.to_string(),
                        });
                    }
                }
                "import_local_config" => {
                    let raw = msg.body.clone();
                    let result = match crate::service::parse_import_config(&raw) {
                        Err(e) => serde_json::json!({ "ok": false, "error": e }),
                        Ok(parsed) => {
                            let path = default_config_path();
                            let mut cfg = AppConfig::load(&path).unwrap_or_else(|_| {
                                serde_json::from_str::<AppConfig>("{}").unwrap()
                            });
                            if let Some(s) = parsed.server {
                                cfg.server = s;
                            }
                            if let Some(r) = parsed.room {
                                if !r.trim().is_empty() {
                                    cfg.room = r.trim().to_string();
                                }
                            }
                            if let Some(sec) = parsed.secret {
                                cfg.secret = sec;
                            }
                            if let Some(qp) = parsed.quic_port {
                                if qp >= 1024 {
                                    cfg.quic_port = qp;
                                }
                            }
                            match cfg.save_atomic(&path) {
                                Ok(()) => serde_json::json!({
                                    "ok": true,
                                    "server": cfg.server,
                                    "room": cfg.room,
                                    "hostname": cfg.hostname,
                                    "quic_port": cfg.quic_port,
                                    "secret_set": !cfg.secret.is_empty(),
                                    "lan_only_mode": cfg.server.trim().is_empty(),
                                    "need_service_upgrade": true,
                                }),
                                Err(e) => serde_json::json!({
                                    "ok": false,
                                    "error": format!("旧版后台服务无法热更新，且写入 config.json 权限不足（{e}）；请双击运行新版 UULite-v3-Setup.exe 升级后台服务后重试"),
                                }),
                            }
                        }
                    };
                    let _ = proxy.send_event(UiEvent::LocalImportResult(result.to_string()));
                }
                "tray_balloon" => {
                    let _ = proxy.send_event(UiEvent::TrayBalloon {
                        title: msg.title,
                        body: msg.body,
                    });
                }
                "install_update" => {
                    static BUSY: AtomicBool = AtomicBool::new(false);
                    if BUSY.swap(true, Ordering::AcqRel) { return; }
                    let px = proxy.clone();
                    let raw = msg.body;
                    let (channel, tag) = raw
                        .split_once('|')
                        .map(|(c, t)| (c.to_string(), t.to_string()))
                        .unwrap_or_else(|| (crate::service::read_update_channel().to_string(), raw));
                    std::thread::spawn(move || {
                        let result = tokio::runtime::Builder::new_current_thread()
                            .enable_all().build().map_err(anyhow::Error::from)
                            .and_then(|rt| rt.block_on(crate::updater::run(&tag, &channel, |percent| {
                                let _ = px.send_event(UiEvent::UpdateProgress(percent, None));
                            })));
                        BUSY.store(false, Ordering::Release);
                        let status = match result {
                            Ok(true) => "安装程序已启动".to_string(),
                            Ok(false) => "已取消安装".to_string(),
                            Err(err) => format!("更新失败，{err}"),
                        };
                        let _ = px.send_event(UiEvent::UpdateProgress(0, Some(status)));
                    });
                }
                "set_update_channel" => {
                    let ch = crate::service::write_update_channel(&msg.body);
                    let px = proxy.clone();
                    std::thread::spawn(move || {
                        let res = match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(rt) => rt.block_on(crate::service::query_latest_github_release_for_channel(ch)),
                            Err(e) => serde_json::json!({
                                "ok": false,
                                "channel": ch,
                                "has_update": false,
                                "current_version": crate::APP_VERSION,
                                "error": format!("初始化检测更新线程失败: {e}"),
                            }),
                        };
                        let _ = px.send_event(UiEvent::UpdateResult {
                            json: res.to_string(),
                            manual: true,
                        });
                    });
                }
                "check_update" => {
                    let px = proxy.clone();
                    let manual = msg.enabled;
                    let ch = if msg.body.trim().is_empty() {
                        crate::service::read_update_channel().to_string()
                    } else {
                        crate::updater::normalize_channel(&msg.body).to_string()
                    };
                    std::thread::spawn(move || {
                        let res = match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(rt) => rt.block_on(crate::service::query_latest_github_release_for_channel(&ch)),
                            Err(e) => serde_json::json!({
                                "ok": false,
                                "has_update": false,
                                "current_version": crate::APP_VERSION,
                                "error": format!("初始化检测更新线程失败: {e}"),
                            }),
                        };
                        let _ = px.send_event(UiEvent::UpdateResult {
                            json: res.to_string(),
                            manual,
                        });
                    });
                }
                "open_url" => {
                    let url = msg.body.trim().to_string();
                    if !open_external_url(&url) {
                        let _ = proxy.send_event(UiEvent::Toast {
                            msg: "无法打开链接（仅允许打开官方 GitHub 发布页与安装包下载）".into(),
                            kind: "warn".into(),
                        });
                    }
                }
                "fetch_wallpaper" => {
                    let lan_opt = msg.lan_addr.trim().parse::<SocketAddr>().ok();
                    let ipv6_opt = msg.ipv6_addr.trim().parse::<SocketAddr>().ok();
                    let quic_opt = msg.quic_addr.trim().parse::<SocketAddr>().ok();
                    if lan_opt.is_none() && ipv6_opt.is_none() && quic_opt.is_none() {
                        return;
                    }
                    let peer_id = msg.peer_id.clone();
                    if peer_id.is_empty() {
                        return;
                    }
                    let cfg_opt = AppConfig::load(&default_config_path()).ok();
                    let secret = cfg_opt.as_ref().map(|c| c.secret.clone()).unwrap_or_default();
                    let quic_port = cfg_opt.as_ref().map(|c| c.quic_port).unwrap_or(48200);
                    let proxy_bg = proxy.clone();
                    std::thread::spawn(move || {
                        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        else {
                            return;
                        };
                        let cands = build_probe_candidates(lan_opt, ipv6_opt, quic_opt, quic_port);
                        if let Some(jpeg) = rt.block_on(race_fetch_wallpaper(cands, secret)) {
                            let data_url =
                                format!("data:image/jpeg;base64,{}", encode_base64(&jpeg));
                            let _ = proxy_bg.send_event(UiEvent::Wallpaper { peer_id, data_url });
                        }
                    });
                }
                "fetch_host_info" => {
                    let lan_opt = msg.lan_addr.trim().parse::<SocketAddr>().ok();
                    let ipv6_opt = msg.ipv6_addr.trim().parse::<SocketAddr>().ok();
                    let quic_opt = msg.quic_addr.trim().parse::<SocketAddr>().ok();
                    if lan_opt.is_none() && ipv6_opt.is_none() && quic_opt.is_none() {
                        return;
                    }
                    let peer_id = msg.peer_id.clone();
                    if peer_id.is_empty() {
                        return;
                    }
                    let cfg_opt = AppConfig::load(&default_config_path()).ok();
                    let secret = cfg_opt.as_ref().map(|c| c.secret.clone()).unwrap_or_default();
                    let quic_port = cfg_opt.as_ref().map(|c| c.quic_port).unwrap_or(48200);
                    let proxy_bg = proxy.clone();
                    std::thread::spawn(move || {
                        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        else {
                            return;
                        };
                        let cands = build_probe_candidates(lan_opt, ipv6_opt, quic_opt, quic_port);
                        let probed = rt.block_on(race_fetch_host_info(cands, secret));
                        if let Some((info, extra, rtt_ms, used_addr, used_lan)) = probed {
                            let payload = serde_json::json!({
                                "host_name": info.host_name,
                                "os_version": info.os_version,
                                "cpu_cores": info.cpu_cores,
                                "cpu_model": extra.cpu_model,
                                "gpu_names": extra.gpu_names,
                                "total_ram_mb": extra.total_ram_mb,
                                "motherboard": extra.motherboard,
                                "width": info.width,
                                "height": info.height,
                                "refresh_hz": info.refresh_hz,
                                "encoders": info.encoders.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>(),
                                "capture_mode": info.capture_mode,
                                "quic_port": info.quic_port,
                                "active_sessions": info.active_sessions,
                                "mac_addr": info.mac_addr,
                                "displays": info.displays,
                                "has_vdd": info.has_vdd,
                                "has_audio": info.has_audio,
                                "has_vigem": info.has_vigem,
                                "pin_required": info.pin_required,
                                "rtt_ms": rtt_ms,
                                "used_lan": used_lan,
                                "link_mode": uu_proto::classify_link_addr(&used_addr),
                                "active_addr": used_addr.to_string(),
                            });
                            let _ = proxy_bg.send_event(UiEvent::HostInfo {
                                peer_id,
                                info_json: payload.to_string(),
                            });
                        }
                    });
                }
                "open_download_dir" => {
                    let dir = std::env::var("USERPROFILE")
                        .map(|p| PathBuf::from(p).join("Downloads").join("UULite"))
                        .unwrap_or_else(|_| {
                            PathBuf::from(
                                AppConfig::load(&default_config_path())
                                    .map(|c| c.shared_dir)
                                    .unwrap_or_else(|_| r"C:\ProgramData\UULite\Download".into()),
                            )
                        });
                    let _ = std::fs::create_dir_all(&dir);
                    #[cfg(windows)]
                    let _ = Command::new("explorer.exe").arg(&dir).spawn();
                }
                "connect" => {
                    // Validate SocketAddrs strictly so untrusted IPC strings cannot inject CLI flags.
                    let lan_opt = msg.lan_addr.trim().parse::<SocketAddr>().ok();
                    let ipv6_opt = msg.ipv6_addr.trim().parse::<SocketAddr>().ok().filter(|a| match a {
                        SocketAddr::V6(v6) => uu_net::is_global_unicast_ipv6(*v6.ip()),
                        _ => false,
                    });
                    let quic_opt = msg.quic_addr.trim().parse::<SocketAddr>().ok();
                    let cfg = AppConfig::load(&default_config_path()).ok();
                    let quic_port = cfg.as_ref().map(|c| c.quic_port).unwrap_or(48200);
                    let (primary, fallback) = match (lan_opt, quic_opt) {
                        (Some(la), Some(qa)) if la != qa => (la, Some(qa)),
                        (Some(la), _) => (la, None),
                        (None, Some(qa)) => {
                            // The viewer refreshes live EasyTier routes off the UI thread.
                            if qa.ip().is_loopback() && (30001..=30254).contains(&qa.port()) {
                                if let Some(v6) = ipv6_opt {
                                    (v6, Some(qa))
                                } else {
                                    (qa, None)
                                }
                            } else {
                                (qa, None)
                            }
                        }
                        (None, None) => return,
                    };
                    let peer_key = if !msg.peer_id.trim().is_empty() {
                        msg.peer_id.trim().to_string()
                    } else {
                        primary.to_string()
                    };
                    let peer_label = if !msg.title.trim().is_empty() {
                        msg.title.trim().to_string()
                    } else {
                        peer_key.clone()
                    };

                    // Per-peer guardrail: allow controlling multiple DIFFERENT PCs simultaneously,
                    // while preventing duplicate windows to the SAME PC (focusing the existing one instead).
                    if let Ok(mut map) = viewers_ipc.lock() {
                        map.retain(|_, v| matches!(v.child.try_wait(), Ok(None)));
                        if let Some(existing) = map.get(&peer_key) {
                            crate::viewer::focus_viewer_window_by_pid(existing.pid);
                            let _ = proxy.send_event(UiEvent::Toast {
                                msg: format!("「{}」的远控窗口已在运行，已为你切回该窗口", existing.peer_name),
                                kind: "info".into(),
                            });
                            return;
                        }
                    }

                    let secret = cfg.map(|c| c.secret).unwrap_or_default();
                    if let Ok(exe) = std::env::current_exe() {
                        let mut cmd = Command::new(exe);
                        cmd.args(["--connect", &primary.to_string()]);
                        if let Some(fb) = fallback {
                            cmd.args(["--fallback", &fb.to_string()]);
                        }
                        // Do not drop this peer's registered IPv6 address when
                        // LAN and the overlay already occupied the two CLI slots.
                        cmd.env_remove("UULITE_NATIVE_V6_CANDIDATE");
                        if let Some(candidate) = ipv6_opt.filter(|a| *a != primary) {
                            cmd.env("UULITE_NATIVE_V6_CANDIDATE", candidate.to_string());
                        }
                        cmd.env("UULITE_QUIC_PORT", quic_port.to_string());
                        cmd.env("UULITE_PEER_ID", &peer_key);
                        cmd.env("UULITE_VIRTUAL_DISPLAY", if msg.virtual_display { "1" } else { "0" });
                        if !msg.title.trim().is_empty() {
                            cmd.env("UULITE_PEER_NAME", msg.title.trim());
                        }
                        if !msg.lang.trim().is_empty() {
                            cmd.env("UULITE_LANG", msg.lang.trim());
                        }
                        // Pass room secret (+ optional host access PIN) via env var rather than visible cmdline.
                        if !secret.is_empty() {
                            let pin = msg.pin.trim();
                            let token = if pin.is_empty() {
                                secret
                            } else {
                                format!("{secret}|{pin}")
                            };
                            cmd.env("UULITE_ROOM_SECRET", &token);
                        }
                        if msg.pro_stats {
                            cmd.env("UULITE_STATS_MODE", "2");
                        }
                        if msg.width >= 640 && msg.height >= 480 {
                            cmd.args([
                                "--width",
                                &msg.width.clamp(640, 3840).to_string(),
                                "--height",
                                &msg.height.clamp(480, 2160).to_string(),
                            ]);
                        }
                        if msg.fps >= 15 {
                            cmd.args(["--fps", &msg.fps.clamp(15, 144).to_string()]);
                        }
                        if msg.kbps >= 2_000 {
                            cmd.args(["--kbps", &msg.kbps.clamp(2_000, 60_000).to_string()]);
                        }
                        cmd.args(["--sharpness", &msg.sharpness.min(3).to_string()]);
                        if msg.view_only {
                            cmd.arg("--view-only");
                        }
                        if let Ok(child) = cmd.spawn() {
                            let pid = child.id();
                            if let Ok(mut map) = viewers_ipc.lock() {
                                map.insert(
                                    peer_key.clone(),
                                    ActiveViewerEntry {
                                        peer_id: peer_key,
                                        peer_name: peer_label,
                                        view_only: msg.view_only,
                                        pid,
                                        child,
                                    },
                                );
                                let json = serialize_active_viewers(&map);
                                let _ = proxy.send_event(UiEvent::ActiveViewers(json));
                            }
                        }
                    }
                }
                _ => {}
            }
        })
        .build(&window)
        .map_err(|e| anyhow::anyhow!("webview build failed: {e}"))?;
    harden_native_webview(&webview);
    if start_minimized {
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let _ = webview.set_memory_usage_level(wry::MemoryUsageLevel::Low);
        }
    }

    event_loop.run(move |event, _, control_flow| {
        let _keep_tray = &tray;
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(ev) => match ev {
                UiEvent::DragWindow => {
                    let _ = window.drag_window();
                }
                UiEvent::Minimize => {
                    window.set_minimized(true);
                }
                UiEvent::HideToTray => {
                    window.set_visible(false);
                    #[cfg(windows)]
                    {
                        use wry::WebViewExtWindows;
                        let _ = webview.set_memory_usage_level(wry::MemoryUsageLevel::Low);
                    }
                }
                UiEvent::RestoreFromTray => {
                    #[cfg(windows)]
                    {
                        use wry::WebViewExtWindows;
                        let _ = webview.set_memory_usage_level(wry::MemoryUsageLevel::Normal);
                    }
                    window.set_visible(true);
                    window.set_minimized(false);
                    window.set_focus();
                }
                UiEvent::ToggleMaximize => {
                    window.set_maximized(!window.is_maximized());
                }
                UiEvent::SetTheme(dark) => {
                    let bg = if dark {
                        (16, 20, 29, 255)
                    } else {
                        (239, 243, 249, 255)
                    };
                    let _ = webview.set_background_color(bg);
                    #[cfg(windows)]
                    {
                        use tao::platform::windows::WindowExtWindows;
                        use wry::WebViewExtWindows;
                        apply_win11_theme_frame(window.hwnd(), dark);
                        let _ = webview.set_theme(if dark {
                            wry::Theme::Dark
                        } else {
                            wry::Theme::Light
                        });
                    }
                }
                UiEvent::Close => {
                    hb_stop.store(true, Ordering::Release);
                    post_ui_bye(&api_base);
                    *control_flow = ControlFlow::Exit;
                }
                UiEvent::TrayBalloon { title, body } => {
                    tray.show_balloon(&title, &body);
                }
                UiEvent::Toast { msg, kind } => {
                    if let (Ok(m_js), Ok(k_js)) = (
                        serde_json::to_string(&msg),
                        serde_json::to_string(&kind),
                    ) {
                        let js = format!("if(window.__onToast)window.__onToast({m_js},{k_js});");
                        let _ = webview.evaluate_script(&js);
                    }
                }
                UiEvent::Wallpaper { peer_id, data_url } => {
                    if let (Ok(pid_js), Ok(url_js)) = (
                        serde_json::to_string(&peer_id),
                        serde_json::to_string(&data_url),
                    ) {
                        let js = format!(
                            "if(window.__onWallpaper)window.__onWallpaper({pid_js},{url_js});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
                UiEvent::HostInfo { peer_id, info_json } => {
                    if let Ok(pid_js) = serde_json::to_string(&peer_id) {
                        let js = format!(
                            "if(window.__onHostInfo)window.__onHostInfo({pid_js},{info_json});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
                UiEvent::LocalConfig(cfg_json) => {
                    let js = format!(
                        "if(window.__onLocalConfig)window.__onLocalConfig({cfg_json});"
                    );
                    let _ = webview.evaluate_script(&js);
                }
                UiEvent::ExportedConfig { kind, json } => {
                    if let Ok(kind_js) = serde_json::to_string(&kind) {
                        let js = format!(
                            "if(window.__onExportedConfig)window.__onExportedConfig({kind_js},{json});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
                UiEvent::LocalImportResult(res_json) => {
                    let js = format!(
                        "if(window.__onLocalImportResult)window.__onLocalImportResult({res_json});"
                    );
                    let _ = webview.evaluate_script(&js);
                }
                UiEvent::CustomWallpaper { data_url, activate } => {
                    if let Ok(url_js) = serde_json::to_string(&data_url) {
                        let js = format!(
                            "if(window.__onCustomWallpaper)window.__onCustomWallpaper({url_js},{activate});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
                UiEvent::PrivacyWallpaper { data_url } => {
                    if let Ok(url_js) = serde_json::to_string(&data_url) {
                        let js = format!(
                            "if(window.__onPrivacyWallpaper)window.__onPrivacyWallpaper({url_js});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
                UiEvent::ActiveViewers(json) => {
                    let js = format!(
                        "if(window.__onActiveViewers)window.__onActiveViewers({json});"
                    );
                    let _ = webview.evaluate_script(&js);
                }
                UiEvent::IncomingDiagnostics(payload) => {
                    let _ = webview.evaluate_script(&format!(
                        "window.updateIncomingDiagnostics?.({payload});"
                    ));
                }
                UiEvent::UpdateProgress(percent, status) => {
                    let msg = serde_json::json!(status);
                    let _ = webview.evaluate_script(&format!("window.__updateProgress?.({percent},{msg});"));
                }
                UiEvent::UpdateResult { json, manual } => {
                    let js = format!(
                        "if(window.__onUpdateResult)window.__onUpdateResult({json},{manual});"
                    );
                    let _ = webview.evaluate_script(&js);
                }
            },
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if close_to_tray.load(Ordering::Acquire) {
                    window.set_visible(false);
                    #[cfg(windows)]
                    {
                        use wry::WebViewExtWindows;
                        let _ = webview.set_memory_usage_level(wry::MemoryUsageLevel::Low);
                    }
                } else {
                    hb_stop.store(true, Ordering::Release);
                    post_ui_bye(&api_base);
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}
