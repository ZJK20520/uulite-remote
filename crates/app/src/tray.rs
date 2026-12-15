//! Native Win32 system tray icon (`Shell_NotifyIconW`) with left-click restore,
//! right-click popup menu (打开主界面 / 退出), and balloon notifications when controlled.

#[derive(Debug, Clone, Copy)]
pub enum TrayAction {
    ShowMain,
    Quit,
}

pub struct TrayHandle {
    #[cfg(windows)]
    msg_hwnd: std::sync::Arc<std::sync::atomic::AtomicIsize>,
}

impl TrayHandle {
    pub fn spawn<F>(on_action: F) -> Self
    where
        F: Fn(TrayAction) + Send + Sync + 'static,
    {
        #[cfg(windows)]
        {
            let msg_hwnd = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
            let hwnd_out = msg_hwnd.clone();
            std::thread::spawn(move || {
                win_tray::run_tray_thread(hwnd_out, on_action);
            });
            Self { msg_hwnd }
        }
        #[cfg(not(windows))]
        {
            let _ = on_action;
            Self {}
        }
    }

    /// Shows a native Windows tray balloon toast (e.g. when a remote controller connects).
    pub fn show_balloon(&self, title: &str, body: &str) {
        #[cfg(windows)]
        {
            let h = self.msg_hwnd.load(std::sync::atomic::Ordering::Acquire);
            if h != 0 {
                win_tray::post_balloon(h, title, body);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (title, body);
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let h = self.msg_hwnd.swap(0, std::sync::atomic::Ordering::AcqRel);
            if h != 0 {
                win_tray::destroy_tray(h);
            }
        }
    }
}

#[cfg(windows)]
mod win_tray {
    use super::TrayAction;
    use std::ptr;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
        NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, LoadImageW, PostMessageW, PostQuitMessage,
        RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, IMAGE_ICON,
        LR_DEFAULTSIZE, LR_SHARED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RETURNCMD, WM_APP, WM_CLOSE, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP,
        WNDCLASSW,
    };

    const WM_TRAY_CB: u32 = WM_APP + 17;
    const TRAY_UID: u32 = 1001;
    const CMD_SHOW: usize = 101;
    const CMD_QUIT: usize = 102;

    static CALLBACK: OnceLock<Arc<dyn Fn(TrayAction) + Send + Sync>> = OnceLock::new();

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn copy_wide_fixed<const N: usize>(s: &str, dst: &mut [u16; N]) {
        dst.fill(0);
        for (i, ch) in s.encode_utf16().take(N.saturating_sub(1)).enumerate() {
            dst[i] = ch;
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_TRAY_CB {
            let ev = (lparam & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                if let Some(cb) = CALLBACK.get() {
                    cb(TrayAction::ShowMain);
                }
                return 0;
            }
            if ev == WM_RBUTTONUP {
                let hmenu = CreatePopupMenu();
                if !hmenu.is_null() {
                    let s_open = to_wide("打开 UU Lite 主界面");
                    let s_quit = to_wide("退出 UU Lite");
                    AppendMenuW(hmenu, MF_STRING, CMD_SHOW, s_open.as_ptr());
                    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
                    AppendMenuW(hmenu, MF_STRING, CMD_QUIT, s_quit.as_ptr());
                    let mut pt = POINT { x: 0, y: 0 };
                    let _ = GetCursorPos(&mut pt);
                    let _ = SetForegroundWindow(hwnd);
                    let cmd = TrackPopupMenu(
                        hmenu,
                        TPM_RETURNCMD | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                        pt.x,
                        pt.y,
                        0,
                        hwnd,
                        ptr::null(),
                    ) as usize;
                    DestroyMenu(hmenu);
                    if let Some(cb) = CALLBACK.get() {
                        if cmd == CMD_SHOW {
                            cb(TrayAction::ShowMain);
                        } else if cmd == CMD_QUIT {
                            cb(TrayAction::Quit);
                        }
                    }
                }
                return 0;
            }
        } else if msg == WM_CLOSE {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_UID;
            Shell_NotifyIconW(NIM_DELETE, &nid);
            DestroyWindow(hwnd);
            return 0;
        } else if msg == WM_DESTROY {
            PostQuitMessage(0);
            return 0;
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run_tray_thread<F>(hwnd_out: Arc<AtomicIsize>, on_action: F)
    where
        F: Fn(TrayAction) + Send + Sync + 'static,
    {
        let _ = CALLBACK.set(Arc::new(on_action));
        unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            let cls_name = to_wide("UULiteV3TrayHost");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinst,
                lpszClassName: cls_name.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                cls_name.as_ptr(),
                cls_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            hwnd_out.store(hwnd as isize, Ordering::Release);

            let res_id = 1usize as *const u16;
            let icon = LoadImageW(hinst, res_id, IMAGE_ICON, 16, 16, LR_SHARED);
            let icon = if icon.is_null() {
                LoadImageW(hinst, res_id, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE | LR_SHARED)
            } else {
                icon
            };

            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CB;
            nid.hIcon = icon;
            copy_wide_fixed("UU Lite 远程", &mut nid.szTip);
            Shell_NotifyIconW(NIM_ADD, &nid);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub fn post_balloon(hwnd_raw: isize, title: &str, body: &str) {
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd_raw as HWND;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_INFO;
            nid.dwInfoFlags = NIIF_INFO;
            copy_wide_fixed(title, &mut nid.szInfoTitle);
            copy_wide_fixed(body, &mut nid.szInfo);
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn destroy_tray(hwnd_raw: isize) {
        unsafe {
            let _ = PostMessageW(hwnd_raw as HWND, WM_CLOSE, 0, 0);
        }
    }
}
