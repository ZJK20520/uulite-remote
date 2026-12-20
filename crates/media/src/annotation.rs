//! Click-through transparent topmost Win32 overlay for watch-mode pen annotations on the host screen.
//!
//! Renders smooth antialiased premultiplied-alpha strokes onto a `WS_EX_LAYERED | WS_EX_TRANSPARENT`
//! window spanning the active monitor so the local user can see remote watchers' highlights without
//! any mouse/keyboard click interception. Auto-hides at 0% CPU when no strokes are active.

use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
struct Stroke {
    points: Vec<(f32, f32)>,
    color: u32,
    width: f32,
    created: Instant,
    fade_ms: u32,
}

#[derive(Default)]
struct SharedState {
    rect: (i32, i32, u32, u32),
    strokes: Vec<Stroke>,
    dirty: bool,
    stop: bool,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StrokeVisibility {
    Empty,
    FadingUntil(Instant),
    Persistent,
}

#[cfg(any(windows, test))]
impl SharedState {
    fn stroke_visibility(&self, now: Instant) -> StrokeVisibility {
        let mut last_expiration = now;
        for stroke in &self.strokes {
            if stroke.fade_ms == 0 {
                return StrokeVisibility::Persistent;
            }
            let expiration = stroke.created + std::time::Duration::from_millis(stroke.fade_ms.into());
            last_expiration = last_expiration.max(expiration);
        }
        if last_expiration == now {
            StrokeVisibility::Empty
        } else {
            StrokeVisibility::FadingUntil(last_expiration)
        }
    }
}

pub struct HostAnnotationOverlay {
    state: Arc<Mutex<SharedState>>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HostAnnotationOverlay {
    pub fn new(initial_rect: (i32, i32, u32, u32)) -> Self {
        let state = Arc::new(Mutex::new(SharedState {
            rect: initial_rect,
            strokes: Vec::new(),
            dirty: false,
            stop: false,
        }));
        #[cfg(windows)]
        let thread = {
            let st = state.clone();
            Some(std::thread::spawn(move || win_ann::run_overlay_loop(st)))
        };
        Self {
            state,
            #[cfg(windows)]
            thread,
        }
    }

    pub fn set_monitor_rect(&self, rect: (i32, i32, u32, u32)) {
        if let Ok(mut g) = self.state.lock() {
            if g.rect != rect {
                g.rect = rect;
                g.dirty = true;
            }
        }
    }

    pub fn push_stroke(&self, points: Vec<(f32, f32)>, color: u32, width: u8, fade_ms: u32) {
        if points.is_empty() {
            return;
        }
        if let Ok(mut g) = self.state.lock() {
            let clamped: Vec<(f32, f32)> = points
                .into_iter()
                .take(512)
                .filter(|(x, y)| x.is_finite() && y.is_finite())
                .map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
                .collect();
            if clamped.is_empty() {
                return;
            }
            if g.strokes.len() >= 120 {
                g.strokes.remove(0);
            }
            g.strokes.push(Stroke {
                points: clamped,
                color,
                width: (width.clamp(1, 24) as f32),
                created: Instant::now(),
                fade_ms,
            });
            g.dirty = true;
        }
    }

    #[cfg(windows)]
    pub(crate) fn stroke_visibility(&self) -> StrokeVisibility {
        self.state
            .lock()
            .map_or(StrokeVisibility::Empty, |state| state.stroke_visibility(Instant::now()))
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.state.lock() {
            if !g.strokes.is_empty() {
                g.strokes.clear();
                g.dirty = true;
            }
        }
    }
}

impl Drop for HostAnnotationOverlay {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.lock() {
            g.stop = true;
        }
        #[cfg(windows)]
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }
}

/// Computes remaining alpha multiplier (`0.0..=1.0`) for a stroke with optional fade-out.
#[cfg(any(windows, test))]
fn stroke_alpha_factor(elapsed_ms: u64, fade_ms: u32) -> f32 {
    if fade_ms == 0 {
        return 1.0;
    }
    let total = fade_ms as u64;
    if elapsed_ms >= total {
        return 0.0;
    }
    let fade_tail = (total / 3).clamp(400, 1500).min(total);
    let hold = total.saturating_sub(fade_tail);
    if elapsed_ms <= hold {
        1.0
    } else {
        1.0 - ((elapsed_ms - hold) as f32 / fade_tail.max(1) as f32)
    }
}

/// Antialiased premultiplied-alpha capsule rasterizer onto a `w * h` BGRA32 buffer.
#[cfg(any(windows, test))]
fn draw_segment_aa(
    buf: &mut [u32],
    w: i32,
    h: i32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    argb: u32,
    alpha_scale: f32,
) {
    let base_a = (((argb >> 24) & 0xFF) as f32 / 255.0) * alpha_scale.clamp(0.0, 1.0);
    if base_a <= 0.004 || w <= 0 || h <= 0 {
        return;
    }
    let sr = ((argb >> 16) & 0xFF) as f32;
    let sg = ((argb >> 8) & 0xFF) as f32;
    let sb = (argb & 0xFF) as f32;

    let pad = radius + 1.5;
    let min_x = (x0.min(x1) - pad).floor().max(0.0) as i32;
    let max_x = (x0.max(x1) + pad).ceil().min((w - 1) as f32) as i32;
    let min_y = (y0.min(y1) - pad).floor().max(0.0) as i32;
    let max_y = (y0.max(y1) + pad).ceil().min((h - 1) as f32) as i32;
    if min_x > max_x || min_y > max_y {
        return;
    }

    let vx = x1 - x0;
    let vy = y1 - y0;
    let len_sq = vx * vx + vy * vy;
    let inv_len_sq = if len_sq > 1e-4 { 1.0 / len_sq } else { 0.0 };

    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        let row_off = (py * w) as usize;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let t = if inv_len_sq > 0.0 {
                ((fx - x0) * vx + (fy - y0) * vy) * inv_len_sq
            } else {
                0.0
            }
            .clamp(0.0, 1.0);
            let dx = fx - (x0 + vx * t);
            let dy = fy - (y0 + vy * t);
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.75 - dist).clamp(0.0, 1.5) / 1.5;
            if cov <= 0.0 {
                continue;
            }
            let sa = base_a * cov;
            let idx = row_off + px as usize;
            let dst = buf[idx];
            let da = ((dst >> 24) & 0xFF) as f32 / 255.0;
            let dr = ((dst >> 16) & 0xFF) as f32;
            let dg = ((dst >> 8) & 0xFF) as f32;
            let db = (dst & 0xFF) as f32;
            let inv_sa = 1.0 - sa;
            let oa = (sa + da * inv_sa).clamp(0.0, 1.0);
            let or = (sr * sa + dr * inv_sa).clamp(0.0, 255.0) as u32;
            let og = (sg * sa + dg * inv_sa).clamp(0.0, 255.0) as u32;
            let ob = (sb * sa + db * inv_sa).clamp(0.0, 255.0) as u32;
            let oa_u8 = (oa * 255.0).round().clamp(0.0, 255.0) as u32;
            buf[idx] = (oa_u8 << 24) | (or << 16) | (og << 8) | ob;
        }
    }
}

