//! Remote Windows system cursor shape detection for seamless local cursor mirroring.

use uu_proto::{
    CURSOR_APPSTARTING, CURSOR_ARROW, CURSOR_CROSS, CURSOR_HAND, CURSOR_HIDDEN, CURSOR_IBEAM,
    CURSOR_NO, CURSOR_SIZEALL, CURSOR_SIZENESW, CURSOR_SIZENS, CURSOR_SIZENWSE, CURSOR_SIZEWE,
    CURSOR_WAIT,
};

/// Captures the current global Windows cursor `(shape_id, screen_x, screen_y)`.
/// Runs in <10us with zero heap allocations.
pub fn current_cursor_state() -> (u8, i32, i32) {
    #[cfg(windows)]
    unsafe {
        use std::sync::OnceLock;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetClipCursor, GetCursorInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, IDC_APPSTARTING,
            IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
            IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
        };

        struct StandardCursors {
            table: [(isize, u8); 12],
        }

        static CURSORS: OnceLock<StandardCursors> = OnceLock::new();
        let std_cur = CURSORS.get_or_init(|| {
            let load = |id: PCWSTR| -> isize {
                LoadCursorW(None, id).map(|h| h.0 as isize).unwrap_or(0)
            };
            StandardCursors {
                table: [
                    (load(IDC_ARROW), CURSOR_ARROW),
                    (load(IDC_IBEAM), CURSOR_IBEAM),
                    (load(IDC_WAIT), CURSOR_WAIT),
                    (load(IDC_CROSS), CURSOR_CROSS),
                    (load(IDC_HAND), CURSOR_HAND),
                    (load(IDC_SIZENWSE), CURSOR_SIZENWSE),
                    (load(IDC_SIZENESW), CURSOR_SIZENESW),
                    (load(IDC_SIZEWE), CURSOR_SIZEWE),
                    (load(IDC_SIZENS), CURSOR_SIZENS),
                    (load(IDC_SIZEALL), CURSOR_SIZEALL),
                    (load(IDC_NO), CURSOR_NO),
                    (load(IDC_APPSTARTING), CURSOR_APPSTARTING),
                ],
            }
        });

        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return (CURSOR_ARROW, 0, 0);
        }
        let x = ci.ptScreenPos.x;
        let y = ci.ptScreenPos.y;
        if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.0.is_null() {
            return (CURSOR_HIDDEN, x, y);
        }
        // 3D games sometimes pin a transparent custom cursor into a tiny <=8x8 box via ClipCursor
        // instead of calling ShowCursor(FALSE); treat that identically as hidden/captured mouse.
        let mut clip = RECT::default();
        if GetClipCursor(&mut clip).is_ok() {
            let cw = clip.right - clip.left;
            let ch = clip.bottom - clip.top;
            if cw > 0 && ch > 0 && cw <= 8 && ch <= 8 {
                return (CURSOR_HIDDEN, x, y);
            }
        }
        let raw = ci.hCursor.0 as isize;
        for &(h, id) in &std_cur.table {
            if h != 0 && h == raw {
                return (id, x, y);
            }
        }
        (CURSOR_ARROW, x, y)
    }
    #[cfg(not(windows))]
    {
        (CURSOR_ARROW, 0, 0)
    }
}

/// Captures the current global Windows cursor shape ID (`CURSOR_*`).
/// Runs in <10us with zero heap allocations.
pub fn current_cursor_shape() -> u8 {
    current_cursor_state().0
}
