//! Multi-monitor enumeration, virtual display (IddCx/VDD) detection,
//! display wake lock, headless recovery, and black-screen frame detection.

use uu_proto::DisplayInfo;

/// Keywords that identify known Windows IddCx / Virtual Display Drivers.
const VIRTUAL_DISPLAY_KEYWORDS: &[&str] = &[
    "idd",
    "virtual display",
    "parsec",
    "mtt",
    "mike",
    "gameviewer",
    "sunshine",
    "apollo",
    "spacedesk",
    "amyuni",
    "lumin",
    "citrix",
    "cvgdod",
    "qxl",
    "indirect",
];

pub fn is_virtual_display_name(adapter: &str) -> bool {
    let lower = adapter.to_ascii_lowercase();
    VIRTUAL_DISPLAY_KEYWORDS.iter().any(|k| lower.contains(k))
}

/// Fast O(1) 64-point luma sample check to detect completely black/zeroed BGRA frames
/// (common when DXGI attaches to a disabled PnP monitor or locked exclusive-fullscreen surface).
pub fn is_frame_all_black(bgra: &[u8], width: u32, height: u32) -> bool {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return true;
    }
    let step_x = (w / 8).max(1);
    let step_y = (h / 8).max(1);
    for gy in 0..8 {
        let y = (gy * step_y + step_y / 2).min(h - 1);
        let row = y * w * 4;
        for gx in 0..8 {
            let x = (gx * step_x + step_x / 2).min(w - 1);
            let off = row + x * 4;
            if bgra[off] > 2 || bgra[off + 1] > 2 || bgra[off + 2] > 2 {
                return false;
            }
        }
    }
    true
}

/// Prevents Windows from turning off the display or entering sleep while a remote session is active.
pub fn keep_display_awake() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Power::{
            SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
        };
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
}

/// Gently wakes a sleeping/blanked monitor without altering display resolution or disturbing games.
pub fn wake_display_gentle() {
    keep_display_awake();
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
        };
        // A 0-pixel relative move resets Windows' idle display-off timer without moving the cursor.
        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        };
        let _ = SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
    }
}

/// Enumerates all attached desktop displays across ALL DXGI adapters (dGPU + iGPU + virtual),
/// falling back to Win32 `EnumDisplayMonitors` when DXGI has no attached outputs.
pub fn list_displays() -> Vec<DisplayInfo> {
    #[cfg(windows)]
    {
        let mut out = list_displays_dxgi();
        if out.is_empty() {
            out = list_displays_gdi();
        }
        // Sort primary monitor first so index 0 is always the primary active desktop.
        out.sort_by_key(|d| (!d.primary, d.x, d.y));
        for (i, d) in out.iter_mut().enumerate() {
            d.index = i as u32;
        }
        out
    }
    #[cfg(not(windows))]
    {
        vec![DisplayInfo {
            index: 0,
            name: "DISPLAY1".into(),
            adapter: "Generic".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            is_virtual: false,
        }]
    }
}

