/// Enables Per-Monitor V2 DPI awareness for crisp coordinate mapping on Windows.
pub fn set_per_monitor_dpi_aware() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Converts normalized monitor coordinates `(0.0..=1.0)` on monitor rect
/// `(mon_x, mon_y, mon_w, mon_h)` into exact Windows `SendInput`
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` `(0..=65535)` coordinates
/// using Win32's exact half-pixel-centered inverse (`floor((px - vx + 0.5) * 65536 / vw)`).
#[inline]
pub fn map_monitor_norm_to_vdesk_abs(
    norm_x: f32,
    norm_y: f32,
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let mw = mon_w.max(1) as f64;
    let mh = mon_h.max(1) as f64;
    let vw = vw.max(1) as f64;
    let vh = vh.max(1) as f64;

    let px = mon_x as f64 + norm_x.clamp(0.0, 1.0) as f64 * (mw - 1.0);
    let py = mon_y as f64 + norm_y.clamp(0.0, 1.0) as f64 * (mh - 1.0);

    let dx = (((px - vx as f64 + 0.5) * 65536.0) / vw)
        .floor()
        .clamp(0.0, 65535.0) as i32;
    let dy = (((py - vy as f64 + 0.5) * 65536.0) / vh)
        .floor()
        .clamp(0.0, 65535.0) as i32;
    (dx, dy)
}

/// Injects remote mouse move on Windows using `SendInput`, accurately mapping
/// normalized monitor coordinates `(0.0..=1.0)` on the selected monitor rect
/// `(mon_x, mon_y, mon_w, mon_h)` into Windows virtual desktop space.
pub fn inject_mouse_move_in_rect(
    norm_x: f32,
    norm_y: f32,
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
            MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let (dx, dy) =
            map_monitor_norm_to_vdesk_abs(norm_x, norm_y, mon_x, mon_y, mon_w, mon_h, vx, vy, vw, vh);

        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    dwFlags: MOUSEEVENTF_MOVE
                        | MOUSEEVENTF_MOVE_NOCOALESCE
                        | MOUSEEVENTF_ABSOLUTE
                        | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        let sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            tracing::warn!("SendInput(MouseMove) failed: err={:?}", GetLastError());
            return false;
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = (norm_x, norm_y, mon_x, mon_y, mon_w, mon_h);
        true
    }
}

/// Injects remote mouse move on the primary monitor (`(0, 0, SM_CXSCREEN, SM_CYSCREEN)`).
pub fn inject_mouse_move(norm_x: f32, norm_y: f32) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
        let prim_w = GetSystemMetrics(SM_CXSCREEN).max(1) as u32;
        let prim_h = GetSystemMetrics(SM_CYSCREEN).max(1) as u32;
        inject_mouse_move_in_rect(norm_x, norm_y, 0, 0, prim_w, prim_h)
    }
    #[cfg(not(windows))]
    {
        let _ = (norm_x, norm_y);
        true
    }
}

/// Injects relative raw mouse delta for FPS / 3D games (`MOUSEEVENTF_MOVE` without `ABSOLUTE`).
pub fn inject_mouse_relative(dx: i32, dy: i32) -> bool {
    if dx == 0 && dy == 0 {
        return true;
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEEVENTF_MOVE_NOCOALESCE,
            MOUSEINPUT,
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: dx.clamp(-2000, 2000),
                    dy: dy.clamp(-2000, 2000),
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_MOVE_NOCOALESCE,
                    ..Default::default()
                },
            },
        };
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = (dx, dy);
        true
    }
}

/// Sends a real Windows Secure Attention Sequence (`Ctrl+Alt+Del`) via `sas.dll` (`SendSAS(FALSE)`).
/// Works when called from the elevated Session-0 LocalSystem `UULiteService`.
pub fn send_sas_ctrl_alt_del() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::core::{PCSTR, PCWSTR};
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let dll: Vec<u16> = "sas.dll\0".encode_utf16().collect();
        let Ok(h) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return false;
        };
        let Some(f) = GetProcAddress(h, PCSTR(b"SendSAS\0".as_ptr())) else {
            return false;
        };
        let send_sas: unsafe extern "system" fn(i32) = std::mem::transmute(f);
        send_sas(0); // FALSE = called from service
        true
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Executes a remote Windows power action (`reboot` or `shutdown`).
pub fn execute_power_action(action: &str) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let args: &[&str] = match action {
            "reboot" => &["/r", "/t", "2", "/f"],
            "shutdown" => &["/s", "/t", "2", "/f"],
            _ => return false,
        };
        std::process::Command::new("shutdown.exe")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        false
    }
}

/// Injects mouse button press/release (0=left, 1=right, 2=middle, 3=back/X1, 4=forward/X2).
pub fn inject_mouse_button(button: u8, down: bool) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
            MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
        };
        const XBUTTON1: u32 = 0x0001;
        const XBUTTON2: u32 = 0x0002;
        let (flags, mouse_data) = match (button, down) {
            (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (0, false) => (MOUSEEVENTF_LEFTUP, 0),
            (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (3, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
            (3, false) => (MOUSEEVENTF_XUP, XBUTTON1),
            (4, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
            (4, false) => (MOUSEEVENTF_XUP, XBUTTON2),
            _ => return true,
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: mouse_data,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            tracing::warn!(
                "SendInput(MouseButton btn={} down={}) failed: err={:?}",
                button,
                down,
                GetLastError()
            );
            return false;
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = (button, down);
        true
    }
}

/// Injects vertical (`dy`) and horizontal (`dx`) mouse wheel scroll events.
pub fn inject_mouse_wheel(dx: i16, dy: i16) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL,
            MOUSEINPUT,
        };
        let mut inputs = [INPUT::default(); 2];
        let mut count = 0usize;
        if dy != 0 {
            inputs[count] = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: (dy as i32) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        ..Default::default()
                    },
                },
            };
            count += 1;
        }
        if dx != 0 {
            inputs[count] = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: (dx as i32) as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        ..Default::default()
                    },
                },
            };
            count += 1;
        }
        if count == 0 {
            return true;
        }
        let sent = SendInput(&inputs[..count], std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            tracing::warn!("SendInput(MouseWheel) failed: err={:?}", GetLastError());
            return false;
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = (dx, dy);
        true
    }
}

/// Injects keyboard events using hardware scancode (`KEYEVENTF_SCANCODE` +
/// `KEYEVENTF_EXTENDEDKEY`) when `scan != 0`, preserving left/right modifiers.
pub fn inject_key(vk: u16, scan: u16, down: bool) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
            KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
            MAPVK_VK_TO_VSC, VIRTUAL_KEY,
        };

        let mut flags = KEYBD_EVENT_FLAGS(0);
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }

        let (use_vk, use_scan) = if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
            if (scan & 0xE000) == 0xE000 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            (0u16, scan & 0x00FF)
        } else {
            let mapped = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16;
            let is_ext = matches!(
                vk,
                0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0xA3 | 0xA5
            );
            if is_ext {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            (vk, mapped)
        };

        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(use_vk),
                    wScan: use_scan,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            tracing::warn!(
                "SendInput(Key vk=0x{:x} scan=0x{:x} down={}) failed: err={:?}",
                vk,
                scan,
                down,
                GetLastError()
            );
            return false;
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = (vk, scan, down);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::map_monitor_norm_to_vdesk_abs;

    #[test]
    fn test_vdesk_mouse_mapping_exact_multimonitor_negative_y() {
        // Simulates a dual-monitor vertical stack:
        // DISPLAY1 (0, 0, 2560, 1440) + DISPLAY2 (300, -1080, 1920, 1080)
        // Virtual screen: (0, -1080, 2560, 2520)
        let (vx, vy, vw, vh) = (0, -1080, 2560, 2520);
        let win_px = |d: i32, origin: i32, span: i32| origin + ((d as i64 * span as i64) >> 16) as i32;

        // Primary monitor corners
        let (dx0, dy0) = map_monitor_norm_to_vdesk_abs(0.0, 0.0, 0, 0, 2560, 1440, vx, vy, vw, vh);
        assert_eq!((win_px(dx0, vx, vw), win_px(dy0, vy, vh)), (0, 0));

        let (dx1, dy1) = map_monitor_norm_to_vdesk_abs(1.0, 1.0, 0, 0, 2560, 1440, vx, vy, vw, vh);
        assert_eq!((win_px(dx1, vx, vw), win_px(dy1, vy, vh)), (2559, 1439));

        // Secondary monitor above (negative Y)
        let (dx2, dy2) = map_monitor_norm_to_vdesk_abs(0.0, 0.0, 300, -1080, 1920, 1080, vx, vy, vw, vh);
        assert_eq!((win_px(dx2, vx, vw), win_px(dy2, vy, vh)), (300, -1080));

        let (dx3, dy3) = map_monitor_norm_to_vdesk_abs(1.0, 1.0, 300, -1080, 1920, 1080, vx, vy, vw, vh);
        assert_eq!((win_px(dx3, vx, vw), win_px(dy3, vy, vh)), (2219, -1));
    }
}
