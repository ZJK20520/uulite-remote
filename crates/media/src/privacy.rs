//! Native Windows Privacy Screen & Host Display/System Helpers.
//!
//! Creates a topmost click-through black shield covering the entire virtual
//! desktop and marks it `WDA_EXCLUDEFROMCAPTURE` (0x11, Windows 10 2004+),
//! so physical onlookers see a dark privacy screen while DXGI Desktop
//! Duplication captures the underlying desktop cleanly for the remote controller.

use anyhow::Result;

/// Locks the active interactive Windows workstation (`Win+L`).
pub fn lock_workstation() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn LockWorkStation() -> i32;
        }
        unsafe { LockWorkStation() != 0 }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Queries the primary display's current `(width, height, refresh_hz)`.
/// Falls back to `ENUM_REGISTRY_SETTINGS` when running in Session 0 (`1024x768`).
pub fn query_display_mode() -> (u32, u32, u32) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Gdi::{
            EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_REGISTRY_SETTINGS,
        };
        unsafe {
            let mut cur: DEVMODEW = std::mem::zeroed();
            cur.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let got_cur = EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut cur).as_bool();
            if got_cur && !(cur.dmPelsWidth == 1024 && cur.dmPelsHeight == 768) {
                return (cur.dmPelsWidth, cur.dmPelsHeight, cur.dmDisplayFrequency);
            }
            let mut reg: DEVMODEW = std::mem::zeroed();
            reg.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(None, ENUM_REGISTRY_SETTINGS, &mut reg).as_bool()
                && reg.dmPelsWidth > 0
                && reg.dmPelsHeight > 0
                && !(reg.dmPelsWidth == 1024 && reg.dmPelsHeight == 768)
            {
                return (
                    reg.dmPelsWidth,
                    reg.dmPelsHeight,
                    reg.dmDisplayFrequency.max(60),
                );
            }
            // In Session 0 (Windows Service), NULL device queries WinDisc (1024x768).
            // Probe physical \\.\DISPLAY1 registry mode so HostInfo reports real resolution before UI opens.
            let disp1: Vec<u16> = "\\\\.\\DISPLAY1\0".encode_utf16().collect();
            let mut reg1: DEVMODEW = std::mem::zeroed();
            reg1.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(
                windows::core::PCWSTR(disp1.as_ptr()),
                ENUM_REGISTRY_SETTINGS,
                &mut reg1,
            )
            .as_bool()
                && reg1.dmPelsWidth >= 640
                && reg1.dmPelsHeight >= 480
                && !(reg1.dmPelsWidth == 1024 && reg1.dmPelsHeight == 768)
            {
                return (
                    reg1.dmPelsWidth,
                    reg1.dmPelsHeight,
                    reg1.dmDisplayFrequency.max(60),
                );
            }
            if got_cur {
                return (cur.dmPelsWidth, cur.dmPelsHeight, cur.dmDisplayFrequency);
            }
        }
        (1920, 1080, 60)
    }
    #[cfg(not(windows))]
    {
        (1920, 1080, 60)
    }
}

/// Returns a concise human-readable OS build label (e.g., `"Win11 (26100)"`).
pub fn query_os_version() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct RtlOsVersionInfoW {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            csd: [u16; 128],
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn RtlGetVersion(info: *mut RtlOsVersionInfoW) -> i32;
        }
        unsafe {
            let mut info: RtlOsVersionInfoW = std::mem::zeroed();
            info.size = std::mem::size_of::<RtlOsVersionInfoW>() as u32;
            if RtlGetVersion(&mut info) == 0 {
                let family = if info.major >= 10 && info.build >= 22000 {
                    "Win11"
                } else if info.major >= 10 {
                    "Win10"
                } else {
                    "Win"
                };
                return format!("{family} ({})", info.build);
            }
        }
        "Win x64".into()
    }
    #[cfg(not(windows))]
    {
        std::env::consts::OS.to_string()
    }
}

/// Reads native Windows hardware specs (`cpu_model`, `gpu_names`, `total_ram_mb`, `motherboard`)
/// directly from Win32 Registry, `GlobalMemoryStatusEx`, and DXGI in <1ms (works from both
/// Session 0 Windows Service and Session 1 interactive desktop with zero WMI overhead).
pub fn query_hardware_specs() -> (String, Vec<String>, u64, String) {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        const HKEY_LOCAL_MACHINE: isize = -2147483646i32 as isize; // 0x80000002
        const RRF_RT_REG_SZ: u32 = 0x0000_0002;

        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }

        #[link(name = "advapi32")]
        extern "system" {
            fn RegGetValueW(
                hkey: isize,
                lp_sub_key: *const u16,
                lp_value: *const u16,
                dw_flags: u32,
                pdw_type: *mut u32,
                pv_data: *mut core::ffi::c_void,
                pcb_data: *mut u32,
            ) -> i32;
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }

        fn reg_read_sz(sub_key: &str, value_name: &str) -> String {
            let sk: Vec<u16> = sub_key.encode_utf16().chain(std::iter::once(0)).collect();
            let vn: Vec<u16> = value_name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut buf = [0u16; 256];
            let mut cb = (buf.len() * 2) as u32;
            let rc = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    sk.as_ptr(),
                    vn.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    &mut cb,
                )
            };
            if rc != 0 || cb < 2 {
                return String::new();
            }
            let len = (cb as usize / 2).min(buf.len());
            let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
            OsString::from_wide(&buf[..end])
                .to_string_lossy()
                .trim()
                .to_string()
        }

        let cpu_model = reg_read_sz(
            r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            "ProcessorNameString",
        );

        let mb_mfg = reg_read_sz(r"HARDWARE\DESCRIPTION\System\BIOS", "BaseBoardManufacturer");
        let mb_prod = reg_read_sz(r"HARDWARE\DESCRIPTION\System\BIOS", "BaseBoardProduct");
        let motherboard = match (mb_mfg.is_empty(), mb_prod.is_empty()) {
            (false, false) => {
                if mb_prod
                    .to_ascii_lowercase()
                    .contains(&mb_mfg.to_ascii_lowercase())
                {
                    mb_prod
                } else {
                    format!("{mb_mfg} {mb_prod}")
                }
            }
            (false, true) => mb_mfg,
            (true, false) => mb_prod,
            (true, true) => String::new(),
        };

        let total_ram_mb = unsafe {
            let mut ms: MemoryStatusEx = std::mem::zeroed();
            ms.dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
            if GlobalMemoryStatusEx(&mut ms) != 0 {
                ms.ull_total_phys / (1024 * 1024)
            } else {
                0
            }
        };

        let mut gpu_names: Vec<String> = Vec::new();
        unsafe {
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                let mut i = 0u32;
                while let Ok(adapter) = factory.EnumAdapters1(i) {
                    i += 1;
                    if let Ok(desc) = adapter.GetDesc1() {
                        let end = desc
                            .Description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.Description.len());
                        let name = String::from_utf16_lossy(&desc.Description[..end])
                            .trim()
                            .to_string();
                        if !name.is_empty()
                            && !name.eq_ignore_ascii_case("Microsoft Basic Render Driver")
                            && !gpu_names.iter().any(|g| g.eq_ignore_ascii_case(&name))
                        {
                            gpu_names.push(name);
                        }
                    }
                }
            }
        }

        (cpu_model, gpu_names, total_ram_mb, motherboard)
    }
    #[cfg(not(windows))]
    {
        (String::new(), Vec::new(), 0, String::new())
    }
}

/// Computes aspect-fill ("cover") source crop rectangle `(src_x, src_y, src_w, src_h)` so an image
/// of size `img_w x img_h` fills a screen of size `dst_w x dst_h` cleanly without distortion.
pub fn cover_crop_rect(img_w: usize, img_h: usize, dst_w: usize, dst_h: usize) -> (i32, i32, i32, i32) {
    if img_w == 0 || img_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, img_w as i32, img_h as i32);
    }
    let img_ar = img_w as f64 / img_h as f64;
    let dst_ar = dst_w as f64 / dst_h as f64;
    if img_ar > dst_ar {
        // Source is wider than screen: crop left/right equally.
        let crop_w = ((img_h as f64) * dst_ar).round().clamp(1.0, img_w as f64) as i32;
        let sx = ((img_w as i32) - crop_w) / 2;
        (sx, 0, crop_w, img_h as i32)
    } else {
        // Source is taller than screen: crop top/bottom equally.
        let crop_h = ((img_w as f64) / dst_ar).round().clamp(1.0, img_h as f64) as i32;
        let sy = ((img_h as i32) - crop_h) / 2;
        (0, sy, img_w as i32, crop_h)
    }
}