#[cfg(windows)]
mod win_ann {
    use super::{draw_segment_aa, stroke_alpha_factor, SharedState, Stroke};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const ULW_ALPHA: u32 = 0x0000_0002;
    const AC_SRC_OVER: u8 = 0x00;
    const AC_SRC_ALPHA: u8 = 0x01;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;
    const PM_REMOVE: u32 = 0x0001;
    const GENERIC_ALL: u32 = 0x1000_0000;

    #[repr(C)]
    struct POINT {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    struct SIZE {
        cx: i32,
        cy: i32,
    }
    #[repr(C)]
    struct BLENDFUNCTION {
        blend_op: u8,
        blend_flags: u8,
        source_constant_alpha: u8,
        alpha_format: u8,
    }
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
    #[repr(C)]
    struct BITMAPINFO {
        bmi_header: BITMAPINFOHEADER,
        bmi_colors: [u32; 1],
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
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn CreateDIBSection(
            hdc: *mut c_void,
            pbmi: *const BITMAPINFO,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: *mut c_void,
            offset: u32,
        ) -> *mut c_void;
    }
    #[link(name = "user32")]
    extern "system" {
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
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize;
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
        fn UpdateLayeredWindow(
            hwnd: *mut c_void,
            hdc_dst: *mut c_void,
            ppt_dst: *const POINT,
            psize: *const SIZE,
            hdc_src: *mut c_void,
            ppt_src: *const POINT,
            cr_key: u32,
            pblend: *const BLENDFUNCTION,
            dw_flags: u32,
        ) -> i32;
        fn PeekMessageW(
            lp_msg: *mut MSG,
            hwnd: *mut c_void,
            min: u32,
            max: u32,
            remove: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const MSG) -> i32;
        fn DispatchMessageW(lp_msg: *const MSG) -> isize;
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wp: usize,
        lp: isize,
    ) -> isize {
        DefWindowProcW(hwnd, msg, wp, lp)
    }

