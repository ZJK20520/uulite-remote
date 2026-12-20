//! Interactive desktop only. No path or window handle supplied by the viewer
//! is used as a destination. Only the service can name a verified local file.
use std::path::Path;
use uu_media::{clipboard, input};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND, POINT},
    System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION},
    UI::{Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind { Desktop, Explorer, Chat, Other }

fn classify(exe: &str, class: &str) -> Kind {
    match (exe, class) {
        ("explorer.exe", "Progman" | "WorkerW") => Kind::Desktop,
        ("explorer.exe", "CabinetWClass" | "ExploreWClass") => Kind::Explorer,
        ("qq.exe" | "qqnt.exe" | "tim.exe" | "wechat.exe" | "weixin.exe", _) => Kind::Chat,
        _ => Kind::Other,
    }
}

pub fn foreground() -> usize {
    #[cfg(windows)]
    unsafe { return GetForegroundWindow() as usize; }
    #[cfg(not(windows))]
    { 0 }
}

fn paste(focus: usize, seq: u32) {
    #[cfg(windows)]
    unsafe {
        if focus == 0 || foreground() != focus || seq != clipboard::sequence() ||
            [0x10, 0x12, 0x5b, 0x5c].iter().any(|key| GetAsyncKeyState(*key) < 0) {
            return;
        }
        let ctrl = GetAsyncKeyState(0x11) < 0;
        if !ctrl && !input::inject_key(0x11, 0x1d, true) { return; }
        input::inject_key(0x56, 0x2f, true);
        input::inject_key(0x56, 0x2f, false);
        if !ctrl { input::inject_key(0x11, 0x1d, false); }
    }
}

pub fn paste_image(bytes: &[u8], focus: usize) -> bool {
    if focus == 0 || clipboard::write_image_jpeg(bytes).is_err() { return false; }
    paste(focus, clipboard::sequence());
    true
}

#[derive(PartialEq)]
pub struct Target {
    window: usize,
    caption: Vec<u16>,
    pid: u32,
    kind: Kind,
    x: i32,
    y: i32,
}

impl Target {
    pub fn capture(point: [f32; 2], rect: Option<(i32, i32, u32, u32)>) -> Option<Self> {
        #[cfg(windows)]
        unsafe {
            let (mx, my, w, h) = rect.unwrap_or_else(|| (0, 0,
                GetSystemMetrics(SM_CXSCREEN) as u32, GetSystemMetrics(SM_CYSCREEN) as u32));
            if w == 0 || h == 0 { return None; }
            let x = mx + (point[0] * (w - 1) as f32).round() as i32;
            let y = my + (point[1] * (h - 1) as f32).round() as i32;
            return Self::at(x, y);
        }
        #[cfg(not(windows))]
        { None }
    }

    #[cfg(windows)]
    unsafe fn at(x: i32, y: i32) -> Option<Self> {
        let root = GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT);
        if root.is_null() { return None; }
        let mut pid = 0;
        GetWindowThreadProcessId(root, &mut pid);
        let mut class = [0u16; 128];
        let len = GetClassNameW(root, class.as_mut_ptr(), class.len() as i32);
        let class = String::from_utf16_lossy(&class[..len as usize]);
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc.is_null() { return None; }
        let mut name = [0u16; 1024];
        let mut len = name.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, 0, name.as_mut_ptr(), &mut len);
        CloseHandle(proc);
        if ok == 0 { return None; }
        let name = String::from_utf16_lossy(&name[..len as usize]).to_ascii_lowercase();
        let kind = classify(name.rsplit('\\').next()?, &class);
        // The same Explorer/chat HWND can navigate while the transfer is running.
        let mut caption = vec![0u16; 1024];
        let len = GetWindowTextW(root, caption.as_mut_ptr(), caption.len() as i32);
        caption.truncate(len as usize);
        Some(Self { window: root as usize, caption, pid, kind, x, y })
    }

    pub fn deliver(self, path: &Path) -> bool {
        #[cfg(windows)]
        unsafe {
            let ext = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            let bitmap = if self.kind == Kind::Chat && matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "bmp") {
                clipboard::image_file_dib(path).ok()
            } else { None };
            if Self::at(self.x, self.y).as_ref() != Some(&self) { return false; }
            if self.kind == Kind::Desktop {
                if let Some(saved) = clipboard::copy_file_to_user_desktop(path) {
                    // Explorer needs a moment to enumerate the new item. Auto-arrange
                    // can still override the suggested icon position.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    let _ = clipboard::position_desktop_item(&saved, self.x, self.y);
                }
                return false;
            }
            let written = if let Some(dib) = bitmap {
                clipboard::write_dib(&dib)
            } else {
                clipboard::write_file_paths(&[path.to_owned()])
            };
            if written.is_err() { return false; }
            let seq = clipboard::sequence();
            if self.kind == Kind::Chat || self.kind == Kind::Explorer {
                if foreground() != self.window { SetForegroundWindow(self.window as HWND); }
                if Self::at(self.x, self.y).as_ref() == Some(&self) {
                    paste(self.window, seq);
                }
                // Give the target a chance to read CF_HDROP before a subsequent file.
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            return true;
        }
        #[cfg(not(windows))]
        { false }
    }
}

#[test]
fn auto_paste_is_limited_to_known_windows() {
    assert_eq!(classify("qq.exe", "TXGuiFoundation"), Kind::Chat);
    assert_eq!(classify("explorer.exe", "CabinetWClass"), Kind::Explorer);
    assert_eq!(classify("explorer.exe", "WorkerW"), Kind::Desktop);
    assert_eq!(classify("other.exe", "WorkerW"), Kind::Other);
    assert_eq!(classify("explorer.exe", "Shell_TrayWnd"), Kind::Other);
}