/// Active privacy screen shield guard. Automatically destroys the shield window
/// on drop so the host machine can never get stuck on a black screen.
pub struct PrivacyScreenGuard {
    #[cfg(windows)]
    hwnd: isize,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PrivacyScreenGuard {
    /// Enables the physical privacy screen shield. Fails safely (without leaving
    /// a visible shield) if Windows rejects `WDA_EXCLUDEFROMCAPTURE`.
    pub fn enable() -> Result<Self> {
        #[cfg(windows)]
        {
            win_privacy::spawn_shield()
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("privacy screen requires Windows 10 2004+")
        }
    }

    /// Resizes the active privacy shield after a desktop resolution change.
    pub fn refresh_bounds(&self) {
        #[cfg(windows)]
        {
            win_privacy::post_refresh(self.hwnd);
        }
    }
}

#[cfg(windows)]
impl Drop for PrivacyScreenGuard {
    fn drop(&mut self) {
        win_privacy::post_close(self.hwnd);
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }
}

#[cfg(windows)]
mod win_privacy {
    use super::PrivacyScreenGuard;
    use anyhow::{bail, Result};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::mpsc;
    use tracing::info;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    const LWA_ALPHA: u32 = 0x0000_0002;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const HWND_TOPMOST: isize = -1;
    const WM_PAINT: u32 = 0x000F;
    const WM_CLOSE: u32 = 0x0010;
    const WM_DESTROY: u32 = 0x0002;
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_DISPLAYCHANGE: u32 = 0x007E;
    const WM_APP_REFRESH: u32 = 0x8001;
    const TRANSPARENT: i32 = 1;
    const DT_CENTER: u32 = 0x0001;
    const DT_VCENTER: u32 = 0x0004;
    const DT_SINGLELINE: u32 = 0x0020;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const GWLP_USERDATA: i32 = -21;
    const HALFTONE: i32 = 4;
    const DIB_RGB_COLORS: u32 = 0;
    const SRCCOPY: u32 = 0x00CC_0020;
    const PS_SOLID: i32 = 0;

    #[repr(C)]
    struct BITMAPINFOHEADER {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    struct ShieldWallpaper {
        width: i32,
        height: i32,
        bgra: Vec<u8>,
    }

    fn find_custom_privacy_wallpaper() -> Option<std::path::PathBuf> {
        let mut cands: Vec<std::path::PathBuf> = vec![
            std::path::PathBuf::from(r"C:\ProgramData\UULite\privacy_wallpaper.img"),
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            cands.push(std::path::PathBuf::from(local).join("UULite").join("privacy_wallpaper.img"));
        }
        let mut user_hits: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(r"C:\Users") {
            for ent in entries.flatten() {
                let p = ent.path().join("AppData").join("Local").join("UULite").join("privacy_wallpaper.img");
                if let Ok(meta) = std::fs::metadata(&p) {
                    if meta.is_file() && meta.len() > 0 {
                        user_hits.push((meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH), p));
                    }
                }
            }
        }
        user_hits.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, p) in user_hits {
            if !cands.contains(&p) {
                cands.push(p);
            }
        }
        cands.into_iter().find(|p| p.is_file())
    }

    fn load_shield_wallpaper() -> Option<ShieldWallpaper> {
        let path = find_custom_privacy_wallpaper()?;
        let (rgb, w, h) = crate::wallpaper::decode_image_file_rgb(&path)?;
        if w == 0 || h == 0 || rgb.len() < w * h * 3 {
            return None;
        }
        let mut bgra = vec![0u8; w * h * 4];
        for i in 0..(w * h) {
            let s = i * 3;
            let d = i * 4;
            bgra[d] = rgb[s + 2];
            bgra[d + 1] = rgb[s + 1];
            bgra[d + 2] = rgb[s];
            bgra[d + 3] = 255;
        }
        info!("privacy_screen: loaded custom wallpaper {}x{} from {}", w, h, path.display());
        Some(ShieldWallpaper {
            width: w as i32,
            height: h as i32,
            bgra,
        })
    }

    #[repr(C)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MSG {
        hwnd: *mut c_void,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: POINT,
    }

    #[repr(C)]
    struct PAINTSTRUCT {
        hdc: *mut c_void,
        f_erase: i32,
        rc_paint: RECT,
        f_restore: i32,
        f_inc_update: i32,
        rgb_reserved: [u8; 32],
    }

    #[repr(C)]
    struct WNDCLASSEXW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateSolidBrush(color: u32) -> *mut c_void;
        fn CreatePen(style: i32, width: i32, color: u32) -> *mut c_void;
        fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
        fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
        fn SetStretchBltMode(hdc: *mut c_void, mode: i32) -> i32;
        fn RoundRect(
            hdc: *mut c_void,
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
            width: i32,
            height: i32,
        ) -> i32;
        fn StretchDIBits(
            hdc: *mut c_void,
            x_dest: i32,
            y_dest: i32,
            dest_width: i32,
            dest_height: i32,
            x_src: i32,
            y_src: i32,
            src_width: i32,
            src_height: i32,
            lp_bits: *const c_void,
            lpbmi: *const BITMAPINFOHEADER,
            i_usage: u32,
            rop: u32,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
        fn RegisterClassExW(lpwcx: *const WNDCLASSEXW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: *mut c_void,
            h_menu: *mut c_void,
            h_instance: *mut c_void,
            lp_param: *mut c_void,
        ) -> *mut c_void;
        fn SetLayeredWindowAttributes(hwnd: *mut c_void, cr_key: u32, b_alpha: u8, dw_flags: u32) -> i32;
        fn SetWindowDisplayAffinity(hwnd: *mut c_void, dw_affinity: u32) -> i32;
        fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
        fn UpdateWindow(hwnd: *mut c_void) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            hwnd_insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn GetClientRect(hwnd: *mut c_void, lp_rect: *mut RECT) -> i32;
        fn BeginPaint(hwnd: *mut c_void, lp_paint: *mut PAINTSTRUCT) -> *mut c_void;
        fn EndPaint(hwnd: *mut c_void, lp_paint: *const PAINTSTRUCT) -> i32;
        fn FillRect(hdc: *mut c_void, lprc: *const RECT, hbr: *mut c_void) -> i32;
        fn DrawTextW(
            hdc: *mut c_void,
            lpch_text: *const u16,
            cch_text: i32,
            lprc: *mut RECT,
            format: u32,
        ) -> i32;
        fn InvalidateRect(hwnd: *mut c_void, lp_rect: *const RECT, b_erase: i32) -> i32;
        fn GetMessageW(lp_msg: *mut MSG, hwnd: *mut c_void, min: u32, max: u32) -> i32;
        fn TranslateMessage(lp_msg: *const MSG) -> i32;
        fn DispatchMessageW(lp_msg: *const MSG) -> isize;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn PostQuitMessage(n_exit_code: i32);
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowLongPtrW(hwnd: *mut c_void, n_index: i32, dw_new_long: isize) -> isize;
        fn GetWindowLongPtrW(hwnd: *mut c_void, n_index: i32) -> isize;
    }

    unsafe fn virtual_bounds() -> (i32, i32, i32, i32) {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1920);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1080);
        (x, y, w, h)
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.is_null() {
                    let mut rc = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    GetClientRect(hwnd, &mut rc);
                    let w = (rc.right - rc.left).max(1);
                    let h = (rc.bottom - rc.top).max(1);
                    let wp_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ShieldWallpaper;
                    if !wp_ptr.is_null() {
                        let wp = &*wp_ptr;
                        let (sx, sy, sw, sh) = super::cover_crop_rect(
                            wp.width as usize,
                            wp.height as usize,
                            w as usize,
                            h as usize,
                        );
                        // For top-down DIB (`bi_height < 0`), `y_src` in StretchDIBits is measured
                        // from the bottom of the image, so convert top-down `sy` cleanly:
                        let dib_sy = (wp.height - sy - sh).max(0);
                        let bmi = BITMAPINFOHEADER {
                            bi_size: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            bi_width: wp.width,
                            bi_height: -wp.height,
                            bi_planes: 1,
                            bi_bit_count: 32,
                            bi_compression: 0,
                            bi_size_image: 0,
                            bi_x_pels_per_meter: 0,
                            bi_y_pels_per_meter: 0,
                            bi_clr_used: 0,
                            bi_clr_important: 0,
                        };
                        SetStretchBltMode(hdc, HALFTONE);
                        StretchDIBits(
                            hdc,
                            0,
                            0,
                            w,
                            h,
                            sx,
                            dib_sy,
                            sw,
                            sh,
                            wp.bgra.as_ptr() as *const c_void,
                            &bmi,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                        // Subtle bottom badge so the local user knows privacy mode is active.
                        let pill_w = 340i32.min(w - 40);
                        let pill_h = 34i32;
                        let mut pill_rc = RECT {
                            left: (w - pill_w) / 2,
                            top: h - pill_h - 36,
                            right: (w + pill_w) / 2,
                            bottom: h - 36,
                        };
                        let pill_br = CreateSolidBrush(0x0022_1811);
                        let pill_pen = CreatePen(PS_SOLID, 1, 0x0048_3A30);
                        let old_p = SelectObject(hdc, pill_pen);
                        let old_b = SelectObject(hdc, pill_br);
                        RoundRect(
                            hdc,
                            pill_rc.left,
                            pill_rc.top,
                            pill_rc.right,
                            pill_rc.bottom,
                            17,
                            17,
                        );
                        SelectObject(hdc, old_b);
                        SelectObject(hdc, old_p);
                        DeleteObject(pill_br);
                        DeleteObject(pill_pen);
                        SetBkMode(hdc, TRANSPARENT);
                        SetTextColor(hdc, 0x00F0_E6DC);
                        let text: Vec<u16> = "UU Lite 隐私保护已开启 · 远端会话中\0"
                            .encode_utf16()
                            .collect();
                        DrawTextW(
                            hdc,
                            text.as_ptr(),
                            (text.len() - 1) as i32,
                            &mut pill_rc,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                        );
                    } else {
                        let brush = CreateSolidBrush(0x0012_0E0B);
                        FillRect(hdc, &rc, brush);
                        DeleteObject(brush);
                        SetBkMode(hdc, TRANSPARENT);
                        SetTextColor(hdc, 0x008A_7D70);
                        let text: Vec<u16> = "UU Lite 隐私保护已开启 · 远端会话中\0"
                            .encode_utf16()
                            .collect();
                        DrawTextW(
                            hdc,
                            text.as_ptr(),
                            (text.len() - 1) as i32,
                            &mut rc,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                        );
                    }
                }
                EndPaint(hwnd, &ps);
                0
            }
            WM_DISPLAYCHANGE | WM_APP_REFRESH => {
                let (x, y, w, h) = virtual_bounds();
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST as *mut c_void,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, ptr::null(), 1);
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                let wp_ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut ShieldWallpaper;
                if !wp_ptr.is_null() {
                    drop(Box::from_raw(wp_ptr));
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn spawn_shield() -> Result<PrivacyScreenGuard> {
        let (tx, rx) = mpsc::channel::<Result<isize, String>>();
        let thread = std::thread::spawn(move || unsafe {
            let hdesk = OpenInputDesktop(0, 0, GENERIC_ALL);
            if !hdesk.is_null() {
                let _ = SetThreadDesktop(hdesk);
                CloseDesktop(hdesk);
            }
            let hinst = GetModuleHandleW(ptr::null());
            let class_name: Vec<u16> = "UULitePrivacyShieldWnd\0".encode_utf16().collect();
            let title: Vec<u16> = "UU Lite Privacy Shield\0".encode_utf16().collect();
            let wc = WNDCLASSEXW {
                cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfn_wnd_proc: Some(wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: ptr::null_mut(),
                h_cursor: ptr::null_mut(),
                hbr_background: ptr::null_mut(),
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
                h_icon_sm: ptr::null_mut(),
            };
            let _ = RegisterClassExW(&wc);

            let (x, y, w, h) = virtual_bounds();
            let ex = WS_EX_TOPMOST
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_LAYERED
                | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                w,
                h,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null_mut(),
            );
            if hwnd.is_null() {
                let _ = tx.send(Err("创建隐私屏窗口失败".into()));
                return;
            }
            let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            // Critical: Exclude the shield from DXGI/GDI capture BEFORE keeping it visible!
            if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
                DestroyWindow(hwnd);
                let _ = tx.send(Err(
                    "系统不支持 WDA_EXCLUDEFROMCAPTURE 防窥穿透（需 Windows 10 2004+）".into(),
                ));
                return;
            }
            if let Some(wp) = load_shield_wallpaper() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(Box::new(wp)) as isize);
            }
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            UpdateWindow(hwnd);
            info!("privacy_screen: active ({w}x{h} at {x},{y}, WDA_EXCLUDEFROMCAPTURE=1)");
            let _ = tx.send(Ok(hwnd as isize));

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            info!("privacy_screen: closed");
        });

        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(PrivacyScreenGuard {
                hwnd,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                bail!("{e}")
            }
            Err(_) => {
                let _ = thread.join();
                bail!("隐私屏初始化线程异常退出")
            }
        }
    }

    pub fn post_refresh(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as *mut c_void, WM_APP_REFRESH, 0, 0);
            }
        }
    }

    pub fn post_close(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as *mut c_void, WM_CLOSE, 0, 0);
            }
        }
    }
}

