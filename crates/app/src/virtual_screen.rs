//! A handle-scoped software device owned by the shared capture pipeline.
//! The service owns PnP. Only the interactive agent can check display topology.
use anyhow::{bail, Result};
use std::time::Duration;
use uu_proto::{read_frame, write_frame, ControlMsg};

pub const GUIDE: &str = "若只是禁用了显示器，请勿创建虚拟屏，否则可能黑屏。请先重新启用显示器。只有未接显示器的电脑才需勾选创建。";
const DRIVER: &str = "请在被控电脑重新运行安装包，勾选“无屏主机支持”并安装成功后再连接。";
const ACTIVE: &str = "检测到已连接的显示器，已停止创建虚拟屏。请取消勾选并检查显示器是否被禁用。";

#[cfg(windows)]
pub struct Lease {
    handle: usize,
    // The address passed to the callback stays stable through SwDeviceClose.
    _completion: Box<std::sync::atomic::AtomicI32>,
}

#[cfg(windows)]
impl Drop for Lease {
    fn drop(&mut self) {
        // SwDeviceClose synchronizes with outstanding creation callbacks.
        unsafe { windows_sys::Win32::Devices::Enumeration::Pnp::SwDeviceClose(self.handle as _) };
    }
}

#[cfg(not(windows))]
pub struct Lease;

#[cfg(not(windows))]
fn create() -> Result<Lease> {
    bail!("虚拟屏仅支持 Windows 被控端")
}

#[cfg(windows)]
fn create() -> Result<Lease> {
    use std::sync::atomic::{AtomicI32, Ordering};
    use windows_sys::{core::w, Win32::Devices::Enumeration::Pnp::*};
    let exe = std::env::current_exe()?;
    if !exe.with_file_name("headless.enabled").is_file() {
        bail!("{DRIVER}");
    }
    unsafe extern "system" fn created(
        _: HSWDEVICE, result: i32, context: *const std::ffi::c_void, _: *const u16,
    ) {
        unsafe { &*context.cast::<AtomicI32>() }.store(result, Ordering::Release);
    }
    let info = SW_DEVICE_CREATE_INFO {
        cbSize: std::mem::size_of::<SW_DEVICE_CREATE_INFO>() as u32,
        pszInstanceId: w!("UULiteHeadless"),
        pszzHardwareIds: w!("MttVDD\0"),
        pszzCompatibleIds: w!("MttVDD\0"),
        pszDeviceDescription: w!("UU Lite Temporary Display"),
        CapabilityFlags: (SWDeviceCapabilitiesDriverRequired | SWDeviceCapabilitiesRemovable
            | SWDeviceCapabilitiesSilentInstall) as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let status = Box::new(AtomicI32::new(i32::MAX));
    let mut device = std::ptr::null_mut();
    let hr = unsafe {
        SwDeviceCreate(w!("UULite"), w!("HTREE\\ROOT\\0"), &info, 0, std::ptr::null(),
            Some(created), (&*status as *const AtomicI32).cast(), &mut device)
    };
    if hr < 0 || device.is_null() {
        bail!("创建虚拟屏失败 ({hr:#x})。{DRIVER}");
    }
    let lease = Lease { handle: device as usize, _completion: status };
    for _ in 0..100 {
        let result = lease._completion.load(Ordering::Acquire);
        if result < 0 { bail!("虚拟屏驱动加载失败 ({result:#x})。{DRIVER}"); }
        if result != i32::MAX { return Ok(lease); }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("虚拟屏设备创建超时。{DRIVER}")
}

#[derive(Debug, PartialEq)]
enum Plan { Block, Reuse, Create }

// The synthetic GDI 640x480 desktop is not evidence of a physical output.
// Include available but inactive targets to guard against disabled displays.
fn plan(physical: bool, active_virtual: bool) -> Plan {
    if physical { Plan::Block } else if active_virtual { Plan::Reuse } else { Plan::Create }
}

#[cfg(windows)]
fn topology() -> Result<Plan> {
    use windows_sys::Win32::{Devices::Display::*, Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE};
    for _ in 0..3 {
        let (mut np, mut nm) = (0, 0);
        let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut np, &mut nm) };
        if rc != 0 { bail!("无法确认显示器状态 ({rc})，已停止创建虚拟屏。"); }
        let mut paths = vec![unsafe { std::mem::zeroed::<DISPLAYCONFIG_PATH_INFO>() }; np.max(1) as usize];
        let mut modes = vec![unsafe { std::mem::zeroed::<DISPLAYCONFIG_MODE_INFO>() }; nm.max(1) as usize];
        np = paths.len() as u32;
        nm = modes.len() as u32;
        let rc = unsafe { QueryDisplayConfig(QDC_ALL_PATHS, &mut np, paths.as_mut_ptr(),
            &mut nm, modes.as_mut_ptr(), std::ptr::null_mut()) };
        if rc == 122 { continue; }
        if rc != 0 { bail!("显示器枚举失败 ({rc})，已停止创建虚拟屏。"); }
        let mut physical = false;
        let mut active_virtual = false;
        for path in &paths[..np as usize] {
            let active = path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
            let target = &path.targetInfo;
            if !active && target.targetAvailable == 0 { continue; }
            // MttVDD advertises HDMI. Identify our own SWD adapter by its device path.
            let mut name: DISPLAYCONFIG_ADAPTER_NAME = unsafe { std::mem::zeroed() };
            name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME;
            name.header.size = std::mem::size_of_val(&name) as u32;
            name.header.adapterId = target.adapterId;
            let ours = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0
                && String::from_utf16_lossy(&name.adapterDevicePath).to_ascii_lowercase()
                    .contains(r"swd#uulite#uuliteheadless#");
            if ours || target.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL {
                active_virtual |= active;
            } else if target.targetAvailable != 0 || active {
                physical = true;
            }
        }
        return Ok(plan(physical, active_virtual));
    }
    bail!("显示器状态正在变化，请稍后重试。")
}