/// Returns `true` if any installed display adapter (attached or detached) looks like an
/// IddCx / Virtual Display Driver (VDD, Parsec VDD, UU Idd, Sunshine/Apollo VDD, etc.).
pub fn detect_virtual_display_driver() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            for ai in 0..16u32 {
                let Ok(adapter) = factory.EnumAdapters1(ai) else {
                    break;
                };
                if let Ok(desc) = adapter.GetDesc1() {
                    let nul = desc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..nul]);
                    if is_virtual_display_name(&name) {
                        return true;
                    }
                }
            }
        }
        // Also scan EnumDisplayDevicesW for detached IddCx adapters (e.g. disabled virtual screens).
        use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};
        for idx in 0..32u32 {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(None, idx, &mut dd, 0).as_bool() {
                break;
            }
            let nul = dd
                .DeviceString
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(dd.DeviceString.len());
            let name = String::from_utf16_lossy(&dd.DeviceString[..nul]);
            if is_virtual_display_name(&name) {
                return true;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Attempts non-destructive display recovery ONLY when Windows currently has 0 attached
/// desktop outputs (true headless state) or when explicitly triggered by the user.
/// Never alters resolution on an already-lit monitor so active games are never disrupted.
pub fn recover_headless_display() -> bool {
    wake_display_gentle();
    #[cfg(windows)]
    {
        if !list_displays().is_empty() {
            return true;
        }
        unsafe {
            use windows::Win32::Devices::Display::{
                SetDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND,
            };
            // Ask Windows CCD to attach any available display (including installed IddCx VDD).
            let rc = SetDisplayConfig(
                None,
                None,
                SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES,
            );
            if rc == 0 {
                tracing::info!("display: SetDisplayConfig(EXTEND) succeeded for headless recovery");
                std::thread::sleep(std::time::Duration::from_millis(350));
                return !list_displays().is_empty();
            }
            tracing::warn!("display: headless SetDisplayConfig returned {rc}");
        }
        false
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[cfg(windows)]
fn list_displays_dxgi() -> Vec<DisplayInfo> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        for ai in 0..16u32 {
            let Ok(adapter) = factory.EnumAdapters1(ai) else {
                break;
            };
            let adapter_name = adapter
                .GetDesc1()
                .map(|d| {
                    let nul = d
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..nul])
                })
                .unwrap_or_default();
            for oi in 0..16u32 {
                let Ok(output) = adapter.EnumOutputs(oi) else {
                    break;
                };
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = desc.DesktopCoordinates;
                let w = (r.right - r.left).max(0) as u32;
                let h = (r.bottom - r.top).max(0) as u32;
                if w == 0 || h == 0 {
                    continue;
                }
                let nul = desc
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.DeviceName.len());
                let dev_name = String::from_utf16_lossy(&desc.DeviceName[..nul]);
                let primary = r.left <= 0 && r.right > 0 && r.top <= 0 && r.bottom > 0;
                out.push(DisplayInfo {
                    index: out.len() as u32,
                    name: dev_name,
                    adapter: adapter_name.clone(),
                    x: r.left,
                    y: r.top,
                    width: w,
                    height: h,
                    primary,
                    is_virtual: is_virtual_display_name(&adapter_name),
                });
            }
        }
    }
    out
}

#[cfg(windows)]
fn list_displays_gdi() -> Vec<DisplayInfo> {
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    const MONITORINFOF_PRIMARY: u32 = 1;

    unsafe extern "system" fn cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<DisplayInfo>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
            let r = mi.monitorInfo.rcMonitor;
            let w = (r.right - r.left).max(0) as u32;
            let h = (r.bottom - r.top).max(0) as u32;
            if w > 0 && h > 0 {
                let nul = mi
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(mi.szDevice.len());
                let name = String::from_utf16_lossy(&mi.szDevice[..nul]);
                list.push(DisplayInfo {
                    index: list.len() as u32,
                    name,
                    adapter: "GDI Desktop".into(),
                    x: r.left,
                    y: r.top,
                    width: w,
                    height: h,
                    primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                    is_virtual: false,
                });
            }
        }
        BOOL(1)
    }

    let mut list: Vec<DisplayInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(cb),
            LPARAM(&mut list as *mut Vec<DisplayInfo> as isize),
        );
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_black_frame_detector_and_vdd_names() {
        let black = vec![0u8; 64 * 64 * 4];
        assert!(is_frame_all_black(&black, 64, 64));

        let mut lit = vec![0u8; 64 * 64 * 4];
        let mid = (36 * 64 + 36) * 4;
        lit[mid] = 120;
        assert!(!is_frame_all_black(&lit, 64, 64));

        assert!(is_virtual_display_name("Virtual Display Driver by MTT"));
        assert!(is_virtual_display_name("Parsec Virtual Display Adapter"));
        assert!(is_virtual_display_name("GameViewerIddDriver"));
        assert!(!is_virtual_display_name("NVIDIA GeForce RTX 4070"));
    }
}