    pub(super) fn run_overlay_loop(state: Arc<Mutex<SharedState>>) {
        unsafe {
            let hdesk = OpenInputDesktop(0, 0, GENERIC_ALL);
            if !hdesk.is_null() {
                let _ = SetThreadDesktop(hdesk);
                CloseDesktop(hdesk);
            }
            let hinst = GetModuleHandleW(ptr::null());
            let class_name: Vec<u16> = "UULiteWatchAnnOverlay\0".encode_utf16().collect();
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

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                ptr::null(),
                WS_POPUP,
                0,
                0,
                64,
                64,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null_mut(),
            );
            if hwnd.is_null() {
                return;
            }

            let mut mem_dc: *mut c_void = ptr::null_mut();
            let mut dib: *mut c_void = ptr::null_mut();
            let mut old_obj: *mut c_void = ptr::null_mut();
            let mut bits: *mut u32 = ptr::null_mut();
            let mut cur_w: i32 = 0;
            let mut cur_h: i32 = 0;
            let mut shown = false;

            let mut msg: MSG = std::mem::zeroed();
            loop {
                while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let (stop, rect, snapshot, should_paint, has_fading) = {
                    let Ok(mut g) = state.lock() else { break };
                    if g.stop {
                        (true, g.rect, Vec::new(), false, false)
                    } else {
                        let now = Instant::now();
                        let before = g.strokes.len();
                        g.strokes.retain(|s| {
                            s.fade_ms == 0
                                || now.duration_since(s.created).as_millis() < s.fade_ms as u128
                        });
                        if g.strokes.len() != before {
                            g.dirty = true;
                        }
                        let fading = g.strokes.iter().any(|s| s.fade_ms > 0);
                        let paint = g.dirty || (fading && !g.strokes.is_empty());
                        g.dirty = false;
                        let snap: Vec<Stroke> = if paint { g.strokes.clone() } else { Vec::new() };
                        (false, g.rect, snap, paint, fading)
                    }
                };
                if stop {
                    break;
                }
                if should_paint {
                    if snapshot.is_empty() {
                        if shown {
                            ShowWindow(hwnd, SW_HIDE);
                            shown = false;
                        }
                    } else {
                        let (mx, my, mw_u, mh_u) = rect;
                        let mw = (mw_u.clamp(64, 7680)) as i32;
                        let mh = (mh_u.clamp(64, 4320)) as i32;
                        if mw != cur_w || mh != cur_h || bits.is_null() {
                            if !mem_dc.is_null() {
                                if !old_obj.is_null() {
                                    SelectObject(mem_dc, old_obj);
                                    old_obj = ptr::null_mut();
                                }
                                if !dib.is_null() {
                                    DeleteObject(dib);
                                }
                                DeleteDC(mem_dc);
                            }
                            let sdc = GetDC(ptr::null_mut());
                            mem_dc = CreateCompatibleDC(sdc);
                            let bmi = BITMAPINFO {
                                bmi_header: BITMAPINFOHEADER {
                                    bi_size: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                                    bi_width: mw,
                                    bi_height: -mh,
                                    bi_planes: 1,
                                    bi_bit_count: 32,
                                    bi_compression: BI_RGB,
                                    bi_size_image: 0,
                                    bi_x_pels_per_meter: 0,
                                    bi_y_pels_per_meter: 0,
                                    bi_clr_used: 0,
                                    bi_clr_important: 0,
                                },
                                bmi_colors: [0],
                            };
                            let mut raw_bits: *mut c_void = ptr::null_mut();
                            dib = CreateDIBSection(
                                sdc,
                                &bmi,
                                DIB_RGB_COLORS,
                                &mut raw_bits,
                                ptr::null_mut(),
                                0,
                            );
                            ReleaseDC(ptr::null_mut(), sdc);
                            if !mem_dc.is_null() && !dib.is_null() && !raw_bits.is_null() {
                                old_obj = SelectObject(mem_dc, dib);
                                bits = raw_bits as *mut u32;
                                cur_w = mw;
                                cur_h = mh;
                            }
                        }
                        if !bits.is_null() && cur_w == mw && cur_h == mh {
                            let slice =
                                std::slice::from_raw_parts_mut(bits, (mw * mh) as usize);
                            slice.fill(0);
                            let now = Instant::now();
                            let scale = (mw.min(mh) as f32 / 1080.0).clamp(0.75, 2.5);
                            for s in &snapshot {
                                let el_ms = now.duration_since(s.created).as_millis() as u64;
                                let alpha = stroke_alpha_factor(el_ms, s.fade_ms);
                                if alpha <= 0.005 {
                                    continue;
                                }
                                let rad = (s.width * 0.5 * scale).max(1.5);
                                if s.points.len() == 1 {
                                    let x = s.points[0].0 * mw as f32;
                                    let y = s.points[0].1 * mh as f32;
                                    draw_segment_aa(slice, mw, mh, x, y, x, y, rad, s.color, alpha);
                                } else {
                                    for win in s.points.windows(2) {
                                        let x0 = win[0].0 * mw as f32;
                                        let y0 = win[0].1 * mh as f32;
                                        let x1 = win[1].0 * mw as f32;
                                        let y1 = win[1].1 * mh as f32;
                                        draw_segment_aa(
                                            slice, mw, mh, x0, y0, x1, y1, rad, s.color, alpha,
                                        );
                                    }
                                }
                            }
                            if !shown {
                                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                                shown = true;
                            }
                            let sdc = GetDC(ptr::null_mut());
                            let dst_pt = POINT { x: mx, y: my };
                            let sz = SIZE { cx: mw, cy: mh };
                            let src_pt = POINT { x: 0, y: 0 };
                            let blend = BLENDFUNCTION {
                                blend_op: AC_SRC_OVER,
                                blend_flags: 0,
                                source_constant_alpha: 255,
                                alpha_format: AC_SRC_ALPHA,
                            };
                            let _ = UpdateLayeredWindow(
                                hwnd,
                                sdc,
                                &dst_pt,
                                &sz,
                                mem_dc,
                                &src_pt,
                                0,
                                &blend,
                                ULW_ALPHA,
                            );
                            ReleaseDC(ptr::null_mut(), sdc);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(if has_fading { 33 } else { 50 }));
            }

            if !mem_dc.is_null() {
                if !old_obj.is_null() {
                    SelectObject(mem_dc, old_obj);
                }
                if !dib.is_null() {
                    DeleteObject(dib);
                }
                DeleteDC(mem_dc);
            }
            DestroyWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{draw_segment_aa, stroke_alpha_factor, SharedState, Stroke, StrokeVisibility};
    use std::time::{Duration, Instant};

    #[test]
    fn visibility_tracks_the_last_visible_stroke() {
        let now = Instant::now();
        let mut state = SharedState::default();
        assert_eq!(state.stroke_visibility(now), StrokeVisibility::Empty);

        let mut mark = Stroke {
            points: vec![(0.25, 0.5)],
            color: 0xFFEF4444,
            width: 5.0,
            created: now,
            fade_ms: 400,
        };
        state.strokes.push(mark.clone());
        mark.fade_ms = 1200;
        state.strokes.push(mark.clone());
        let expiry = now + Duration::from_millis(1200);
        assert_eq!(
            state.stroke_visibility(now + Duration::from_millis(700)),
            StrokeVisibility::FadingUntil(expiry)
        );
        assert_eq!(state.stroke_visibility(expiry), StrokeVisibility::Empty);

        mark.fade_ms = 0;
        state.strokes.push(mark);
        assert_eq!(state.stroke_visibility(expiry), StrokeVisibility::Persistent);
        state.strokes.clear();
        assert_eq!(state.stroke_visibility(expiry), StrokeVisibility::Empty);
    }

    #[test]
    fn test_annotation_rasterizer_and_fade() {
        assert_eq!(stroke_alpha_factor(0, 0), 1.0);
        assert_eq!(stroke_alpha_factor(1000, 4000), 1.0);
        assert!(stroke_alpha_factor(3500, 4000) < 0.6);
        assert_eq!(stroke_alpha_factor(4000, 4000), 0.0);

        let mut buf = vec![0u32; 32 * 32];
        draw_segment_aa(&mut buf, 32, 32, 4.0, 16.0, 28.0, 16.0, 2.5, 0xFFEF4444, 1.0);
        let mid = buf[16 * 32 + 16];
        assert_eq!((mid >> 24) & 0xFF, 255);
        assert_eq!((mid >> 16) & 0xFF, 0xEF);
        assert_eq!(buf[0], 0);
    }
}