#[cfg(not(windows))]
fn topology() -> Result<Plan> { bail!("虚拟屏仅支持 Windows 被控端") }

type Reader = tokio::net::tcp::OwnedReadHalf;
type Writer = tokio::net::tcp::OwnedWriteHalf;

pub async fn prepare_service(rd: &mut Reader, wr: &mut Writer, requested: bool) -> Result<Option<Lease>> {
    write_frame(wr, &ControlMsg::PrepareCapture { virtual_display: requested }).await?;
    if !requested { return Ok(None); }
    match tokio::time::timeout(Duration::from_secs(3), read_frame(rd)).await?? {
        ControlMsg::Reject { reason } => bail!("{reason}"),
        ControlMsg::PrepareCapture { virtual_display: false } => Ok(None),
        ControlMsg::PrepareCapture { virtual_display: true } => {
            let lease = tokio::task::spawn_blocking(create).await??;
            write_frame(wr, &ControlMsg::VirtualDisplayRequest).await?;
            Ok(Some(lease))
        }
        _ => bail!("虚拟屏启动握手失败"),
    }
}

pub async fn prepare_agent(rd: &mut Reader, wr: &mut Writer) -> Result<()> {
    let ControlMsg::PrepareCapture { virtual_display } =
        tokio::time::timeout(Duration::from_secs(5), read_frame(rd)).await??
    else { bail!("missing capture start"); };
    if !virtual_display { return Ok(()); }
    let need = match topology() {
        Ok(Plan::Block) => Err(anyhow::anyhow!(ACTIVE)),
        Ok(p) => Ok(p == Plan::Create),
        Err(e) => Err(e),
    };
    let create = match need {
        Ok(v) => v,
        Err(e) => {
            write_frame(wr, &ControlMsg::Reject { reason: e.to_string() }).await?;
            return Err(e);
        }
    };
    write_frame(wr, &ControlMsg::PrepareCapture { virtual_display: create }).await?;
    if !create { return Ok(()); }
    let ControlMsg::VirtualDisplayRequest =
        tokio::time::timeout(Duration::from_secs(7), read_frame(rd)).await??
    else { bail!("virtual device not created"); };
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if matches!(topology(), Ok(Plan::Reuse)) && !uu_media::display::list_displays().is_empty() {
            return Ok(());
        }
    }
    let reason = format!("虚拟屏未出现，已取消本次创建。{DRIVER}");
    write_frame(wr, &uu_proto::AgentMsg::Control(ControlMsg::Reject { reason: reason.clone() })).await?;
    bail!("{reason}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_or_active_physical_blocks_even_if_virtual_also_present() {
        assert_eq!(plan(true, false), Plan::Block);
        assert_eq!(plan(true, true), Plan::Block);
        assert_eq!(plan(false, true), Plan::Reuse);
        assert_eq!(plan(false, false), Plan::Create);
    }

    #[cfg(windows)]
    #[test]
    fn topology_probe_is_read_only() {
        let current = topology();
        println!("Current display decision: {current:?}");
        if let Ok(Plan::Create) = current {
            assert!(!uu_media::display::list_displays().iter().any(|m| !m.is_virtual && m.width > 640));
        }
    }

    #[tokio::test]
    async fn refusal_never_creates_a_device() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (a, b) = tokio::join!(l.accept(), tokio::net::TcpStream::connect(l.local_addr().unwrap()));
        let (mut ar, mut aw) = a.unwrap().0.into_split();
        let (mut br, mut bw) = b.unwrap().into_split();
        let peer = async {
            assert!(matches!(read_frame(&mut br).await.unwrap(),
                ControlMsg::PrepareCapture { virtual_display: true }));
            write_frame(&mut bw, &ControlMsg::Reject { reason: ACTIVE.to_string() }).await.unwrap();
        };
        let (service, _) = tokio::join!(prepare_service(&mut ar, &mut aw, true), peer);
        assert_eq!(service.err().unwrap().to_string(), ACTIVE);
    }

    #[tokio::test]
    async fn ordinary_start_never_queries_or_changes_displays() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (a, b) = tokio::join!(l.accept(), tokio::net::TcpStream::connect(l.local_addr().unwrap()));
        let (mut ar, mut aw) = a.unwrap().0.into_split();
        let (mut br, mut bw) = b.unwrap().into_split();
        let (service, agent) = tokio::join!(prepare_service(&mut ar, &mut aw, false), prepare_agent(&mut br, &mut bw));
        assert!(service.unwrap().is_none());
        agent.unwrap();
    }
}