/// Topmost native Win32 floating capsule card displayed on the host desktop whenever
/// one or more remote clients are controlling or watching this machine.
///
/// Supports live updates (`update`) as multiple watchers join/leave or switch Control <-> Watch,
/// is marked `WDA_EXCLUDEFROMCAPTURE` so it never appears in the remote video stream, and lets
/// the local user clear watch annotations or terminate sessions without opening the main app.
pub struct HostControlBanner {
    #[cfg(windows)]
    hwnd: isize,
    #[cfg(windows)]
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(windows)]
    content: std::sync::Arc<std::sync::Mutex<win_banner::BannerContent>>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HostControlBanner {
    pub fn spawn(
        controller: Option<&str>,
        watchers: &[String],
        stop_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
        annotations: std::sync::Arc<crate::annotation::HostAnnotationOverlay>,
    ) -> Option<Self> {
        #[cfg(windows)]
        {
            win_banner::spawn_banner(controller, watchers, stop_flag, annotations)
        }
        #[cfg(not(windows))]
        {
            let _ = (controller, watchers, stop_flag, annotations);
            None
        }
    }

    /// Refresh the open controls when an annotation changes after the last watcher left.
    pub fn annotations_changed(&self) {
        #[cfg(windows)]
        if self.alive.load(std::sync::atomic::Ordering::Acquire)
            && self.content.lock().is_ok_and(|content| !content.has_watchers)
        {
            win_banner::post_refresh(self.hwnd);
        }
    }

    pub fn update(&self, controller: Option<&str>, watchers: &[String]) {
        #[cfg(windows)]
        {
            let next = win_banner::build_banner_content(controller, watchers);
            if let Ok(mut g) = self.content.lock() {
                *g = next;
            }
            if self.alive.load(std::sync::atomic::Ordering::Acquire) {
                win_banner::post_refresh(self.hwnd);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (controller, watchers);
        }
    }
}

#[cfg(windows)]
impl Drop for HostControlBanner {
    fn drop(&mut self) {
        if self.alive.load(std::sync::atomic::Ordering::Acquire) {
            win_banner::post_close(self.hwnd);
        }
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }
}

#[cfg(windows)]
mod win_banner {
    use super::HostControlBanner;
    use crate::annotation::{HostAnnotationOverlay, StrokeVisibility};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    const LWA_ALPHA: u32 = 0x0000_0002;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SM_CXSCREEN: i32 = 0;
    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_CLOSE: u32 = 0x0010;
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_MOUSEACTIVATE: u32 = 0x0021;
    const MA_NOACTIVATE: isize = 3;
    const WM_NCHITTEST: u32 = 0x0084;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const WM_TIMER: u32 = 0x0113;
    const WM_APP_REFRESH_TEXT: u32 = 0x8002;
    const TIMER_AUTO_COLLAPSE: usize = 1;
    const TIMER_CLEAR_BUTTON_EXPIRY: usize = 2;
    const AUTO_COLLAPSE_MS: u32 = 5500;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const TME_LEAVE: u32 = 0x0002;
    const HTCLIENT: isize = 1;
    const HTCAPTION: isize = 2;
    const GWLP_USERDATA: i32 = -21;
    const TRANSPARENT: i32 = 1;
    const DT_LEFT: u32 = 0x0000;
    const DT_CENTER: u32 = 0x0001;
    const DT_VCENTER: u32 = 0x0004;
    const DT_SINGLELINE: u32 = 0x0020;
    const DT_END_ELLIPSIS: u32 = 0x8000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const PS_SOLID: i32 = 0;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    const BANNER_W: i32 = 488;
    const BANNER_H: i32 = 58;
    const COLLAPSED_W: i32 = 108;
    const COLLAPSED_H: i32 = 24;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const IDC_ARROW: usize = 32512;
    const BTN_W: i32 = 76;
    const BTN_H: i32 = 30;
    const CLEAR_BTN_W: i32 = 80;
    const MINI_W: i32 = 26;
    const MINI_H: i32 = 28;
    const RIGHT_PAD: i32 = 10;
    const BTN_GAP: i32 = 6;

    #[repr(C)]
    struct MONITORINFO {
        cb_size: u32,
        rc_monitor: RECT,
        rc_work: RECT,
        dw_flags: u32,
    }

    #[repr(C)]
    struct TRACKMOUSEEVENT {
        cb_size: u32,
        dw_flags: u32,
        hwnd_track: *mut c_void,
        dw_hover_time: u32,
    }

    #[repr(C)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct POINT {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    struct MSG {
        hwnd: *mut c_void,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: POINT,
    }
    #[repr(C)]
    struct PAINTSTRUCT {
        hdc: *mut c_void,
        f_erase: i32,
        rc_paint: RECT,
        f_restore: i32,
        f_inc_update: i32,
        rgb_reserved: [u8; 32],
    }
    #[repr(C)]
    struct WNDCLASSEXW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: *mut c_void,
    }

    #[derive(Clone)]
    pub struct BannerContent {
        pub badge_w: Vec<u16>,
        pub title_w: Vec<u16>,
        pub sub_w: Vec<u16>,
        pub btn_w: Vec<u16>,
        pub has_watchers: bool,
        pub accent_color: u32,
        pub badge_bg: u32,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn build_banner_content(controller: Option<&str>, watchers: &[String]) -> BannerContent {
        let ctrl = controller
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let w_names: Vec<String> = watchers
            .iter()
            .map(|s| {
                let t = s.trim();
                if t.is_empty() {
                    "远端设备".to_string()
                } else {
                    t.to_string()
                }
            })
            .collect();
        let w_cnt = w_names.len();
        let total = w_cnt + usize::from(ctrl.is_some());

        // COLORREF is 0x00BBGGRR:
        // Blue #2563EB -> 0x00EB6325, Sky #3B82F6 -> 0x00F6823B
        // Emerald #059669 -> 0x00699605, Mint #10B981 -> 0x0081B910
        // Indigo #4F46E5 -> 0x00E5464F
        let (badge, title, sub, accent, badge_bg) = match (ctrl, w_cnt) {
            (Some(c), 0) => (
                "远控中".to_string(),
                format!("{c} 正在控制本机"),
                "点击右侧 ∧ 收起至顶边 · × 隐藏提示".to_string(),
                0x00F6_823B,
                0x00EB_6325,
            ),
            (Some(c), n) => (
                format!("共{total}人"),
                format!("{c} 控制中 · 另有 {n} 人观看"),
                format!("观看中：{}", w_names.join("、")),
                0x00F6_823B,
                0x00E5_464F,
            ),
            (None, 0) => (
                "已连接".to_string(),
                "远端会话连接中".to_string(),
                "点击右侧 ∧ 收起至顶边 · × 隐藏提示".to_string(),
                0x0081_B910,
                0x0069_9605,
            ),
            (None, 1) => (
                "观看中".to_string(),
                format!("{} 正在观看本机画面", w_names[0]),
                "仅查看画面 · 点击 ∧ 可收起至顶边".to_string(),
                0x0081_B910,
                0x0069_9605,
            ),
            (None, n) => (
                format!("{n}人观看"),
                format!("{n} 人正在同时观看本机"),
                format!("观看设备：{}", w_names.join("、")),
                0x0081_B910,
                0x0069_9605,
            ),
        };
        let btn = if total >= 2 { "全部断开" } else { "断开连接" };
        BannerContent {
            badge_w: to_wide(&badge),
            title_w: to_wide(&title),
            sub_w: to_wide(&sub),
            btn_w: to_wide(btn),
            has_watchers: w_cnt != 0,
            accent_color: accent,
            badge_bg,
        }
    }

    struct BannerState {
        content: Arc<Mutex<BannerContent>>,
        stop_flag: Arc<AtomicBool>,
        annotations: Arc<HostAnnotationOverlay>,
        alive: Arc<AtomicBool>,
        collapsed: bool,
        expanded_x: i32,
        expanded_y: i32,
        tracking_leave: bool,
        tab_hover: bool,
        tab_pressed: bool,
        btn_hover: bool,
        btn_pressed: bool,
        can_clear: bool,
        clear_hover: bool,
        clear_pressed: bool,
        collapse_hover: bool,
        collapse_pressed: bool,
        close_hover: bool,
        close_pressed: bool,
    }

    /// Re-check the state without polling when there are no marks or one will persist.
    unsafe fn sync_clear_button(hwnd: *mut c_void, st: &mut BannerState) {
        let watchers = st.content.lock().is_ok_and(|content| content.has_watchers);
        let visibility = if st.collapsed || watchers {
            StrokeVisibility::Empty
        } else {
            st.annotations.stroke_visibility()
        };
        st.can_clear = !st.collapsed && (watchers || visibility != StrokeVisibility::Empty);
        if !st.can_clear {
            st.clear_hover = false;
            st.clear_pressed = false;
        }
        let _ = KillTimer(hwnd, TIMER_CLEAR_BUTTON_EXPIRY);
        if let StrokeVisibility::FadingUntil(expires) = visibility {
            let remaining = expires.saturating_duration_since(std::time::Instant::now());
            let millis = (remaining.as_millis() + 1).clamp(10, i32::MAX as u128) as u32;
            let _ = SetTimer(hwnd, TIMER_CLEAR_BUTTON_EXPIRY, millis, ptr::null());
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    }
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dwattribute: u32,
            pvattribute: *const c_void,
            cbattribute: u32,
        ) -> i32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn CreateSolidBrush(color: u32) -> *mut c_void;
        fn CreatePen(style: i32, width: i32, color: u32) -> *mut c_void;
        fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
        fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
        fn RoundRect(
            hdc: *mut c_void,
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
            width: i32,
            height: i32,
        ) -> i32;
        fn Ellipse(
            hdc: *mut c_void,
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        ) -> i32;
        fn MoveToEx(hdc: *mut c_void, x: i32, y: i32, lppt: *mut POINT) -> i32;
        fn LineTo(hdc: *mut c_void, x: i32, y: i32) -> i32;
        fn CreateFontW(
            c_height: i32,
            c_width: i32,
            c_escapement: i32,
            c_orientation: i32,
            c_weight: i32,
            b_italic: u32,
            b_underline: u32,
            b_strike_out: u32,
            i_char_set: u32,
            i_out_precision: u32,
            i_clip_precision: u32,
            i_quality: u32,
            i_pitch_and_family: u32,
            psz_face_name: *const u16,
        ) -> *mut c_void;
    }
    #[link(name = "user32")]
    extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
        fn RegisterClassExW(lpwcx: *const WNDCLASSEXW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: *mut c_void,
            h_menu: *mut c_void,
            h_instance: *mut c_void,
            lp_param: *mut c_void,
        ) -> *mut c_void;
        fn SetLayeredWindowAttributes(hwnd: *mut c_void, cr_key: u32, b_alpha: u8, dw_flags: u32) -> i32;
        fn SetWindowDisplayAffinity(hwnd: *mut c_void, dw_affinity: u32) -> i32;
        fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
        fn UpdateWindow(hwnd: *mut c_void) -> i32;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn LoadCursorW(h_instance: *mut c_void, lp_cursor_name: *const u16) -> *mut c_void;
        fn MonitorFromWindow(hwnd: *mut c_void, dw_flags: u32) -> *mut c_void;
        fn GetMonitorInfoW(h_monitor: *mut c_void, lpmi: *mut MONITORINFO) -> i32;
        fn GetClientRect(hwnd: *mut c_void, lp_rect: *mut RECT) -> i32;
        fn GetWindowRect(hwnd: *mut c_void, lp_rect: *mut RECT) -> i32;
        fn GetCursorPos(lp_point: *mut POINT) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            hwnd_insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn SetTimer(
            hwnd: *mut c_void,
            n_id_event: usize,
            u_elapse: u32,
            lp_timer_func: *const c_void,
        ) -> usize;
        fn KillTimer(hwnd: *mut c_void, u_id_event: usize) -> i32;
        fn TrackMouseEvent(lp_event_track: *mut TRACKMOUSEEVENT) -> i32;
        fn ScreenToClient(hwnd: *mut c_void, lp_point: *mut POINT) -> i32;
        fn BeginPaint(hwnd: *mut c_void, lp_paint: *mut PAINTSTRUCT) -> *mut c_void;
        fn EndPaint(hwnd: *mut c_void, lp_paint: *const PAINTSTRUCT) -> i32;
        fn FillRect(hdc: *mut c_void, lprc: *const RECT, hbr: *mut c_void) -> i32;
        fn DrawTextW(
            hdc: *mut c_void,
            lpch_text: *const u16,
            cch_text: i32,
            lprc: *mut RECT,
            format: u32,
        ) -> i32;
        fn InvalidateRect(hwnd: *mut c_void, lp_rect: *const RECT, b_erase: i32) -> i32;
        fn GetMessageW(lp_msg: *mut MSG, hwnd: *mut c_void, min: u32, max: u32) -> i32;
        fn TranslateMessage(lp_msg: *const MSG) -> i32;
        fn DispatchMessageW(lp_msg: *const MSG) -> isize;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn PostQuitMessage(n_exit_code: i32);
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowLongPtrW(hwnd: *mut c_void, n_index: i32, dw_new_long: isize) -> isize;
        fn GetWindowLongPtrW(hwnd: *mut c_void, n_index: i32) -> isize;
    }

    #[inline]
    pub(super) fn close_btn_rect_dims(w: i32, h: i32) -> (i32, i32, i32, i32) {
        let cx1 = w - RIGHT_PAD;
        let cx0 = cx1 - MINI_W;
        let cy0 = (h - MINI_H) / 2;
        (cx0, cy0, cx1, cy0 + MINI_H)
    }

    #[inline]
    pub(super) fn collapse_btn_rect_dims(w: i32, h: i32) -> (i32, i32, i32, i32) {
        let rx1 = w - RIGHT_PAD - MINI_W - BTN_GAP;
        let rx0 = rx1 - MINI_W;
        let ry0 = (h - MINI_H) / 2;
        (rx0, ry0, rx1, ry0 + MINI_H)
    }

    #[inline]
    pub(super) fn disconnect_btn_rect_dims(w: i32, h: i32) -> (i32, i32, i32, i32) {
        let bx1 = w - RIGHT_PAD - (MINI_W + BTN_GAP) * 2;
        let bx0 = bx1 - BTN_W;
        let by0 = (h - BTN_H) / 2;
        (bx0, by0, bx1, by0 + BTN_H)
    }

    #[inline]
    pub(super) fn clear_btn_rect_dims(w: i32, h: i32) -> (i32, i32, i32, i32) {
        let (left, top, _, bottom) = disconnect_btn_rect_dims(w, h);
        let right = left - BTN_GAP;
        (right - CLEAR_BTN_W, top, right, bottom)
    }

    #[inline]
    pub(super) const fn banner_dimensions() -> (i32, i32, i32, i32) {
        (BANNER_W, BANNER_H, COLLAPSED_W, COLLAPSED_H)
    }

    #[inline]
    pub(super) fn clamp_collapsed_x(expanded_left: i32, mon_left: i32, mon_right: i32) -> i32 {
        let min_x = mon_left + 12;
        let max_x = (mon_right - COLLAPSED_W - 12).max(min_x);
        (expanded_left + (BANNER_W - COLLAPSED_W) / 2).clamp(min_x, max_x)
    }

    #[inline]
    pub(super) fn clamp_expanded_x(collapsed_left: i32, mon_left: i32, mon_right: i32) -> i32 {
        let min_x = mon_left + 12;
        let max_x = (mon_right - BANNER_W - 12).max(min_x);
        (collapsed_left - (BANNER_W - COLLAPSED_W) / 2).clamp(min_x, max_x)
    }

    #[inline]
    fn close_btn_rect(w: i32, h: i32) -> RECT {
        let (left, top, right, bottom) = close_btn_rect_dims(w, h);
        RECT { left, top, right, bottom }
    }

    #[inline]
    fn collapse_btn_rect(w: i32, h: i32) -> RECT {
        let (left, top, right, bottom) = collapse_btn_rect_dims(w, h);
        RECT { left, top, right, bottom }
    }

    #[inline]
    fn disconnect_btn_rect(w: i32, h: i32) -> RECT {
        let (left, top, right, bottom) = disconnect_btn_rect_dims(w, h);
        RECT { left, top, right, bottom }
    }

    #[inline]
    fn clear_btn_rect(w: i32, h: i32) -> RECT {
        let (left, top, right, bottom) = clear_btn_rect_dims(w, h);
        RECT { left, top, right, bottom }
    }

    unsafe fn current_monitor_bounds(hwnd: *mut c_void) -> (i32, i32, i32, i32) {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            let mut mi = MONITORINFO {
                cb_size: std::mem::size_of::<MONITORINFO>() as u32,
                rc_monitor: RECT { left: 0, top: 0, right: 0, bottom: 0 },
                rc_work: RECT { left: 0, top: 0, right: 0, bottom: 0 },
                dw_flags: 0,
            };
            if GetMonitorInfoW(hmon, &mut mi) != 0 && mi.rc_monitor.right > mi.rc_monitor.left {
                return (
                    mi.rc_monitor.left,
                    mi.rc_monitor.top,
                    mi.rc_monitor.right,
                    mi.rc_monitor.bottom,
                );
            }
        }
        let sw = GetSystemMetrics(SM_CXSCREEN).max(BANNER_W);
        (0, 0, sw, 1080)
    }

    unsafe fn draw_chevron(hdc: *mut c_void, cx: i32, cy: i32, up: bool, color: u32) {
        let pen = CreatePen(PS_SOLID, 2, color);
        let old_p = SelectObject(hdc, pen);
        let dy = if up { 2 } else { -2 };
        let _ = MoveToEx(hdc, cx - 4, cy + dy, ptr::null_mut());
        let _ = LineTo(hdc, cx, cy - dy);
        let _ = LineTo(hdc, cx + 4, cy + dy);
        SelectObject(hdc, old_p);
        DeleteObject(pen);
    }

    #[inline]
    fn in_rect(x: i32, y: i32, r: &RECT) -> bool {
        x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
    }

    #[inline]
    fn in_disconnect_btn(x: i32, y: i32, w: i32, h: i32) -> bool {
        in_rect(x, y, &disconnect_btn_rect(w, h))
    }

    #[inline]
    fn in_clear_btn(st: &BannerState, x: i32, y: i32, w: i32, h: i32) -> bool {
        st.can_clear && in_rect(x, y, &clear_btn_rect(w, h))
    }

    #[inline]
    fn in_collapse_btn(x: i32, y: i32, w: i32, h: i32) -> bool {
        in_rect(x, y, &collapse_btn_rect(w, h))
    }

    #[inline]
    fn in_close_btn(x: i32, y: i32, w: i32, h: i32) -> bool {
        in_rect(x, y, &close_btn_rect(w, h))
    }

    unsafe fn set_collapsed(hwnd: *mut c_void, st: &mut BannerState, collapse: bool) {
        if st.collapsed == collapse {
            return;
        }
        let (mon_l, mon_t, mon_r, mon_b) = current_monitor_bounds(hwnd);
        let mut wrc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(hwnd, &mut wrc);
        if collapse {
            st.expanded_x = wrc.left;
            st.expanded_y = wrc.top.clamp(mon_t + 8, (mon_b - BANNER_H - 12).max(mon_t + 8));
            st.collapsed = true;
            st.btn_hover = false;
            st.btn_pressed = false;
            st.clear_hover = false;
            st.clear_pressed = false;
            st.collapse_hover = false;
            st.collapse_pressed = false;
            st.close_hover = false;
            st.close_pressed = false;
            st.tab_hover = false;
            st.tab_pressed = false;
            let _ = KillTimer(hwnd, TIMER_AUTO_COLLAPSE);
            let clamped_x = clamp_collapsed_x(wrc.left, mon_l, mon_r);
            let _ = SetLayeredWindowAttributes(hwnd, 0, 192, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                ptr::null_mut(),
                clamped_x,
                mon_t + 2,
                COLLAPSED_W,
                COLLAPSED_H,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        } else {
            st.collapsed = false;
            st.tab_hover = false;
            st.tab_pressed = false;
            let ex = clamp_expanded_x(wrc.left, mon_l, mon_r);
            let ey = st
                .expanded_y
                .clamp(mon_t + 12, (mon_b - BANNER_H - 12).max(mon_t + 12));
            let _ = SetLayeredWindowAttributes(hwnd, 0, 244, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                ptr::null_mut(),
                ex,
                ey,
                BANNER_W,
                BANNER_H,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = SetTimer(hwnd, TIMER_AUTO_COLLAPSE, AUTO_COLLAPSE_MS, ptr::null());
        }
        sync_clear_button(hwnd, st);
        InvalidateRect(hwnd, ptr::null(), 0);
    }

    unsafe fn ensure_track_leave(hwnd: *mut c_void, st: &mut BannerState) {
        if !st.tracking_leave {
            let mut tme = TRACKMOUSEEVENT {
                cb_size: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dw_flags: TME_LEAVE,
                hwnd_track: hwnd,
                dw_hover_time: 0,
            };
            if TrackMouseEvent(&mut tme) != 0 {
                st.tracking_leave = true;
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_ERASEBKGND => 1,
            WM_MOUSEACTIVATE => MA_NOACTIVATE,
            WM_APP_REFRESH_TEXT => {
                let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                if let Some(st) = st_ptr.as_mut() {
                    sync_clear_button(hwnd, st);
                }
                InvalidateRect(hwnd, ptr::null(), 0);
                0
            }
            WM_TIMER => {
                if wparam == TIMER_AUTO_COLLAPSE {
                    let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                    if !st_ptr.is_null() && !(*st_ptr).collapsed {
                        let mut pt = POINT { x: 0, y: 0 };
                        let mut wrc = RECT {
                            left: 0,
                            top: 0,
                            right: 0,
                            bottom: 0,
                        };
                        let hovered = GetCursorPos(&mut pt) != 0
                            && GetWindowRect(hwnd, &mut wrc) != 0
                            && in_rect(pt.x, pt.y, &wrc);
                        if !hovered {
                            set_collapsed(hwnd, &mut *st_ptr, true);
                        }
                    }
                } else if wparam == TIMER_CLEAR_BUTTON_EXPIRY {
                    let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                    if let Some(st) = st_ptr.as_mut() {
                        sync_clear_button(hwnd, st);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                0
            }
            WM_NCHITTEST => {
                let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                if !st_ptr.is_null() && (*st_ptr).collapsed {
                    return HTCLIENT;
                }
                let sx = (lparam as i32) as i16 as i32;
                let sy = ((lparam >> 16) as i32) as i16 as i32;
                let mut pt = POINT { x: sx, y: sy };
                ScreenToClient(hwnd, &mut pt);
                let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                GetClientRect(hwnd, &mut rc);
                let cw = rc.right - rc.left;
                let ch = rc.bottom - rc.top;
                if in_disconnect_btn(pt.x, pt.y, cw, ch)
                    || st_ptr.as_ref().is_some_and(|st| in_clear_btn(st, pt.x, pt.y, cw, ch))
                    || in_collapse_btn(pt.x, pt.y, cw, ch)
                    || in_close_btn(pt.x, pt.y, cw, ch)
                {
                    HTCLIENT
                } else {
                    HTCAPTION
                }
            }
            WM_MOUSEMOVE => {
                let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                if !st_ptr.is_null() {
                    let st = &mut *st_ptr;
                    ensure_track_leave(hwnd, st);
                    if st.collapsed {
                        if !st.tab_hover {
                            st.tab_hover = true;
                            let _ = SetLayeredWindowAttributes(hwnd, 0, 242, LWA_ALPHA);
                            InvalidateRect(hwnd, ptr::null(), 0);
                        }
                        return 0;
                    }
                    let x = (lparam as i32) as i16 as i32;
                    let y = ((lparam >> 16) as i32) as i16 as i32;
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetClientRect(hwnd, &mut rc);
                    let cw = rc.right - rc.left;
                    let ch = rc.bottom - rc.top;
                    let hov = in_disconnect_btn(x, y, cw, ch);
                    let clear_hov = in_clear_btn(st, x, y, cw, ch);
                    let col_hov = in_collapse_btn(x, y, cw, ch);
                    let c_hov = in_close_btn(x, y, cw, ch);
                    if st.btn_hover != hov
                        || st.clear_hover != clear_hov
                        || st.collapse_hover != col_hov
                        || st.close_hover != c_hov
                    {
                        st.btn_hover = hov;
                        st.clear_hover = clear_hov;
                        st.collapse_hover = col_hov;
                        st.close_hover = c_hov;
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                0
            }
            WM_MOUSELEAVE => {
                let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                if !st_ptr.is_null() {
                    let st = &mut *st_ptr;
                    st.tracking_leave = false;
                    if st.collapsed {
                        if st.tab_hover || st.tab_pressed {
                            st.tab_hover = false;
                            st.tab_pressed = false;
                            let _ = SetLayeredWindowAttributes(hwnd, 0, 192, LWA_ALPHA);
                            InvalidateRect(hwnd, ptr::null(), 0);
                        }
                    } else if st.btn_hover
                        || st.btn_pressed
                        || st.clear_hover
                        || st.clear_pressed
                        || st.collapse_hover
                        || st.collapse_pressed
                        || st.close_hover
                        || st.close_pressed
                    {
                        st.btn_hover = false;
                        st.btn_pressed = false;
                        st.clear_hover = false;
                        st.clear_pressed = false;
                        st.collapse_hover = false;
                        st.collapse_pressed = false;
                        st.close_hover = false;
                        st.close_pressed = false;
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                0
            }
            WM_LBUTTONDOWN => {
                let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                if !st_ptr.is_null() {
                    let st = &mut *st_ptr;
                    if st.collapsed {
                        st.tab_pressed = true;
                        InvalidateRect(hwnd, ptr::null(), 0);
                        return 0;
                    }
                    let x = (lparam as i32) as i16 as i32;
                    let y = ((lparam >> 16) as i32) as i16 as i32;
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetClientRect(hwnd, &mut rc);
                    let cw = rc.right - rc.left;
                    let ch = rc.bottom - rc.top;
                    st.btn_pressed = in_disconnect_btn(x, y, cw, ch);
                    st.clear_pressed = in_clear_btn(st, x, y, cw, ch);
                    st.collapse_pressed = in_collapse_btn(x, y, cw, ch);
                    st.close_pressed = in_close_btn(x, y, cw, ch);
                    if st.btn_pressed || st.clear_pressed || st.collapse_pressed || st.close_pressed {
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                0
            }
            WM_LBUTTONUP => {
                let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                if !st_ptr.is_null() {
                    let st = &mut *st_ptr;
                    if st.collapsed {
                        let was_tab = st.tab_pressed;
                        st.tab_pressed = false;
                        if was_tab {
                            set_collapsed(hwnd, st, false);
                        } else {
                            InvalidateRect(hwnd, ptr::null(), 0);
                        }
                        return 0;
                    }
                    let x = (lparam as i32) as i16 as i32;
                    let y = ((lparam >> 16) as i32) as i16 as i32;
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetClientRect(hwnd, &mut rc);
                    let cw = rc.right - rc.left;
                    let ch = rc.bottom - rc.top;
                    let inside_disc = in_disconnect_btn(x, y, cw, ch);
                    let inside_clear = in_clear_btn(st, x, y, cw, ch);
                    let inside_col = in_collapse_btn(x, y, cw, ch);
                    let inside_close = in_close_btn(x, y, cw, ch);
                    let was_disc = st.btn_pressed;
                    let was_clear = st.clear_pressed;
                    let was_col = st.collapse_pressed;
                    let was_close = st.close_pressed;
                    st.btn_pressed = false;
                    st.clear_pressed = false;
                    st.collapse_pressed = false;
                    st.close_pressed = false;
                    if inside_clear && was_clear {
                        st.annotations.clear();
                        sync_clear_button(hwnd, st);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    } else if inside_col && was_col {
                        set_collapsed(hwnd, st, true);
                    } else if inside_close && was_close {
                        // Dismiss floating notification WITHOUT disconnecting the remote session.
                        DestroyWindow(hwnd);
                    } else if inside_disc && was_disc {
                        st.stop_flag.store(true, Ordering::Release);
                        DestroyWindow(hwnd);
                    } else {
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                0
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.is_null() {
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetClientRect(hwnd, &mut rc);
                    let w = rc.right - rc.left;
                    let h = rc.bottom - rc.top;

                    let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BannerState;
                    let collapsed = !st_ptr.is_null() && (*st_ptr).collapsed;
                    let tab_hover = !st_ptr.is_null() && (*st_ptr).tab_hover;
                    let hover = !st_ptr.is_null() && (*st_ptr).btn_hover;
                    let pressed = !st_ptr.is_null() && (*st_ptr).btn_pressed;
                    let can_clear = !st_ptr.is_null() && (*st_ptr).can_clear;
                    let clear_hover = !st_ptr.is_null() && (*st_ptr).clear_hover;
                    let clear_pressed = !st_ptr.is_null() && (*st_ptr).clear_pressed;
                    let col_hover = !st_ptr.is_null() && (*st_ptr).collapse_hover;
                    let col_pressed = !st_ptr.is_null() && (*st_ptr).collapse_pressed;
                    let close_hover = !st_ptr.is_null() && (*st_ptr).close_hover;
                    let close_pressed = !st_ptr.is_null() && (*st_ptr).close_pressed;
                    let snap = if !st_ptr.is_null() {
                        (*st_ptr).content.lock().ok().map(|g| g.clone())
                    } else {
                        None
                    }
                    .unwrap_or_else(|| build_banner_content(None, &[]));

                    let face = to_wide("Microsoft YaHei UI");
                    if collapsed {
                        // Sleek compact top-edge pull tab: `[● 远控中 ∨]`
                        let bg_col = if tab_hover { 0x003B_291E } else { 0x002A_170F };
                        let bg = CreateSolidBrush(bg_col);
                        FillRect(hdc, &rc, bg);
                        DeleteObject(bg);

                        let pen = CreatePen(PS_SOLID, 1, if tab_hover { 0x0069_5547 } else { 0x0055_4133 });
                        let fill_br = CreateSolidBrush(bg_col);
                        let old_pen = SelectObject(hdc, pen);
                        let old_br = SelectObject(hdc, fill_br);
                        RoundRect(hdc, 0, 0, w, h, 12, 12);
                        SelectObject(hdc, old_br);
                        SelectObject(hdc, old_pen);
                        DeleteObject(fill_br);
                        DeleteObject(pen);

                        // Glowing status dot on the left
                        let dot_br = CreateSolidBrush(snap.accent_color);
                        let dot_pen = CreatePen(PS_SOLID, 1, snap.accent_color);
                        let od_p = SelectObject(hdc, dot_pen);
                        let od_b = SelectObject(hdc, dot_br);
                        Ellipse(hdc, 10, (h - 7) / 2, 17, (h + 7) / 2);
                        SelectObject(hdc, od_b);
                        SelectObject(hdc, od_p);
                        DeleteObject(dot_br);
                        DeleteObject(dot_pen);

                        let f_tab = CreateFontW(-11, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
                        let prev_f = if !f_tab.is_null() {
                            SelectObject(hdc, f_tab)
                        } else {
                            ptr::null_mut()
                        };
                        SetBkMode(hdc, TRANSPARENT);
                        SetTextColor(hdc, 0x00FC_FAF8);
                        let mut lbl_rc = RECT {
                            left: 20,
                            top: 0,
                            right: w - 22,
                            bottom: h,
                        };
                        DrawTextW(
                            hdc,
                            snap.badge_w.as_ptr(),
                            snap.badge_w.len().saturating_sub(1) as i32,
                            &mut lbl_rc,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                        );
                        draw_chevron(
                            hdc,
                            w - 13,
                            h / 2,
                            false,
                            if tab_hover { 0x00FF_FFFF } else { 0x00C8_B6A8 },
                        );
                        if !prev_f.is_null() {
                            SelectObject(hdc, prev_f);
                        }
                        if !f_tab.is_null() {
                            DeleteObject(f_tab);
                        }
                        EndPaint(hwnd, &ps);
                        return 0;
                    }

                    // Deep slate glass surface (#0F172A -> 0x002A170F in COLORREF)
                    let bg = CreateSolidBrush(0x002A_170F);
                    FillRect(hdc, &rc, bg);
                    DeleteObject(bg);

                    // Subtle slate border (#334155 -> 0x00554133)
                    let pen = CreatePen(PS_SOLID, 1, 0x0055_4133);
                    let fill_br = CreateSolidBrush(0x002A_170F);
                    let old_pen = SelectObject(hdc, pen);
                    let old_br = SelectObject(hdc, fill_br);
                    RoundRect(hdc, 0, 0, w, h, 14, 14);
                    SelectObject(hdc, old_br);
                    SelectObject(hdc, old_pen);
                    DeleteObject(fill_br);
                    DeleteObject(pen);

                    // Left vertical glowing accent bar
                    let acc_rc = RECT {
                        left: 6,
                        top: 11,
                        right: 10,
                        bottom: h - 11,
                    };
                    let acc_br = CreateSolidBrush(snap.accent_color);
                    let acc_pen = CreatePen(PS_SOLID, 1, snap.accent_color);
                    let oa_p = SelectObject(hdc, acc_pen);
                    let oa_b = SelectObject(hdc, acc_br);
                    RoundRect(hdc, acc_rc.left, acc_rc.top, acc_rc.right, acc_rc.bottom, 4, 4);
                    SelectObject(hdc, oa_b);
                    SelectObject(hdc, oa_p);
                    DeleteObject(acc_br);
                    DeleteObject(acc_pen);

                    // Role pill badge on the left
                    let badge_rc = RECT {
                        left: 18,
                        top: (h - 24) / 2,
                        right: 78,
                        bottom: (h + 24) / 2,
                    };
                    let bdg_br = CreateSolidBrush(snap.badge_bg);
                    let bdg_pen = CreatePen(PS_SOLID, 1, snap.badge_bg);
                    let ob_p = SelectObject(hdc, bdg_pen);
                    let ob_b = SelectObject(hdc, bdg_br);
                    RoundRect(
                        hdc,
                        badge_rc.left,
                        badge_rc.top,
                        badge_rc.right,
                        badge_rc.bottom,
                        10,
                        10,
                    );
                    SelectObject(hdc, ob_b);
                    SelectObject(hdc, ob_p);
                    DeleteObject(bdg_br);
                    DeleteObject(bdg_pen);

                    // Red disconnect pill button
                    let mut btn_rc = disconnect_btn_rect(w, h);
                    let btn_col = if pressed {
                        0x001C_1CB9 // #B91C1C
                    } else if hover {
                        0x0044_44EF // #EF4444
                    } else {
                        0x0026_26DC // #DC2626
                    };
                    let btn_br = CreateSolidBrush(btn_col);
                    let btn_pen = CreatePen(PS_SOLID, 1, btn_col);
                    let op2 = SelectObject(hdc, btn_pen);
                    let ob2 = SelectObject(hdc, btn_br);
                    RoundRect(
                        hdc,
                        btn_rc.left,
                        btn_rc.top,
                        btn_rc.right,
                        btn_rc.bottom,
                        9,
                        9,
                    );
                    SelectObject(hdc, ob2);
                    SelectObject(hdc, op2);
                    DeleteObject(btn_br);
                    DeleteObject(btn_pen);

                    let mut clear_rc = clear_btn_rect(w, h);
                    if can_clear {
                        let clear_color = if clear_pressed {
                            0x0069_5547
                        } else if clear_hover {
                            0x0055_4133
                        } else {
                            0x003B_291E
                        };
                        let br = CreateSolidBrush(clear_color);
                        let pen = CreatePen(PS_SOLID, 1, 0x0055_4133);
                        let old_br = SelectObject(hdc, br);
                        let old_pen = SelectObject(hdc, pen);
                        RoundRect(hdc, clear_rc.left, clear_rc.top, clear_rc.right, clear_rc.bottom, 9, 9);
                        SelectObject(hdc, old_br);
                        SelectObject(hdc, old_pen);
                        DeleteObject(br);
                        DeleteObject(pen);
                    }
                    let text_right = if can_clear { clear_rc.left } else { btn_rc.left } - 10;

                    // Fonts
                    let f_title = CreateFontW(-13, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
                    let f_sub = CreateFontW(-11, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
                    let f_badge = CreateFontW(-11, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());

                    SetBkMode(hdc, TRANSPARENT);

                    // Draw badge label
                    let prev_f = if !f_badge.is_null() {
                        SelectObject(hdc, f_badge)
                    } else {
                        ptr::null_mut()
                    };
                    SetTextColor(hdc, 0x00FF_FFFF);
                    let mut b_txt_rc = badge_rc;
                    DrawTextW(
                        hdc,
                        snap.badge_w.as_ptr(),
                        snap.badge_w.len().saturating_sub(1) as i32,
                        &mut b_txt_rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );

                    // Draw line 1: headline
                    if !f_title.is_null() {
                        SelectObject(hdc, f_title);
                    }
                    SetTextColor(hdc, 0x00FC_FAF8);
                    let mut title_rc = RECT {
                        left: 88,
                        top: 9,
                        right: text_right,
                        bottom: 30,
                    };
                    DrawTextW(
                        hdc,
                        snap.title_w.as_ptr(),
                        snap.title_w.len().saturating_sub(1) as i32,
                        &mut title_rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );

                    // Draw line 2: device names / mode detail
                    if !f_sub.is_null() {
                        SelectObject(hdc, f_sub);
                    }
                    SetTextColor(hdc, 0x00B8_A394); // #94A3B8
                    let mut sub_rc = RECT {
                        left: 88,
                        top: 30,
                        right: text_right,
                        bottom: 49,
                    };
                    DrawTextW(
                        hdc,
                        snap.sub_w.as_ptr(),
                        snap.sub_w.len().saturating_sub(1) as i32,
                        &mut sub_rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );

                    // Draw disconnect button text
                    if !f_badge.is_null() {
                        SelectObject(hdc, f_badge);
                    }
                    SetTextColor(hdc, 0x00FF_FFFF);
                    DrawTextW(
                        hdc,
                        snap.btn_w.as_ptr(),
                        snap.btn_w.len().saturating_sub(1) as i32,
                        &mut btn_rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );

                    if can_clear {
                        let clear_w = to_wide("清除标注");
                        DrawTextW(
                            hdc,
                            clear_w.as_ptr(),
                            clear_w.len().saturating_sub(1) as i32,
                            &mut clear_rc,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                        );
                    }

                    // Collapse button ("∧") — tucks banner into sleek top-edge pull tab
                    let col_rc = collapse_btn_rect(w, h);
                    let col_bg = if col_pressed {
                        0x0069_5547
                    } else if col_hover {
                        0x0055_4133
                    } else {
                        0x003B_291E
                    };
                    let col_br = CreateSolidBrush(col_bg);
                    let col_pen = CreatePen(PS_SOLID, 1, 0x0055_4133);
                    let ocol_p = SelectObject(hdc, col_pen);
                    let ocol_b = SelectObject(hdc, col_br);
                    RoundRect(hdc, col_rc.left, col_rc.top, col_rc.right, col_rc.bottom, 8, 8);
                    SelectObject(hdc, ocol_b);
                    SelectObject(hdc, ocol_p);
                    DeleteObject(col_br);
                    DeleteObject(col_pen);

                    draw_chevron(
                        hdc,
                        (col_rc.left + col_rc.right) / 2,
                        (col_rc.top + col_rc.bottom) / 2,
                        true,
                        if col_hover { 0x00FF_FFFF } else { 0x00E1_D5CB },
                    );

                    // Subtle slate close/hide button ("×") right next to collapse button
                    let mut cls_rc = close_btn_rect(w, h);
                    let cls_bg = if close_pressed {
                        0x0069_5547 // #475569
                    } else if close_hover {
                        0x0055_4133 // #334155
                    } else {
                        0x003B_291E // #1E293B
                    };
                    let cls_br = CreateSolidBrush(cls_bg);
                    let cls_pen = CreatePen(PS_SOLID, 1, 0x0055_4133);
                    let oc_p = SelectObject(hdc, cls_pen);
                    let oc_b = SelectObject(hdc, cls_br);
                    RoundRect(
                        hdc,
                        cls_rc.left,
                        cls_rc.top,
                        cls_rc.right,
                        cls_rc.bottom,
                        8,
                        8,
                    );
                    SelectObject(hdc, oc_b);
                    SelectObject(hdc, oc_p);
                    DeleteObject(cls_br);
                    DeleteObject(cls_pen);

                    if !f_title.is_null() {
                        SelectObject(hdc, f_title);
                    }
                    SetTextColor(hdc, if close_hover { 0x00FF_FFFF } else { 0x00E1_D5CB });
                    let close_x_w = to_wide("×");
                    DrawTextW(
                        hdc,
                        close_x_w.as_ptr(),
                        close_x_w.len().saturating_sub(1) as i32,
                        &mut cls_rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );

                    if !prev_f.is_null() {
                        SelectObject(hdc, prev_f);
                    }
                    if !f_title.is_null() {
                        DeleteObject(f_title);
                    }
                    if !f_sub.is_null() {
                        DeleteObject(f_sub);
                    }
                    if !f_badge.is_null() {
                        DeleteObject(f_badge);
                    }
                }
                EndPaint(hwnd, &ps);
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                let _ = KillTimer(hwnd, TIMER_AUTO_COLLAPSE);
                let _ = KillTimer(hwnd, TIMER_CLEAR_BUTTON_EXPIRY);
                let st_ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut BannerState;
                if !st_ptr.is_null() {
                    let st = Box::from_raw(st_ptr);
                    st.alive.store(false, Ordering::Release);
                    drop(st);
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn spawn_banner(
        controller: Option<&str>,
        watchers: &[String],
        stop_flag: Arc<AtomicBool>,
        annotations: Arc<HostAnnotationOverlay>,
    ) -> Option<HostControlBanner> {
        let content = Arc::new(Mutex::new(build_banner_content(controller, watchers)));
        let content_bg = content.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_bg = alive.clone();
        let (tx, rx) = mpsc::channel::<isize>();

        let thread = std::thread::spawn(move || unsafe {
            let desk = OpenInputDesktop(0, 0, GENERIC_ALL);
            if !desk.is_null() {
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
            }
            let hinst = GetModuleHandleW(ptr::null());
            let class_name = to_wide("UULiteHostBannerWndV2");
            let title = to_wide("UU Lite 远程连接状态");
            let wc = WNDCLASSEXW {
                cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfn_wnd_proc: Some(wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: ptr::null_mut(),
                h_cursor: LoadCursorW(ptr::null_mut(), IDC_ARROW as *const u16),
                hbr_background: ptr::null_mut(),
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
                h_icon_sm: ptr::null_mut(),
            };
            let _ = RegisterClassExW(&wc);

            let sw = GetSystemMetrics(SM_CXSCREEN).max(BANNER_W);
            let x = (sw - BANNER_W) / 2;
            let y = 14;
            let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                BANNER_W,
                BANNER_H,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null_mut(),
            );
            if hwnd.is_null() {
                alive_bg.store(false, Ordering::Release);
                let _ = tx.send(0);
                return;
            }
            let st = Box::new(BannerState {
                content: content_bg,
                stop_flag,
                annotations,
                alive: alive_bg,
                collapsed: false,
                expanded_x: x,
                expanded_y: y,
                tracking_leave: false,
                tab_hover: false,
                tab_pressed: false,
                btn_hover: false,
                btn_pressed: false,
                can_clear: false,
                clear_hover: false,
                clear_pressed: false,
                collapse_hover: false,
                collapse_pressed: false,
                close_hover: false,
                close_pressed: false,
            });
            let st = Box::into_raw(st);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, st as isize);
            sync_clear_button(hwnd, &mut *st);
            let _ = SetLayeredWindowAttributes(hwnd, 0, 244, LWA_ALPHA);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&pref as *const u32) as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            UpdateWindow(hwnd);
            let _ = SetTimer(hwnd, TIMER_AUTO_COLLAPSE, AUTO_COLLAPSE_MS, ptr::null());
            let _ = tx.send(hwnd as isize);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        match rx.recv() {
            Ok(hwnd) if hwnd != 0 => Some(HostControlBanner {
                hwnd,
                alive,
                content,
                thread: Some(thread),
            }),
            _ => {
                alive.store(false, Ordering::Release);
                let _ = thread.join();
                None
            }
        }
    }

    pub fn post_refresh(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as *mut c_void, WM_APP_REFRESH_TEXT, 0, 0);
            }
        }
    }

    pub fn post_close(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as *mut c_void, WM_CLOSE, 0, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::cover_crop_rect;

    #[test]
    fn test_cover_crop_rect_aspect_fill() {
        // 16:9 image on 16:9 screen -> no crop
        assert_eq!(cover_crop_rect(1920, 1080, 2560, 1440), (0, 0, 1920, 1080));
        // Ultrawide 21:9 (2520x1080) on 16:9 (1920x1080) -> crops sides symmetrically
        assert_eq!(cover_crop_rect(2520, 1080, 1920, 1080), (300, 0, 1920, 1080));
        // Square 1000x1000 on 16:9 (1600x900) -> crops top & bottom symmetrically
        assert_eq!(cover_crop_rect(1000, 1000, 1600, 900), (0, 218, 1000, 563));
    }

    #[cfg(windows)]
    #[test]
    fn test_host_banner_tracks_watcher_presence() {
        use super::win_banner::build_banner_content;
        assert!(!build_banner_content(None, &[]).has_watchers);
        assert!(!build_banner_content(Some("Controller"), &[]).has_watchers);
        let watchers = ["Viewer".to_string()];
        assert!(build_banner_content(None, &watchers).has_watchers);
        assert!(build_banner_content(Some("Controller"), &watchers).has_watchers);
    }

    #[cfg(windows)]
    #[test]
    fn test_host_banner_button_layout_and_collapse_bounds() {
        use super::win_banner::{
            banner_dimensions, clamp_collapsed_x, clamp_expanded_x, clear_btn_rect_dims,
            close_btn_rect_dims, collapse_btn_rect_dims, disconnect_btn_rect_dims,
        };
        let (bw, bh, cw, ch) = banner_dimensions();
        assert!(cw < bw && ch < bh);
        let a = clear_btn_rect_dims(bw, bh);
        let d = disconnect_btn_rect_dims(bw, bh);
        let c = collapse_btn_rect_dims(bw, bh);
        let x = close_btn_rect_dims(bw, bh);

        // Strictly ordered left-to-right with positive gaps and inside bounds
        assert!(a.0 > 88 && a.2 < d.0 && d.2 < c.0 && c.2 < x.0 && x.2 < bw);
        for r in [a, d, c, x] {
            assert!(r.1 >= 0 && r.3 <= bh && r.0 < r.2 && r.1 < r.3);
        }

        // Collapse -> expand round-trip stays centered on both primary and left negative-X monitors
        let cx = clamp_collapsed_x((1920 - bw) / 2, 0, 1920);
        assert_eq!(cx, (1920 - cw) / 2);
        assert_eq!(clamp_expanded_x(cx, 0, 1920), (1920 - bw) / 2);

        let left_cx = clamp_collapsed_x(-1920 + (1920 - bw) / 2, -1920, 0);
        assert_eq!(left_cx, -1920 + (1920 - cw) / 2);
        assert_eq!(clamp_expanded_x(left_cx, -1920, 0), -1920 + (1920 - bw) / 2);
    }
}
