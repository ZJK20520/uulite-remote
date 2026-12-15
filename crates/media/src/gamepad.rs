//! Dynamic XInput controller polling (Viewer) + ViGEmBus Xbox 360 virtual gamepad injection (Host).
//! Uses dynamic DLL loading (`xinput1_4.dll` / `ViGEmClient.dll`) so zero extra runtime DLLs
//! are required when controllers or ViGEmBus are absent.

use uu_proto::GamepadState;

/// Polls local XInput controller `index` (`0..=3`) on Windows.
/// Returns `Some(GamepadState)` if a physical controller is connected.
pub fn poll_xinput(index: u32) -> Option<GamepadState> {
    #[cfg(windows)]
    {
        win_gamepad::poll_xinput(index)
    }
    #[cfg(not(windows))]
    {
        let _ = index;
        None
    }
}

/// Returns `true` if `ViGEmClient.dll` can be loaded and ViGEmBus driver is reachable.
pub fn is_vigem_available() -> bool {
    #[cfg(windows)]
    {
        win_gamepad::is_vigem_available()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Host-side virtual Xbox 360 gamepad injector backed by ViGEmBus (if installed).
pub struct VirtualGamepadHost {
    #[cfg(windows)]
    inner: Option<win_gamepad::VigemHandle>,
}

impl VirtualGamepadHost {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            inner: win_gamepad::VigemHandle::connect().ok(),
        }
    }

    pub fn is_active(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn update(&mut self, state: &GamepadState) {
        #[cfg(windows)]
        {
            if self.inner.is_none() {
                self.inner = win_gamepad::VigemHandle::connect().ok();
            }
            if let Some(ref mut v) = self.inner {
                v.update(state);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = state;
        }
    }
}

impl Default for VirtualGamepadHost {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
mod win_gamepad {
    use super::GamepadState;
    use anyhow::{bail, Result};
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use windows::core::{PCSTR, PCWSTR};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputGamepad {
        buttons: u16,
        left_trigger: u8,
        right_trigger: u8,
        thumb_lx: i16,
        thumb_ly: i16,
        thumb_rx: i16,
        thumb_ry: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputState {
        packet_number: u32,
        gamepad: XInputGamepad,
    }

    type XInputGetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;

    static XINPUT_FN: OnceLock<Option<XInputGetStateFn>> = OnceLock::new();

    fn load_xinput() -> Option<XInputGetStateFn> {
        *XINPUT_FN.get_or_init(|| unsafe {
            for dll in ["xinput1_4.dll\0", "xinput1_3.dll\0", "xinput9_1_0.dll\0"] {
                let wide: Vec<u16> = dll.encode_utf16().collect();
                if let Ok(h) = LoadLibraryW(PCWSTR(wide.as_ptr())) {
                    if let Some(f) = GetProcAddress(h, PCSTR(b"XInputGetState\0".as_ptr())) {
                        return Some(std::mem::transmute::<_, XInputGetStateFn>(f));
                    }
                }
            }
            None
        })
    }

    pub fn poll_xinput(index: u32) -> Option<GamepadState> {
        let f = load_xinput()?;
        let mut st = XInputState::default();
        let rc = unsafe { f(index, &mut st) };
        if rc != 0 {
            return None;
        }
        Some(GamepadState {
            index: index as u8,
            buttons: st.gamepad.buttons,
            lt: st.gamepad.left_trigger,
            rt: st.gamepad.right_trigger,
            lx: st.gamepad.thumb_lx,
            ly: st.gamepad.thumb_ly,
            rx: st.gamepad.thumb_rx,
            ry: st.gamepad.thumb_ry,
        })
    }

    // ViGEmClient C ABI subset for Xbox 360 target injection.
    const VIGEM_ERROR_NONE: u32 = 0x2000_0000;

    #[repr(C)]
    struct XusbReport {
        w_buttons: u16,
        b_left_trigger: u8,
        b_right_trigger: u8,
        s_thumb_lx: i16,
        s_thumb_ly: i16,
        s_thumb_rx: i16,
        s_thumb_ry: i16,
    }

    type VigemAllocFn = unsafe extern "C" fn() -> *mut c_void;
    type VigemFreeFn = unsafe extern "C" fn(*mut c_void);
    type VigemConnectFn = unsafe extern "C" fn(*mut c_void) -> u32;
    type VigemDisconnectFn = unsafe extern "C" fn(*mut c_void);
    type VigemTargetX360AllocFn = unsafe extern "C" fn() -> *mut c_void;
    type VigemTargetFreeFn = unsafe extern "C" fn(*mut c_void);
    type VigemTargetAddFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
    type VigemTargetRemoveFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
    type VigemTargetX360UpdateFn =
        unsafe extern "C" fn(*mut c_void, *mut c_void, XusbReport) -> u32;

    struct VigemApi {
        _module: HMODULE,
        alloc: VigemAllocFn,
        free: VigemFreeFn,
        connect: VigemConnectFn,
        disconnect: VigemDisconnectFn,
        target_alloc: VigemTargetX360AllocFn,
        target_free: VigemTargetFreeFn,
        target_add: VigemTargetAddFn,
        target_remove: VigemTargetRemoveFn,
        target_update: VigemTargetX360UpdateFn,
    }

    unsafe impl Send for VigemApi {}
    unsafe impl Sync for VigemApi {}

    static VIGEM_API: OnceLock<Option<VigemApi>> = OnceLock::new();

    fn load_vigem_api() -> Option<&'static VigemApi> {
        VIGEM_API
            .get_or_init(|| unsafe {
                let candidates = [
                    "ViGEmClient.dll\0".to_string(),
                    r"C:\Program Files\UULite\ViGEmClient.dll\0".to_string(),
                    r"C:\Program Files\Nefarius Software Solutions\ViGEm Bus Driver\ViGEmClient.dll\0".to_string(),
                ];
                let mut hmod = None;
                for path in &candidates {
                    let wide: Vec<u16> = path.encode_utf16().collect();
                    if let Ok(h) = LoadLibraryW(PCWSTR(wide.as_ptr())) {
                        hmod = Some(h);
                        break;
                    }
                }
                let h = hmod?;
                macro_rules! sym {
                    ($name:literal, $ty:ty) => {{
                        let p = GetProcAddress(h, PCSTR(concat!($name, "\0").as_ptr()))?;
                        std::mem::transmute::<_, $ty>(p)
                    }};
                }
                Some(VigemApi {
                    _module: h,
                    alloc: sym!("vigem_alloc", VigemAllocFn),
                    free: sym!("vigem_free", VigemFreeFn),
                    connect: sym!("vigem_connect", VigemConnectFn),
                    disconnect: sym!("vigem_disconnect", VigemDisconnectFn),
                    target_alloc: sym!("vigem_target_x360_alloc", VigemTargetX360AllocFn),
                    target_free: sym!("vigem_target_free", VigemTargetFreeFn),
                    target_add: sym!("vigem_target_add", VigemTargetAddFn),
                    target_remove: sym!("vigem_target_remove", VigemTargetRemoveFn),
                    target_update: sym!("vigem_target_x360_update", VigemTargetX360UpdateFn),
                })
            })
            .as_ref()
    }

    pub fn is_vigem_available() -> bool {
        let Some(api) = load_vigem_api() else {
            return false;
        };
        unsafe {
            let client = (api.alloc)();
            if client.is_null() {
                return false;
            }
            let ok = (api.connect)(client) == VIGEM_ERROR_NONE;
            if ok {
                (api.disconnect)(client);
            }
            (api.free)(client);
            ok
        }
    }

    pub struct VigemHandle {
        api: &'static VigemApi,
        client: *mut c_void,
        target: *mut c_void,
    }

    unsafe impl Send for VigemHandle {}

    impl VigemHandle {
        pub fn connect() -> Result<Self> {
            let Some(api) = load_vigem_api() else {
                bail!("ViGEmClient.dll not installed");
            };
            unsafe {
                let client = (api.alloc)();
                if client.is_null() {
                    bail!("vigem_alloc failed");
                }
                if (api.connect)(client) != VIGEM_ERROR_NONE {
                    (api.free)(client);
                    bail!("vigem_connect failed (ViGEmBus driver missing)");
                }
                let target = (api.target_alloc)();
                if target.is_null() {
                    (api.disconnect)(client);
                    (api.free)(client);
                    bail!("vigem_target_x360_alloc failed");
                }
                if (api.target_add)(client, target) != VIGEM_ERROR_NONE {
                    (api.target_free)(target);
                    (api.disconnect)(client);
                    (api.free)(client);
                    bail!("vigem_target_add failed");
                }
                tracing::info!("gamepad: ViGEmBus virtual Xbox 360 controller attached");
                Ok(Self {
                    api,
                    client,
                    target,
                })
            }
        }

        pub fn update(&mut self, st: &GamepadState) {
            unsafe {
                let rep = XusbReport {
                    w_buttons: st.buttons,
                    b_left_trigger: st.lt,
                    b_right_trigger: st.rt,
                    s_thumb_lx: st.lx,
                    s_thumb_ly: st.ly,
                    s_thumb_rx: st.rx,
                    s_thumb_ry: st.ry,
                };
                let _ = (self.api.target_update)(self.client, self.target, rep);
            }
        }
    }

    impl Drop for VigemHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = (self.api.target_remove)(self.client, self.target);
                (self.api.target_free)(self.target);
                (self.api.disconnect)(self.client);
                (self.api.free)(self.client);
            }
        }
    }
}
