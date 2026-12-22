use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use quinn::Connection;
use rand::RngCore;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Mutex, RwLock};
use tracing::{info, warn};
use uu_media::clipboard;
use uu_media::gpu_pipeline::DesktopStreamPipeline;
use uu_media::input;
use uu_proto::{
    read_frame, write_frame, write_frame_paced, AgentMsg, ControlMsg, DisplayInfo, EncoderBackend,
    FileEntry, HostInfo, VideoCodec, VideoFrame,
};

/// Raises Windows system timer resolution to 1ms ONLY while an active remote desktop session
/// is streaming, so Quinn's 2ms packet pacer and `write_frame_paced` run with 1ms precision
/// instead of Windows' coarse 15.6ms scheduler tick (released cleanly on session exit).
#[cfg(windows)]
struct SessionTimerGuard;
#[cfg(windows)]
impl SessionTimerGuard {
    fn new() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(uPeriod: u32) -> u32;
        }
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}
#[cfg(windows)]
impl Drop for SessionTimerGuard {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(uPeriod: u32) -> u32;
        }
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}
#[cfg(not(windows))]
struct SessionTimerGuard;
#[cfg(not(windows))]
impl SessionTimerGuard {
    fn new() -> Self {
        Self
    }
}

use crate::capture_agent;

use uu_proto::MAX_FILE_TRANSFER_BYTES;
const MAX_CONCURRENT_SUBSCRIBERS: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ControllerSlot {
    session_id: u64,
    client_id: String,
    client_name: String,
}

#[derive(Debug, PartialEq, Eq)]
enum AdmitDecision {
    AllowControl { replace_session: Option<u64> },
    AllowWatch,
    DenyBusy { holder: String },
    DenyFull,
}

/// Pure exclusive-controller lock state machine.
/// Hard invariant: AT MOST ONE session can hold input control at any instant!
/// Multiple simultaneous watchers (`want_control == false`) are always permitted
/// alongside 0 or 1 active controller, up to `MAX_CONCURRENT_SUBSCRIBERS`.
#[derive(Default, Debug)]
struct ControllerLock {
    controller: Option<ControllerSlot>,
}

impl ControllerLock {
    fn admit(
        &mut self,
        session_id: u64,
        client_id: &str,
        client_name: &str,
        want_control: bool,
        active_subscribers: usize,
    ) -> AdmitDecision {
        if want_control {
            if let Some(ref cur) = self.controller {
                if cur.client_id != client_id || client_id.is_empty() {
                    return AdmitDecision::DenyBusy {
                        holder: cur.client_name.clone(),
                    };
                }
                // Exact same physical machine reconnecting after a brief WAN/Wi-Fi blip:
                // cleanly replace its stale session without locking itself out.
                let old_sid = cur.session_id;
                self.controller = Some(ControllerSlot {
                    session_id,
                    client_id: client_id.to_string(),
                    client_name: client_name.to_string(),
                });
                return AdmitDecision::AllowControl {
                    replace_session: Some(old_sid),
                };
            }
            if active_subscribers >= MAX_CONCURRENT_SUBSCRIBERS {
                return AdmitDecision::DenyFull;
            }
            self.controller = Some(ControllerSlot {
                session_id,
                client_id: client_id.to_string(),
                client_name: client_name.to_string(),
            });
            AdmitDecision::AllowControl {
                replace_session: None,
            }
        } else {
            if active_subscribers >= MAX_CONCURRENT_SUBSCRIBERS {
                return AdmitDecision::DenyFull;
            }
            AdmitDecision::AllowWatch
        }
    }

    fn set_mode(
        &mut self,
        session_id: u64,
        client_id: &str,
        client_name: &str,
        want_control: bool,
    ) -> (bool, Option<String>) {
        if want_control {
            match &self.controller {
                None => {
                    self.controller = Some(ControllerSlot {
                        session_id,
                        client_id: client_id.to_string(),
                        client_name: client_name.to_string(),
                    });
                    (true, None)
                }
                Some(cur) if cur.session_id == session_id => (true, None),
                Some(cur) => (false, Some(cur.client_name.clone())),
            }
        } else {
            if self
                .controller
                .as_ref()
                .map(|c| c.session_id)
                == Some(session_id)
            {
                self.controller = None;
            }
            (false, None)
        }
    }

    fn release(&mut self, session_id: u64) -> bool {
        if self
            .controller
            .as_ref()
            .map(|c| c.session_id)
            == Some(session_id)
        {
            self.controller = None;
            true
        } else {
            false
        }
    }

    fn holder_name(&self) -> Option<String> {
        self.controller.as_ref().map(|c| c.client_name.clone())
    }
}

struct SubscriberEntry {
    session_id: u64,
    client_name: String,
    video_tx: mpsc::Sender<(Arc<VideoFrame>, Instant)>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    dgram_conn: Connection,
    cancel_tx: watch::Sender<bool>,
    ready: Arc<AtomicBool>,
    need_idr: Arc<AtomicBool>,
    is_controller: Arc<AtomicBool>,
    audio_muted: Arc<AtomicBool>,
    acked_seq: Arc<AtomicU64>,
    in_flight_win: Arc<AtomicU64>,
    dropped_frames: Arc<AtomicU32>,
    abr_ceil_kbps: Arc<AtomicU32>,
    clip_files_capable: Arc<AtomicBool>,
    recent_loss: Arc<AtomicBool>,
}

struct SharedPipeline {
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    backend: EncoderBackend,
    agent_pid: u32,
    agent_cmd_tx: Option<mpsc::UnboundedSender<ControlMsg>>,
    local_force_idr: Arc<AtomicBool>,
    local_monitor: Arc<AtomicU32>,
    game_activity: Arc<crate::game_budget::Activity>,
    local_stop: Arc<AtomicBool>,
    local_cap_thread: Option<std::thread::JoinHandle<()>>,
    live_fps: Arc<AtomicU32>,
    user_cap_kbps: Arc<AtomicU32>,
    init_kbps: u32,
    cancel_tx: watch::Sender<bool>,
    _virtual_display: Option<crate::virtual_screen::Lease>,
    _rival_guard: Option<RivalAgentGuard>,
    _timer_guard: SessionTimerGuard,
}

impl SharedPipeline {
    fn request_keyframe(&self) {
        if let Some(ref tx) = self.agent_cmd_tx {
            let _ = tx.send(ControlMsg::RequestKeyframe);
        } else {
            self.local_force_idr.store(true, Ordering::Release);
        }
    }
}

struct HubState {
    lock: ControllerLock,
    subscribers: Vec<SubscriberEntry>,
    pipeline: Option<SharedPipeline>,
    last_display_list: Option<ControlMsg>,
    last_privacy_state: Option<ControlMsg>,
    last_idr_req: Instant,
}

impl HubState {
    fn new() -> Self {
        Self {
            lock: ControllerLock::default(),
            subscribers: Vec::new(),
            pipeline: None,
            last_display_list: None,
            last_privacy_state: None,
            last_idr_req: Instant::now() - Duration::from_secs(10),
        }
    }

    fn effective_permit(&self) -> u64 {
        // When an active controller exists and has initialized its ACK stream, its ACK + window
        // drives capture-agent credit pacing so a slower simultaneous watcher NEVER stalls it.
        if let Some(ctrl) = self
            .subscribers
            .iter()
            .find(|s| s.is_controller.load(Ordering::Acquire))
        {
            let ack = ctrl.acked_seq.load(Ordering::Acquire);
            if ack > 0 {
                return ack.saturating_add(ctrl.in_flight_win.load(Ordering::Relaxed));
            }
        }
        self.subscribers
            .iter()
            .map(|s| {
                s.acked_seq
                    .load(Ordering::Acquire)
                    .saturating_add(s.in_flight_win.load(Ordering::Relaxed))
            })
            .max()
            .unwrap_or(8)
    }

    fn is_abr_driver(&self, session_id: u64) -> bool {
        if let Some(ref c) = self.lock.controller {
            return c.session_id == session_id;
        }
        self.subscribers
            .first()
            .map(|s| s.session_id == session_id)
            .unwrap_or(false)
    }

    /// Computes a coordinated shared bitrate ceiling when multiple devices watch simultaneously
    /// (e.g. a 20 Mbps PC + a 5 Mbps 5G phone) so the slower co-watcher smoothly receives 60fps
    /// HEVC without queue overflows, and immediately restores full bitrate when it disconnects.
    fn watcher_abr_ceiling(&self) -> Option<u32> {
        if self.subscribers.len() <= 1 {
            return None;
        }
        let min_ceil = self
            .subscribers
            .iter()
            .filter(|s| s.ready.load(Ordering::Acquire))
            .map(|s| s.abr_ceil_kbps.load(Ordering::Relaxed))
            .filter(|&v| v > 0)
            .min()?;
        let floor = if self.lock.controller.is_some() {
            5_000
        } else {
            2_000
        };
        Some(min_ceil.max(floor))
    }
}

struct HostSessionHub {
    state: Mutex<HubState>,
    pipeline_init_lock: Mutex<()>,
}

impl HostSessionHub {
    fn new() -> Self {
        Self {
            state: Mutex::new(HubState::new()),
            pipeline_init_lock: Mutex::new(()),
        }
    }

    async fn subscriber_count(&self) -> u16 {
        self.state.lock().await.subscribers.len() as u16
    }

    /// Computes live controller + watchers summary, mirrors it into `HostConfig` (for `/state` UI)
    /// and pushes an immediate `ControlMsg::HostBannerStatus` update to the Session-1 floating banner.
    async fn sync_session_status(&self, cfg: &HostConfig) {
        let (controller, watchers, agent_tx) = {
            let st = self.state.lock().await;
            let ctrl_sid = st.lock.controller.as_ref().map(|c| c.session_id);
            let mut ctrl_name = st.lock.holder_name();
            let mut w_list: Vec<String> = Vec::new();
            for sub in &st.subscribers {
                let name = if sub.client_name.trim().is_empty() {
                    "远端设备".to_string()
                } else {
                    sub.client_name.trim().to_string()
                };
                if Some(sub.session_id) == ctrl_sid || sub.is_controller.load(Ordering::Acquire) {
                    if ctrl_name.is_none() {
                        ctrl_name = Some(name);
                    }
                } else {
                    w_list.push(name);
                }
            }
            let tx = st.pipeline.as_ref().and_then(|p| p.agent_cmd_tx.clone());
            (ctrl_name, w_list, tx)
        };

        let summary_text = format_session_summary(controller.as_deref(), &watchers);
        *cfg.active_client.write().await = summary_text;
        *cfg.active_sessions.write().await = ActiveSessionInfo {
            controller: controller.clone(),
            watchers: watchers.clone(),
        };
        if let Some(tx) = agent_tx {
            let _ = tx.send(ControlMsg::HostBannerStatus {
                controller,
                watchers,
            });
        }
    }

    /// Explicitly disconnects every active controller/watcher, sending a `HOST_DISCONNECTED`
    /// rejection frame + QUIC close code `4` BEFORE teardown so remote viewers stop cleanly
    /// instead of entering an auto-reconnect loop.
    async fn disconnect_all(&self, cfg: &HostConfig, reason: &str) {
        let reject_msg = ControlMsg::Reject {
            reason: format!("HOST_DISCONNECTED|{reason}"),
        };
        let (drained, pipe) = {
            let mut st = self.state.lock().await;
            let mut list = Vec::with_capacity(st.subscribers.len());
            for sub in st.subscribers.drain(..) {
                let _ = sub.ctrl_tx.send(reject_msg.clone());
                list.push((sub.cancel_tx, sub.dgram_conn));
            }
            st.lock.controller = None;
            st.last_display_list = None;
            st.last_privacy_state = None;
            let pipe = st.pipeline.take();
            (list, pipe)
        };
        *cfg.active_client.write().await = None;
        *cfg.active_sessions.write().await = ActiveSessionInfo::default();

        if !drained.is_empty() {
            // Allow ctrl_writer_task to flush the Reject frame on the QUIC stream before closing.
            tokio::time::sleep(Duration::from_millis(120)).await;
            for (cancel_tx, conn) in drained {
                let _ = cancel_tx.send(true);
                conn.close(4u32.into(), b"host_disconnected");
            }
        }
        if let Some(p) = pipe {
            teardown_pipeline(p).await;
        }
    }

    async fn remove_subscriber(&self, session_id: u64, cfg: &HostConfig) {
        let pipe_to_drop = {
            let mut st = self.state.lock().await;
            st.subscribers.retain(|s| s.session_id != session_id);
            st.lock.release(session_id);
            if st.subscribers.is_empty() {
                st.last_display_list = None;
                st.last_privacy_state = None;
                st.pipeline.take()
            } else {
                None
            }
        };
        self.sync_session_status(cfg).await;
        if let Some(p) = pipe_to_drop {
            teardown_pipeline(p).await;
        }
    }
}

/// Live snapshot of currently connected remote controllers and watchers on this host.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ActiveSessionInfo {
    pub controller: Option<String>,
    pub watchers: Vec<String>,
}

fn format_session_summary(controller: Option<&str>, watchers: &[String]) -> Option<String> {
    match (controller, watchers.len()) {
        (Some(c), 0) => Some(format!("{c} 正在控制本机")),
        (Some(c), n) => Some(format!("{c} 控制中 · {n} 人观看")),
        (None, 0) => None,
        (None, 1) => Some(format!("{} 正在观看本机", watchers[0])),
        (None, n) => Some(format!("{n} 人正在同时观看（{}）", watchers.join("、"))),
    }
}

async fn teardown_pipeline(pipe: SharedPipeline) {
    pipe.local_stop.store(true, Ordering::Relaxed);
    if let Some(tx) = pipe.agent_cmd_tx {
        let _ = tx.send(ControlMsg::Reject {
            reason: "session closed".into(),
        });
    }
    let _ = pipe.cancel_tx.send(true);
    let pid = pipe.agent_pid;
    if pid != 0 {
        let _ = tokio::task::spawn_blocking(move || {
            capture_agent::wait_or_terminate_agent_pid(pid, 350);
        })
        .await;
    }
    if let Some(th) = pipe.local_cap_thread {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = th.join();
        })
        .await;
    }
    drop(pipe._rival_guard);
    drop(pipe._timer_guard);
}

pub struct HostConfig {
    pub listen_port: u16,
    pub room_secret: Arc<RwLock<String>>,
    pub host_name: Arc<RwLock<String>>,
    pub shared_dir: PathBuf,
    pub service_mode: bool,
    pub access_pin: Arc<RwLock<String>>,
    pub controllable: Arc<AtomicBool>,
    pub allow_bg_control: Arc<AtomicBool>,
    pub ui_last_seen_ms: Arc<AtomicU64>,
    pub disconnect_rx: watch::Receiver<u64>,
    pub active_client: Arc<RwLock<Option<String>>>,
    pub active_sessions: Arc<RwLock<ActiveSessionInfo>>,
}

impl HostConfig {
    pub fn simple(
        listen_port: u16,
        room_secret: String,
        host_name: String,
        shared_dir: PathBuf,
        service_mode: bool,
    ) -> Self {
        let (_tx, rx) = watch::channel(0u64);
        Self {
            listen_port,
            room_secret: Arc::new(RwLock::new(room_secret)),
            host_name: Arc::new(RwLock::new(host_name)),
            shared_dir,
            service_mode,
            access_pin: Arc::new(RwLock::new(String::new())),
            controllable: Arc::new(AtomicBool::new(true)),
            allow_bg_control: Arc::new(AtomicBool::new(true)),
            ui_last_seen_ms: Arc::new(AtomicU64::new(0)),
            disconnect_rx: rx,
            active_client: Arc::new(RwLock::new(None)),
            active_sessions: Arc::new(RwLock::new(ActiveSessionInfo::default())),
        }
    }
}

fn rand_agent_token() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Runs the native QUIC host server with exclusive single-controller lock, concurrent multi-viewer
/// fan-out, bidirectional IPv6 UDP hole-punching, and zero-bufferbloat paced video streaming.
pub async fn run_host(cfg: HostConfig, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let _ = std::fs::create_dir_all(&cfg.shared_dir);
    let (endpoint, local_addr, punch_sock) = uu_net::create_quic_endpoint_with_punch(cfg.listen_port)?;
    let punch_sock = Arc::new(punch_sock);
    let encoders = uu_media::codec::detect_hw_encoders();
    info!(
        "uulite v3 host ready on {}, service_mode={}, detected encoders: {:?}",
        local_addr, cfg.service_mode, encoders
    );

    let mut disconnect_rx = cfg.disconnect_rx.clone();
    let cfg = Arc::new(cfg);
    let hub = Arc::new(HostSessionHub::new());
    let next_session_id = Arc::new(AtomicU64::new(1));

    loop {
        tokio::select! {
            _ = disconnect_rx.changed() => {
                info!("uulite v3 host: forced disconnect requested by local user/security toggle");
                hub.disconnect_all(&cfg, "被控端已主动断开远程连接").await;
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("uulite v3 host shutting down");
                    hub.disconnect_all(&cfg, "被控端 UU Lite 已退出").await;
                    endpoint.close(0u32.into(), b"host shutdown");
                    break;
                }
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                let cfg = cfg.clone();
                let hub = hub.clone();
                let punch_sock = punch_sock.clone();
                let sid = next_session_id.fetch_add(1, Ordering::Relaxed);
                let sess_shutdown = shutdown.clone();
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            info!("incoming QUIC connection from {} (sid={})", conn.remote_address(), sid);
                            if let Err(e) = handle_connection(
                                conn,
                                cfg,
                                sid,
                                hub,
                                punch_sock,
                                sess_shutdown,
                            )
                            .await
                            {
                                warn!("session {sid} ended: {e}");
                            }
                        }
                        Err(e) => warn!("QUIC accept error: {e}"),
                    }
                });
            }
        }
    }
    Ok(())
}


#[cfg(windows)]
struct RivalAgentGuard {
    handles: Vec<windows_sys::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
unsafe impl Send for RivalAgentGuard {}

/// Checks via the Windows kernel process snapshot whether ANY interactive user-session
/// `uulite.exe` process (main UI window, minimized tray icon, OR active viewer window controlling
/// another PC) is currently alive in Session > 0, excluding both this service process itself and
/// any `capture-agent` child spawned by this service (`th32ParentProcessID == self_pid`).
///
/// This guarantees a PC that is visibly running UU Lite (or actively controlling another PC!)
/// can NEVER falsely reject incoming connections with "未检测到托盘运行" due to an HTTP timeout,
/// sleep/wake blip, or only having a viewer window open!
#[cfg(windows)]
pub(crate) fn has_live_user_uulite_process() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

    let self_pid = std::process::id();
    let mut found = false;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap != INVALID_HANDLE_VALUE && !snap.is_null() {
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    let pid = pe.th32ProcessID;
                    if pid != 0 && pid != self_pid && pe.th32ParentProcessID != self_pid {
                        let nul = pe
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(pe.szExeFile.len());
                        let name = String::from_utf16_lossy(&pe.szExeFile[..nul]);
                        if name.eq_ignore_ascii_case("uulite.exe") {
                            let mut sess_id: u32 = 0;
                            if ProcessIdToSessionId(pid, &mut sess_id) != 0 && sess_id > 0 {
                                found = true;
                                break;
                            }
                        }
                    }
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }
    found
}

#[cfg(not(windows))]
pub(crate) fn has_live_user_uulite_process() -> bool {
    false
}

#[cfg(windows)]
impl RivalAgentGuard {
    fn suspend_if_needed(want_w: u32, want_h: u32) -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::OpenProcess;

        #[link(name = "ntdll")]
        extern "system" {
            fn NtSuspendProcess(process_handle: HANDLE) -> i32;
        }
        const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

        let mut handles = Vec::new();
        if want_w == 0 || want_h == 0 {
            return Self { handles };
        }
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap != INVALID_HANDLE_VALUE && !snap.is_null() {
                let mut pe: PROCESSENTRY32W = std::mem::zeroed();
                pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                if Process32FirstW(snap, &mut pe) != 0 {
                    loop {
                        let nul = pe
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(pe.szExeFile.len());
                        let name = String::from_utf16_lossy(&pe.szExeFile[..nul])
                            .to_ascii_lowercase();
                        if matches!(
                            name.as_str(),
                            "clink_agent.exe"
                                | "clink_agent_display.exe"
                                | "clink_agent_data.exe"
                                | "clink_agent_device.exe"
                        ) {
                            let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pe.th32ProcessID);
                            if !h.is_null() {
                                if NtSuspendProcess(h) == 0 {
                                    handles.push(h);
                                } else {
                                    CloseHandle(h);
                                }
                            }
                        }
                        if Process32NextW(snap, &mut pe) == 0 {
                            break;
                        }
                    }
                }
                CloseHandle(snap);
            }
        }
        if !handles.is_empty() {
            info!(
                "host(Session 0): temporarily suspended {} rival display-reset agent(s) for {}x{}",
                handles.len(),
                want_w,
                want_h
            );
        }
        Self { handles }
    }
}

#[cfg(windows)]
impl Drop for RivalAgentGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        #[link(name = "ntdll")]
        extern "system" {
            fn NtResumeProcess(process_handle: HANDLE) -> i32;
        }
        let n = self.handles.len();
        unsafe {
            for h in self.handles.drain(..) {
                let _ = NtResumeProcess(h);
                CloseHandle(h);
            }
        }
        if n > 0 {
            info!("host(Session 0): resumed {} rival agent(s)", n);
        }
    }
}

#[cfg(not(windows))]
struct RivalAgentGuard;
#[cfg(not(windows))]
impl RivalAgentGuard {
    fn suspend_if_needed(_want_w: u32, _want_h: u32) -> Self {
        Self
    }
}

struct AgentSession {
    virtual_display: Option<crate::virtual_screen::Lease>,
    rd: tokio::net::tcp::OwnedReadHalf,
    wr: tokio::net::tcp::OwnedWriteHalf,
    pid: u32,
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    backend: EncoderBackend,
}

static LAST_SESSION_W: AtomicU32 = AtomicU32::new(0);
static LAST_SESSION_H: AtomicU32 = AtomicU32::new(0);
static LAST_REFRESH_HZ: AtomicU32 = AtomicU32::new(0);
static LAST_DISPLAYS: OnceLock<std::sync::RwLock<Vec<DisplayInfo>>> = OnceLock::new();

fn cached_displays_slot() -> &'static std::sync::RwLock<Vec<DisplayInfo>> {
    LAST_DISPLAYS.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

/// Records real interactive Session-1 desktop displays & resolution reported by
/// `uulite.exe` UI or `capture-agent`, preventing Session-0 `UULiteService` from
/// advertising stale/bogus `1024x768 WinDisc` geometry in `HostInfoResp`.
pub fn update_cached_displays(
    displays: Vec<DisplayInfo>,
    width: u32,
    height: u32,
    refresh_hz: u32,
) {
    if width >= 320 && height >= 240 && !(width == 1024 && height == 768) {
        LAST_SESSION_W.store(width, Ordering::Relaxed);
        LAST_SESSION_H.store(height, Ordering::Relaxed);
    }
    if refresh_hz >= 24 {
        LAST_REFRESH_HZ.store(refresh_hz, Ordering::Relaxed);
    }
    if !displays.is_empty() {
        let primary = displays.iter().find(|d| d.primary).or_else(|| displays.first());
        if let Some(p) = primary {
            if p.width >= 320 && p.height >= 240 && !(p.width == 1024 && p.height == 768 && p.name == "WinDisc") {
                LAST_SESSION_W.store(p.width, Ordering::Relaxed);
                LAST_SESSION_H.store(p.height, Ordering::Relaxed);
            }
        }
        if let Ok(mut g) = cached_displays_slot().write() {
            *g = displays;
        }
    }
}

pub fn collect_local_host_info(
    host_name: &str,
    quic_port: u16,
    active_sessions: u16,
    pin_required: bool,
) -> HostInfo {
    let (mut width, mut height, mut refresh_hz) = uu_media::privacy::query_display_mode();
    let sw = LAST_SESSION_W.load(Ordering::Relaxed);
    let sh = LAST_SESSION_H.load(Ordering::Relaxed);
    let shz = LAST_REFRESH_HZ.load(Ordering::Relaxed);
    if sw > 0 && sh > 0 {
        width = sw;
        height = sh;
    }
    if shz >= 24 {
        refresh_hz = shz;
    }
    let encoders = uu_media::codec::detect_hw_encoders();
    let has_hw = encoders.iter().any(|b| {
        matches!(
            b,
            EncoderBackend::Nvenc | EncoderBackend::Amf | EncoderBackend::QuickSync
        )
    });
    let mac_addr = uu_net::nic::pick_physical_mac()
        .map(uu_net::nic::format_mac)
        .unwrap_or_default();
    let cached = cached_displays_slot()
        .read()
        .ok()
        .map(|g| g.clone())
        .unwrap_or_default();
    let displays = if !cached.is_empty() {
        cached
    } else {
        uu_media::display::list_displays()
    };
    HostInfo {
        host_name: host_name.to_string(),
        os_version: uu_media::privacy::query_os_version(),
        cpu_cores: std::thread::available_parallelism()
            .map(|n| n.get() as u16)
            .unwrap_or(4),
        width,
        height,
        refresh_hz,
        encoders,
        capture_mode: if has_hw {
            "DXGI 零拷贝 GPU 硬编".into()
        } else {
            "DXGI 2-Slot + TileJpeg 多核并发".into()
        },
        quic_port,
        active_sessions,
        mac_addr,
        displays,
        has_vdd: uu_media::display::detect_virtual_display_driver(),
        has_audio: uu_media::audio::has_system_audio(),
        has_vigem: uu_media::gamepad::is_vigem_available(),
        pin_required,
    }
}

/// Finishes a one-shot QUIC control response stream and waits briefly for the peer
/// to receive all packets and close the connection cleanly. Without this, dropping
/// `Connection` immediately blasts `CONNECTION_CLOSE(0)`, truncating large wallpapers
/// or swallowing `ControlMsg::Reject { reason }` on 40–200ms P2P/WAN links.
async fn finish_and_wait_peer_close(
    conn: &Connection,
    send: &mut quinn::SendStream,
    max_wait: Duration,
) {
    let _ = send.finish();
    let _ = tokio::time::timeout(max_wait, conn.closed()).await;
}

/// Computes in-flight frame credit from baseline RTT plus a pipeline allowance and the
/// *current* RTT inflation. Clean 48ms@60fps links get 5 frames (covers 48ms RTT + encode/decode/
/// ACK + normal P2P jitter without micro-starvation); jitter spikes expand smoothly up to 7 frames.
fn compute_max_in_flight(min_rtt_ms: u64, cur_rtt_ms: u64, fps: u32) -> u64 {
    let fps = fps.clamp(15, 144) as u64;
    let rtt = min_rtt_ms.clamp(4, 200);
    let cur = cur_rtt_ms.clamp(rtt, 400);
    let base_overhead = if rtt >= 16 { 28 } else { 22 };
    let jitter_allowance = cur.saturating_sub(rtt).min(32);
    let loop_ms = rtt + base_overhead + jitter_allowance;
    let cap = if fps <= 65 {
        if rtt >= 50 { 8 } else { 7 }
    } else {
        14
    };
    ((loop_ms * fps + 999) / 1000).clamp(3, cap)
}

/// Tracks ONLY frame sequence numbers actually transmitted on this subscriber's QUIC video stream.
/// Comparing global `pkt.seq > ack + win` would deadlock permanently whenever `need_idr` or a
/// faster co-viewer causes intermediate P-frames to be skipped before an IDR arrives!
#[derive(Debug, Default)]
struct InFlightSeqWindow {
    sent: VecDeque<u64>,
}

impl InFlightSeqWindow {
    fn on_ack(&mut self, ack_seq: u64) {
        while let Some(&front) = self.sent.front() {
            if front <= ack_seq {
                self.sent.pop_front();
            } else {
                break;
            }
        }
    }

    fn count(&self) -> u64 {
        self.sent.len() as u64
    }

    fn on_sent(&mut self, seq: u64) {
        self.sent.push_back(seq);
    }

    fn clear_and_last(&mut self) -> Option<u64> {
        let last = self.sent.back().copied();
        self.sent.clear();
        last
    }
}

#[derive(Clone)]
struct PipelineHandle {
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    backend: EncoderBackend,
    agent_cmd_tx: Option<mpsc::UnboundedSender<ControlMsg>>,
    local_force_idr: Arc<AtomicBool>,
    local_monitor: Arc<AtomicU32>,
    game_activity: Arc<crate::game_budget::Activity>,
    live_fps: Arc<AtomicU32>,
    user_cap_kbps: Arc<AtomicU32>,
    init_kbps: u32,
    is_session1_agent: bool,
    cached_display_list: Option<ControlMsg>,
    cached_privacy_state: Option<ControlMsg>,
}

impl PipelineHandle {
    fn request_keyframe(&self) {
        if let Some(ref tx) = self.agent_cmd_tx {
            let _ = tx.send(ControlMsg::RequestKeyframe);
        } else {
            self.local_force_idr.store(true, Ordering::Release);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_or_reuse_shared_pipeline(
    hub: &Arc<HostSessionHub>,
    cfg: &Arc<HostConfig>,
    want_width: u32,
    want_height: u32,
    want_fps: u32,
    init_kbps: u32,
    cap_kbps: u32,
    probe_wan: bool,
    prefer_codec: VideoCodec,
    client_name: &str,
    view_only: bool,
    virtual_display: bool,
) -> std::result::Result<PipelineHandle, String> {
    let _init_guard = hub.pipeline_init_lock.lock().await;
    if virtual_display && !cfg.service_mode {
        return Err("VDD|请先在被控电脑安装并启动 UU Lite Windows 服务。".into());
    }
    {
        let st = hub.state.lock().await;
        if let Some(ref p) = st.pipeline {
            if virtual_display && p._virtual_display.is_none() {
                return Err("VDD|已有会话正在使用屏幕。请取消勾选，或结束已有会话后重试。".into());
            }
            return Ok(PipelineHandle {
                width: p.width,
                height: p.height,
                fps: p.fps,
                codec: p.codec,
                backend: p.backend,
                agent_cmd_tx: p.agent_cmd_tx.clone(),
                local_force_idr: p.local_force_idr.clone(),
                local_monitor: p.local_monitor.clone(),
                game_activity: p.game_activity.clone(),
                live_fps: p.live_fps.clone(),
                user_cap_kbps: p.user_cap_kbps.clone(),
                init_kbps: p.init_kbps,
                is_session1_agent: p.agent_pid != 0,
                cached_display_list: st.last_display_list.clone(),
                cached_privacy_state: st.last_privacy_state.clone(),
            });
        }
    }

    let rival_guard = if cfg.service_mode {
        Some(RivalAgentGuard::suspend_if_needed(want_width, want_height))
    } else {
        None
    };
    let timer_guard = SessionTimerGuard::new();
    let (pipe_cancel_tx, _) = watch::channel(false);

    let local_force_idr = Arc::new(AtomicBool::new(false));
    let local_monitor = Arc::new(AtomicU32::new(u32::MAX));
    let game_activity = crate::game_budget::Activity::new();
    let local_stop = Arc::new(AtomicBool::new(false));

    if cfg.service_mode {
        let banner_name = if view_only {
            format!("{client_name} (观看中)")
        } else {
            client_name.to_string()
        };
        // Always spawn capture-agent with `view_only = false` so a watcher can upgrade live via
        // SetControlMode or a second PC can join as controller with 0ms restart; host.rs enforces
        // strict per-session input gating via `SubscriberEntry.is_controller`.
        let ag = try_start_session1_agent(
            want_width,
            want_height,
            want_fps,
            init_kbps,
            probe_wan,
            prefer_codec,
            false,
            &banner_name,
            virtual_display,
        )
        .await.map_err(|e| if virtual_display { format!("VDD|{e}") } else { e.to_string() })?;
        LAST_SESSION_W.store(ag.width, Ordering::Relaxed);
        LAST_SESSION_H.store(ag.height, Ordering::Relaxed);

        let init_kbps = uu_net::video_rate::startup_kbps(
            init_kbps, ag.fps, probe_wan,
            matches!(ag.backend, EncoderBackend::Nvenc | EncoderBackend::Amf),
        );
        let live_fps = Arc::new(AtomicU32::new(ag.fps.clamp(15, 144)));
        let user_cap_kbps = Arc::new(AtomicU32::new(cap_kbps.clamp(1_500, 60_000)));
        let (ac_tx, mut ac_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let _ = ac_tx.send(ControlMsg::FrameAck { seq: 8 });

        let mut agent_wr = ag.wr;
        let mut ac_cancel = pipe_cancel_tx.subscribe();
        // Dedicated Session-1 input & credit writer with automatic MouseMove/FrameAck coalescing.
        tokio::spawn(async move {
            let mut next_buffered: Option<ControlMsg> = None;
            loop {
                let first = if let Some(m) = next_buffered.take() {
                    m
                } else {
                    tokio::select! {
                        _ = ac_cancel.changed() => {
                            if *ac_cancel.borrow() { break; }
                            continue;
                        }
                        m = ac_rx.recv() => match m {
                            Some(m) => m,
                            None => break,
                        }
                    }
                };
                let to_send = match first {
                    ControlMsg::FrameAck { mut seq } => {
                        while let Ok(peek) = ac_rx.try_recv() {
                            match peek {
                                ControlMsg::FrameAck { seq: nseq } => {
                                    seq = seq.max(nseq);
                                }
                                other => {
                                    next_buffered = Some(other);
                                    break;
                                }
                            }
                        }
                        ControlMsg::FrameAck { seq }
                    }
                    ControlMsg::MouseMove { mut x, mut y } => {
                        while let Ok(peek) = ac_rx.try_recv() {
                            match peek {
                                ControlMsg::MouseMove { x: nx, y: ny } => {
                                    x = nx;
                                    y = ny;
                                }
                                other => {
                                    next_buffered = Some(other);
                                    break;
                                }
                            }
                        }
                        ControlMsg::MouseMove { x, y }
                    }
                    ControlMsg::MouseRelative { mut dx, mut dy } => {
                        while let Ok(peek) = ac_rx.try_recv() {
                            match peek {
                                ControlMsg::MouseRelative { dx: ndx, dy: ndy } => {
                                    dx = dx.saturating_add(ndx);
                                    dy = dy.saturating_add(ndy);
                                }
                                other => {
                                    next_buffered = Some(other);
                                    break;
                                }
                            }
                        }
                        ControlMsg::MouseRelative { dx, dy }
                    }
                    other => other,
                };
                if write_frame(&mut agent_wr, &to_send).await.is_err() {
                    break;
                }
            }
        });

        let handle = PipelineHandle {
            width: ag.width,
            height: ag.height,
            fps: ag.fps,
            codec: ag.codec,
            backend: ag.backend,
            agent_cmd_tx: Some(ac_tx.clone()),
            local_force_idr: local_force_idr.clone(),
            local_monitor: local_monitor.clone(),
            game_activity: game_activity.clone(),
            live_fps: live_fps.clone(),
            user_cap_kbps: user_cap_kbps.clone(),
            init_kbps,
            is_session1_agent: true,
            cached_display_list: None,
            cached_privacy_state: None,
        };

        let pipe = SharedPipeline {
            width: ag.width,
            height: ag.height,
            fps: ag.fps,
            codec: ag.codec,
            backend: ag.backend,
            agent_pid: ag.pid,
            _virtual_display: ag.virtual_display,
            agent_cmd_tx: Some(ac_tx),
            local_force_idr,
            local_monitor,
            game_activity,
            local_stop,
            local_cap_thread: None,
            live_fps,
            user_cap_kbps,
            init_kbps,
            cancel_tx: pipe_cancel_tx.clone(),
            _rival_guard: rival_guard,
            _timer_guard: timer_guard,
        };
        {
            let mut st = hub.state.lock().await;
            st.pipeline = Some(pipe);
        }

        // Single shared hub fan-out task reading from Session-1 capture-agent.
        let mut agent_rd = ag.rd;
        let mut fan_cancel = pipe_cancel_tx.subscribe();
        let hub_fan = hub.clone();
        let cfg_fan = cfg.clone();
        tokio::spawn(async move {
            let mut unexpected_eof = false;
            let mut prev_audio_pkt: Option<Vec<u8>> = None;
            loop {
                tokio::select! {
                    _ = fan_cancel.changed() => {
                        if *fan_cancel.borrow() { break; }
                    }
                    msg = read_frame::<_, AgentMsg>(&mut agent_rd) => {
                        let Ok(msg) = msg else {
                            unexpected_eof = !*fan_cancel.borrow();
                            break;
                        };
                        match msg {
                            AgentMsg::Ready { .. } => {}
                            AgentMsg::AudioDatagram(pkt) => {
                                let is_audio = pkt.len() >= 2 && pkt[0] == b'U' && pkt[1] == b'A';
                                let st = hub_fan.state.lock().await;
                                for sub in &st.subscribers {
                                    if !sub.ready.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    if is_audio && sub.audio_muted.load(Ordering::Relaxed) {
                                        continue;
                                    }
                                    let _ = sub.dgram_conn.send_datagram(pkt.clone().into());
                                    // On lossy WAN links, transmit a 10ms time-delayed redundant copy
                                    // of the previous UA audio packet (~38 KB/s) so random UDP drops
                                    // during high-motion video bursts drop ~7x fewer audio frames!
                                    if is_audio && sub.recent_loss.load(Ordering::Relaxed) {
                                        if let Some(ref prev) = prev_audio_pkt {
                                            let _ = sub.dgram_conn.send_datagram(prev.clone().into());
                                        }
                                    }
                                }
                                if is_audio {
                                    prev_audio_pkt = Some(pkt);
                                }
                            }
                            AgentMsg::Control(cmsg) => {
                                let is_clip = matches!(
                                    cmsg,
                                    ControlMsg::ClipboardText { .. }
                                        | ControlMsg::ClipboardImage { .. }
                                        | ControlMsg::ClipboardFiles { .. }
                                );
                                let is_clip_files =
                                    matches!(cmsg, ControlMsg::ClipboardFiles { .. });
                                let mut st = hub_fan.state.lock().await;
                                match &cmsg {
                                    ControlMsg::DisplayList { displays, .. } => {
                                        update_cached_displays(displays.clone(), 0, 0, 0);
                                        st.last_display_list = Some(cmsg.clone());
                                    }
                                    ControlMsg::PrivacyScreenState { .. } => {
                                        st.last_privacy_state = Some(cmsg.clone());
                                    }
                                    _ => {}
                                }
                                for sub in &st.subscribers {
                                    if !sub.ready.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    if is_clip && !sub.is_controller.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    if is_clip_files
                                        && !sub.clip_files_capable.load(Ordering::Acquire)
                                    {
                                        continue;
                                    }
                                    let _ = sub.ctrl_tx.send(cmsg.clone());
                                }
                            }
                            AgentMsg::Video(pkt) => {
                                let pkt = Arc::new(pkt);
                                let mut st = hub_fan.state.lock().await;
                                let mut need_kf = false;
                                for sub in &st.subscribers {
                                    if !sub.ready.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    if sub.need_idr.load(Ordering::Acquire) {
                                        if !pkt.keyframe {
                                            need_kf = true;
                                            continue;
                                        }
                                        sub.need_idr.store(false, Ordering::Release);
                                    }
                                    match sub.video_tx.try_send((pkt.clone(), Instant::now())) {
                                        Ok(()) => {}
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            sub.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                            sub.need_idr.store(true, Ordering::Release);
                                            need_kf = true;
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => {}
                                    }
                                }
                                let idr_cd = if st.subscribers.len() > 1 {
                                    Duration::from_millis(800)
                                } else {
                                    Duration::from_millis(300)
                                };
                                if need_kf && st.last_idr_req.elapsed() >= idr_cd {
                                    st.last_idr_req = Instant::now();
                                    if let Some(ref p) = st.pipeline {
                                        p.request_keyframe();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if unexpected_eof {
                info!("session-1 capture-agent exited (e.g. local user clicked disconnect); closing all subscribers");
                tokio::spawn(async move {
                    hub_fan.disconnect_all(&cfg_fan, "被控端用户已主动断开远程连接").await;
                });
            }
        });

        return Ok(handle);
    }

    // Standalone interactive --host mode (non-service): OS-thread DesktopStreamPipeline + clipboard fan-out.
    let (init_tx, init_rx) =
        tokio::sync::oneshot::channel::<Result<(u32, u32, u32, VideoCodec, EncoderBackend)>>();
    let (vf_tx, mut vf_rx) = mpsc::channel::<VideoFrame>(4);
    let force_idr_bg = local_force_idr.clone();
    let local_mon_bg = local_monitor.clone();
    let game_bg = game_activity.clone();
    let stop_bg = local_stop.clone();
    let hub_mon = hub.clone();
    let bitrate_bps = init_kbps.saturating_mul(1000);
    let cap_thread = std::thread::spawn(move || {
        input::set_per_monitor_dpi_aware();
        let mut pipe = match DesktopStreamPipeline::new(prefer_codec, want_fps, bitrate_bps) {
            Ok(p) => p,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };
        let (w, h) = pipe.dimensions();
        let ef = if pipe.backend() == EncoderBackend::MfSoftwareH264 {
            want_fps.clamp(15, 60)
        } else {
            want_fps.clamp(15, 144)
        };
        let codec = pipe.codec();
        let backend = pipe.backend();
        if init_tx.send(Ok((w, h, ef, codec, backend))).is_err() {
            return;
        }
        let mut governor = crate::game_budget::Governor::new(game_bg);
        let mut seq: u64 = 0;
        while !stop_bg.load(Ordering::Relaxed) {
            let req_mon = local_mon_bg.swap(u32::MAX, Ordering::AcqRel);
            if req_mon != u32::MAX {
                if let Err(e) = pipe.set_monitor(req_mon) {
                    warn!("in-process monitor switch {req_mon} failed: {e}");
                } else {
                    pipe.force_keyframe();
                    uu_media::display::wake_display_gentle();
                    let dl = ControlMsg::DisplayList {
                        displays: uu_media::display::list_displays(),
                        active_index: pipe.monitor_index(),
                    };
                    if let Ok(mut st) = hub_mon.state.try_lock() {
                        st.last_display_list = Some(dl.clone());
                        for sub in &st.subscribers {
                            if sub.ready.load(Ordering::Acquire) {
                                let _ = sub.ctrl_tx.send(dl.clone());
                            }
                        }
                    }
                }
            }
            let t0 = Instant::now();
            if force_idr_bg.swap(false, Ordering::AcqRel) && seq >= 1 {
                pipe.force_keyframe();
            }
            match pipe.capture_and_encode() {
                Ok(None) => {
                    if t0.elapsed() < Duration::from_millis(1) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    continue;
                }
                Ok(Some(enc)) => {
                    let drained_queued = enc.acq_us == 0 && enc.enc_us == 0;
                    seq += 1;
                    let pkt = VideoFrame {
                        seq,
                        ts_us: now_us(),
                        width: enc.width,
                        height: enc.height,
                        codec: enc.codec,
                        keyframe: enc.keyframe,
                        data: enc.data,
                    };
                    if vf_tx.blocking_send(pkt).is_err() {
                        break;
                    }
                    if drained_queued {
                        continue;
                    }
                }
                Err(e) => {
                    warn!("in-process capture frame error: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            governor.pace(t0, ef);
        }
    });
    let (init_w, init_h, eff_fps, codec, backend) = match init_rx.await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            local_stop.store(true, Ordering::Relaxed);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = cap_thread.join();
            })
            .await;
            return Err(format!("host pipeline init failed: {e}"));
        }
        Err(_) => {
            local_stop.store(true, Ordering::Relaxed);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = cap_thread.join();
            })
            .await;
            return Err("host pipeline thread exited".into());
        }
    };

    let live_fps = Arc::new(AtomicU32::new(eff_fps.clamp(15, 144)));
    let user_cap_kbps = Arc::new(AtomicU32::new(cap_kbps.clamp(1_500, 60_000)));
    let handle = PipelineHandle {
        width: init_w,
        height: init_h,
        fps: eff_fps,
        codec,
        backend,
        agent_cmd_tx: None,
        local_force_idr: local_force_idr.clone(),
        local_monitor: local_monitor.clone(),
        game_activity: game_activity.clone(),
        live_fps: live_fps.clone(),
        user_cap_kbps: user_cap_kbps.clone(),
        init_kbps,
        is_session1_agent: false,
        cached_display_list: None,
        cached_privacy_state: None,
    };
    let pipe = SharedPipeline {
        width: init_w,
        height: init_h,
        fps: eff_fps,
        codec,
        backend,
        agent_pid: 0,
        _virtual_display: None,
        agent_cmd_tx: None,
        local_force_idr,
        local_monitor,
        game_activity,
        local_stop,
        local_cap_thread: Some(cap_thread),
        live_fps,
        user_cap_kbps,
        init_kbps,
        cancel_tx: pipe_cancel_tx.clone(),
        _rival_guard: rival_guard,
        _timer_guard: timer_guard,
    };
    {
        let mut st = hub.state.lock().await;
        st.pipeline = Some(pipe);
    }

    // Shared local clipboard watcher (routes strictly to active controller).
    let mut clip_cancel = pipe_cancel_tx.subscribe();
    let hub_clip = hub.clone();
    tokio::spawn(async move {
        let mut watch = clipboard::Watch::start();
        let mut iv = tokio::time::interval(Duration::from_millis(60));
        loop {
            tokio::select! {
                _ = clip_cancel.changed() => {
                    if *clip_cancel.borrow() { break; }
                }
                _ = iv.tick() => {
                    if !watch.changed() { continue; }
                    let Ok((next, change)) = tokio::task::spawn_blocking(move || {
                        let change = watch.poll(true, true);
                        (watch, change)
                    }).await else { break; };
                    watch = next;
                    if let Some((_, clipboard::Change::Text(text))) = change {
                        let st = hub_clip.state.lock().await;
                        for sub in &st.subscribers {
                            if sub.ready.load(Ordering::Acquire) && sub.is_controller.load(Ordering::Acquire) {
                                let _ = sub.ctrl_tx.send(ControlMsg::ClipboardText { text: text.clone() });
                            }
                        }
                    }
                }
            }
        }
    });

    // Shared video fan-out task for standalone mode.
    let mut fan_cancel = pipe_cancel_tx.subscribe();
    let hub_fan = hub.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = fan_cancel.changed() => {
                    if *fan_cancel.borrow() { break; }
                }
                pkt = vf_rx.recv() => {
                    let Some(pkt) = pkt else { break; };
                    let pkt = Arc::new(pkt);
                    let mut st = hub_fan.state.lock().await;
                    let mut need_kf = false;
                    for sub in &st.subscribers {
                        if !sub.ready.load(Ordering::Acquire) {
                            continue;
                        }
                        if sub.need_idr.load(Ordering::Acquire) {
                            if !pkt.keyframe {
                                need_kf = true;
                                continue;
                            }
                            sub.need_idr.store(false, Ordering::Release);
                        }
                        match sub.video_tx.try_send((pkt.clone(), Instant::now())) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                sub.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                sub.need_idr.store(true, Ordering::Release);
                                need_kf = true;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {}
                        }
                    }
                    let idr_cd = if st.subscribers.len() > 1 {
                        Duration::from_millis(800)
                    } else {
                        Duration::from_millis(300)
                    };
                    if need_kf && st.last_idr_req.elapsed() >= idr_cd {
                        st.last_idr_req = Instant::now();
                        if let Some(ref p) = st.pipeline {
                            p.request_keyframe();
                        }
                    }
                }
            }
        }
    });

    Ok(handle)
}

const ERR_NO_CREDENTIALS_CONFIGURED: &str =
    "对方尚未设置房间共享密钥或访问 PIN（安全保护已拦截空凭据接入，请在「偏好与安全设置」中配置密钥或 PIN）";

/// Validates the room secret (and enforces that at least one of room secret or access PIN is configured)
/// before admitting a `ControlMsg::Hello` handshake.
fn authorize_hello_secret(
    expected_secret: &str,
    access_pin: &str,
    room_token: &str,
) -> Result<(), &'static str> {
    let secret_set = !expected_secret.trim().is_empty();
    let pin_set = !access_pin.trim().is_empty();
    if !secret_set && !pin_set {
        return Err(ERR_NO_CREDENTIALS_CONFIGURED);
    }
    if secret_set {
        let base_tok = room_token.split('|').next().unwrap_or(room_token);
        let ok: bool = base_tok
            .as_bytes()
            .ct_eq(expected_secret.as_bytes())
            .into();
        if !ok {
            return Err("invalid room token");
        }
    }
    Ok(())
}

/// Validates credentials for unprivileged metadata/wallpaper/punch probes (`PunchReq`, `WallpaperReq`, `HostInfoReq`).
/// Always denies when neither room secret nor access PIN is configured; when only PIN is configured,
/// requires the matching PIN in `room_token` (`"<secret>|<pin>"`).
fn authorize_probe_credentials(expected_secret: &str, access_pin: &str, room_token: &str) -> bool {
    let secret_set = !expected_secret.trim().is_empty();
    let pin_set = !access_pin.trim().is_empty();
    let (base_tok, supplied_pin) = match room_token.split_once('|') {
        Some((t, p)) => (t, p),
        None => (room_token, ""),
    };
    if secret_set {
        base_tok
            .as_bytes()
            .ct_eq(expected_secret.as_bytes())
            .into()
    } else if pin_set {
        !supplied_pin.is_empty() && bool::from(supplied_pin.as_bytes().ct_eq(access_pin.as_bytes()))
    } else {
        false
    }
}

async fn handle_connection(
    conn: Connection,
    cfg: Arc<HostConfig>,
    session_id: u64,
    hub: Arc<HostSessionHub>,
    punch_sock: Arc<std::net::UdpSocket>,
    mut host_shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let mut hello: ControlMsg = read_frame(&mut recv).await?;
    if matches!(hello, ControlMsg::PathProbe) {
        // Probe data never enters the capture/control pipeline. Require the
        // standard Hello and all regular authentication on a new stream.
        (send, recv) = crate::link_health::echo_probe(&conn).await?;
        hello = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut recv)).await??;
    }

    let virtual_display = matches!(hello, ControlMsg::VirtualDisplayRequest);
    if virtual_display {
        hello = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut recv)).await??;
        if !matches!(hello, ControlMsg::Hello { .. }) {
            anyhow::bail!("virtual display request requires Hello");
        }
    }
    let (
        client_id,
        client_name,
        view_only,
        want_width,
        want_height,
        want_fps,
        init_kbps,
        cap_kbps,
        prefer_codec,
    ) = match hello {
        ControlMsg::PunchReq {
            room_token,
            peer_addr,
        } => {
            let expected_secret = cfg.room_secret.read().await.clone();
            let need_pin = cfg.access_pin.read().await.clone();
            let auth_ok = authorize_probe_credentials(&expected_secret, &need_pin, &room_token);
            let mut punched = false;
            if auth_ok {
                if let Ok(std::net::SocketAddr::V6(v6)) =
                    peer_addr.trim().parse::<std::net::SocketAddr>()
                {
                    if uu_net::is_global_unicast_ipv6(*v6.ip()) && v6.port() != 0 {
                        let _ = punch_sock.send_to(b"UUPUNCH!", v6);
                        let ps = punch_sock.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(15)).await;
                            let _ = ps.send_to(b"UUPUNCH!", v6);
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            let _ = ps.send_to(b"UUPUNCH!", v6);
                        });
                        info!("host IPv6 punch: sent 3 UDP probes to {v6}");
                        punched = true;
                    }
                }
            }
            let _ = write_frame(&mut send, &ControlMsg::PunchResp { ok: punched }).await;
            finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(600)).await;
            return Ok(());
        }
        ControlMsg::WallpaperReq { room_token } => {
            let expected_secret = cfg.room_secret.read().await.clone();
            let need_pin = cfg.access_pin.read().await.clone();
            let ok = authorize_probe_credentials(&expected_secret, &need_pin, &room_token);
            let service_mode = cfg.service_mode;
            let jpeg = if ok {
                tokio::task::spawn_blocking(move || {
                    if service_mode && uu_media::wallpaper::is_wallpaper_engine_running() {
                        // The interactive session supplies monitor positions. Only decoded
                        // wallpaper files contribute pixels to the v4 preview.
                        let path = uu_media::wallpaper::default_wallpaper_cache_path();
                        let recent = || uu_media::wallpaper::read_cached_wallpaper_jpeg(
                            &path, Duration::from_secs(5),
                        );
                        if let Some(jpeg) = recent() {
                            return jpeg;
                        }
                        if crate::capture_agent::run_wallpaper_snapshot_in_user_session(4000) {
                            if let Some(jpeg) = recent() { return jpeg; }
                        }
                    }
                    uu_media::wallpaper::read_desktop_wallpaper_jpeg(1920, 1080).unwrap_or_default()
                })
                .await
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            let _ = write_frame(&mut send, &ControlMsg::WallpaperResp { jpeg }).await;
            finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(1800)).await;
            return Ok(());
        }
        ControlMsg::HostInfoReq { room_token } => {
            let expected_secret = cfg.room_secret.read().await.clone();
            let need_pin = cfg.access_pin.read().await.clone();
            let ok = authorize_probe_credentials(&expected_secret, &need_pin, &room_token);
            if ok {
                let active_n = hub.subscriber_count().await;
                let pin_req = !need_pin.trim().is_empty();
                let hn = cfg.host_name.read().await.clone();
                let qp = cfg.listen_port;
                let info = tokio::task::spawn_blocking(move || {
                    collect_local_host_info(&hn, qp, active_n, pin_req)
                })
                .await
                .unwrap_or_default();
                let extra = tokio::task::spawn_blocking(|| {
                    let (cpu_model, gpu_names, total_ram_mb, motherboard) =
                        uu_media::privacy::query_hardware_specs();
                    uu_proto::HostHardwareExtra {
                        cpu_model,
                        gpu_names,
                        total_ram_mb,
                        motherboard,
                    }
                })
                .await
                .unwrap_or_default();
                let _ = write_frame(&mut send, &ControlMsg::HostInfoResp(info)).await;
                let _ = write_frame(&mut send, &ControlMsg::HostHardwareExtra(extra)).await;
            } else {
                let reason = if expected_secret.trim().is_empty() && need_pin.trim().is_empty() {
                    ERR_NO_CREDENTIALS_CONFIGURED
                } else {
                    "invalid room token"
                };
                let _ = write_frame(
                    &mut send,
                    &ControlMsg::Reject {
                        reason: reason.into(),
                    },
                )
                .await;
            }
            finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(1000)).await;
            return Ok(());
        }
        ControlMsg::Hello {
            room_token,
            client_id,
            client_name,
            view_only,
            want_width,
            want_height,
            want_fps,
            want_kbps,
            prefer_codec,
            ..
        } => {
            let expected_secret = cfg.room_secret.read().await.clone();
            let need_pin = cfg.access_pin.read().await.clone();
            let (_, supplied_pin) = match room_token.split_once('|') {
                Some((t, p)) => (t, p),
                None => (room_token.as_str(), ""),
            };
            if let Err(reason) = authorize_hello_secret(&expected_secret, &need_pin, &room_token) {
                let _ = write_frame(
                    &mut send,
                    &ControlMsg::Reject {
                        reason: reason.into(),
                    },
                )
                .await;
                finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
                return Ok(());
            }
            if !cfg.controllable.load(Ordering::Acquire) {
                let _ = write_frame(
                    &mut send,
                    &ControlMsg::Reject {
                        reason: "对方已关闭允许远程控制".into(),
                    },
                )
                .await;
                finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
                return Ok(());
            }
            if cfg.service_mode && !cfg.allow_bg_control.load(Ordering::Acquire) {
                let last_ui = cfg.ui_last_seen_ms.load(Ordering::Acquire);
                let now_ms = now_us() / 1000;
                let ui_alive = (last_ui > 0 && now_ms.saturating_sub(last_ui) <= 25_000)
                    || has_live_user_uulite_process();
                if !ui_alive {
                    let _ = write_frame(
                        &mut send,
                        &ControlMsg::Reject {
                            reason: "对方未运行 UU Lite（未检测到托盘运行，且未启用退出后后台被控）".into(),
                        },
                    )
                    .await;
                    finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
                    return Ok(());
                }
            }
            if !need_pin.trim().is_empty() {
                let pin_ok: bool = supplied_pin.as_bytes().ct_eq(need_pin.as_bytes()).into();
                if !pin_ok {
                    let _ = write_frame(
                        &mut send,
                        &ControlMsg::Reject {
                            reason: "PIN_REQUIRED".into(),
                        },
                    )
                    .await;
                    finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
                    return Ok(());
                }
            }
            let init_rtt = conn.rtt();
            let is_wan = init_rtt >= Duration::from_millis(16);
            let is_high_rtt = init_rtt >= Duration::from_millis(55);
            let cap_kbps = if want_kbps == 0 {
                if is_wan { 24_000 } else { 35_000 }
            } else {
                want_kbps.clamp(800, 60_000)
            };
            let init_kbps = if is_high_rtt {
                cap_kbps.min(5_500)
            } else if is_wan {
                // Start WAN at 14M so QSV configures the encoder at the stable 2K60 point
                // immediately (runtime ABR cannot change QSV bitrate without a 1.2s rebuild).
                cap_kbps.min(14_000)
            } else {
                cap_kbps
            };
            (
                client_id.trim().to_string(),
                client_name,
                view_only,
                want_width,
                want_height,
                want_fps.clamp(15, 144),
                init_kbps,
                cap_kbps,
                prefer_codec,
            )
        }
        _ => {
            let _ = write_frame(
                &mut send,
                &ControlMsg::Reject {
                    reason: "expected Hello".into(),
                },
            )
            .await;
            finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
            return Ok(());
        }
    };

    // Atomically enforce strict single-controller / concurrent multi-watcher admission AND
    // register this subscriber in `hub.state` before cancelling any stale session from the same PC
    // (prevents races where cancelling an old session temporarily empties `subscribers`).
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let (sub_video_tx, mut sub_video_rx) = mpsc::channel::<(Arc<VideoFrame>, Instant)>(6);
    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let sub_ready = Arc::new(AtomicBool::new(false));
    let sub_need_idr = Arc::new(AtomicBool::new(true));
    let session_is_controller = Arc::new(AtomicBool::new(false));
    let sub_audio_muted = Arc::new(AtomicBool::new(false));
    let sub_acked_seq = Arc::new(AtomicU64::new(0));
    let sub_dropped_frames = Arc::new(AtomicU32::new(0));
    let sub_abr_ceil_kbps = Arc::new(AtomicU32::new(0));
    let peer_clip_files_capable = Arc::new(AtomicBool::new(false));
    let sub_recent_loss = Arc::new(AtomicBool::new(false));
    let init_rtt_ms = conn.rtt().as_millis().clamp(4, 200) as u64;
    let in_flight_win = Arc::new(AtomicU64::new(compute_max_in_flight(
        init_rtt_ms,
        init_rtt_ms,
        want_fps,
    )));

    let (holder_now, total_subs) = {
        let mut st = hub.state.lock().await;
        let active_n = st.subscribers.len();
        match st
            .lock
            .admit(session_id, &client_id, &client_name, !view_only, active_n)
        {
            AdmitDecision::DenyBusy { holder } => {
                drop(st);
                info!(
                    "host guard: rejected second controller '{}' (sid={}) — '{}' already holds control",
                    client_name, session_id, holder
                );
                let _ = write_frame(
                    &mut send,
                    &ControlMsg::Reject {
                        reason: format!("CONTROLLER_BUSY|{holder}"),
                    },
                )
                .await;
                finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(1000)).await;
                return Ok(());
            }
            AdmitDecision::DenyFull => {
                drop(st);
                let _ = write_frame(
                    &mut send,
                    &ControlMsg::Reject {
                        reason: format!(
                            "当前连接人数已达上限（最多 {} 路并发观看）",
                            MAX_CONCURRENT_SUBSCRIBERS
                        ),
                    },
                )
                .await;
                finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
                return Ok(());
            }
            AdmitDecision::AllowControl { replace_session } => {
                session_is_controller.store(true, Ordering::Release);
                if let Some(old_sid) = replace_session {
                    info!(
                        "host hub: same machine '{}' reconnected (sid={} replacing stale sid={})",
                        client_name, session_id, old_sid
                    );
                    for sub in &st.subscribers {
                        if sub.session_id == old_sid {
                            sub.is_controller.store(false, Ordering::Release);
                            let _ = sub.cancel_tx.send(true);
                        }
                    }
                }
            }
            AdmitDecision::AllowWatch => {
                session_is_controller.store(false, Ordering::Release);
            }
        }
        st.subscribers.push(SubscriberEntry {
            session_id,
            client_name: client_name.clone(),
            video_tx: sub_video_tx,
            ctrl_tx: ctrl_out_tx.clone(),
            dgram_conn: conn.clone(),
            cancel_tx: cancel_tx.clone(),
            ready: sub_ready.clone(),
            need_idr: sub_need_idr.clone(),
            is_controller: session_is_controller.clone(),
            audio_muted: sub_audio_muted.clone(),
            acked_seq: sub_acked_seq.clone(),
            in_flight_win: in_flight_win.clone(),
            dropped_frames: sub_dropped_frames.clone(),
            abr_ceil_kbps: sub_abr_ceil_kbps.clone(),
            clip_files_capable: peer_clip_files_capable.clone(),
            recent_loss: sub_recent_loss.clone(),
        });
        (st.lock.holder_name(), st.subscribers.len())
    };
    let _ = holder_now;

    // Start (or instantaneously reuse) the single shared GPU capture+encode pipeline.
    let pipe = match start_or_reuse_shared_pipeline(
        &hub,
        &cfg,
        want_width,
        want_height,
        want_fps,
        init_kbps,
        cap_kbps,
        (18..55).contains(&init_rtt_ms) && want_fps <= 60,
        prefer_codec,
        &client_name,
        view_only,
        virtual_display,
    )
    .await
    {
        Ok(p) => p,
        Err(reason) => {
            hub.remove_subscriber(session_id, &cfg).await;
            let _ = write_frame(&mut send, &ControlMsg::Reject { reason }).await;
            finish_and_wait_peer_close(&conn, &mut send, Duration::from_millis(800)).await;
            return Ok(());
        }
    };
    // Push full live controller + watchers summary to both `/state` UI and Session-1 floating banner.
    hub.sync_session_status(&cfg).await;

    let welcome_host = cfg.host_name.read().await.clone();
    if let Err(e) = write_frame(
        &mut send,
        &ControlMsg::Welcome {
            host_name: welcome_host,
            width: pipe.width,
            height: pipe.height,
            fps: pipe.fps,
            codec: pipe.codec,
            backend: pipe.backend,
        },
    )
    .await
    {
        hub.remove_subscriber(session_id, &cfg).await;
        return Err(e);
    }

    let mut video_tx = match conn.open_uni().await {
        Ok(s) => s,
        Err(e) => {
            hub.remove_subscriber(session_id, &cfg).await;
            return Err(e.into());
        }
    };
    let _ = send.set_priority(10);
    let _ = video_tx.set_priority(0);

    // Push cached DisplayList / PrivacyScreenState to late-joining watchers before opening fan-out.
    if let Some(ref dl) = pipe.cached_display_list {
        let _ = ctrl_out_tx.send(dl.clone());
    }
    if let Some(ref ps) = pipe.cached_privacy_state {
        let _ = ctrl_out_tx.send(ps.clone());
    }

    // Mark subscriber ready and request a fresh IDR so new watchers render within ~16ms.
    sub_ready.store(true, Ordering::Release);
    pipe.request_keyframe();

    info!(
        "session {} started for '{}' (mode={}, subs={}, {}x{}@{}fps, init={}kbps cap={}kbps, codec={:?}, backend={:?}, session1_agent={})",
        session_id,
        client_name,
        if session_is_controller.load(Ordering::Acquire) { "CONTROL" } else { "WATCH" },
        total_subs,
        pipe.width,
        pipe.height,
        pipe.fps,
        pipe.init_kbps,
        cap_kbps,
        pipe.codec,
        pipe.backend,
        pipe.is_session1_agent
    );

    // Outgoing control writer task for this subscriber.
    let mut ctrl_writer_cancel = cancel_tx.subscribe();
    let ctrl_writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = ctrl_writer_cancel.changed() => {
                    if *ctrl_writer_cancel.borrow() { break; }
                }
                msg = ctrl_out_rx.recv() => {
                    let Some(msg) = msg else { break; };
                    if write_frame(&mut send, &msg).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let (ack_tx, mut ack_rx) = watch::channel::<u64>(0);
    let vid_ack_tx = ack_tx.clone();
    let conn_vid = conn.clone();
    let vid_live_fps = pipe.live_fps.clone();
    let vid_cap_kbps = pipe.user_cap_kbps.clone();
    let vid_win = in_flight_win.clone();
    let vid_acked_seq = sub_acked_seq.clone();
    let vid_dropped = sub_dropped_frames.clone();
    let vid_abr_ceil = sub_abr_ceil_kbps.clone();
    let vid_abr_tx = pipe.agent_cmd_tx.clone();
    let vid_hub = hub.clone();
    let vid_sid = session_id;
    let vid_init_kbps = pipe.init_kbps;
    // QSV ignores runtime bitrate changes and needs a ~1.2s whole-pipeline rebuild to apply a
    // new one: keep QSV bitrate steady during normal ABR ticks instead of spamming ineffective
    // `SetStreamParams` updates every 500ms (still honors explicit HUD changes & severe congestion).
    let vid_hold_qsv_bitrate = pipe.backend == EncoderBackend::QuickSync;
    let peer_fec_capable = Arc::new(AtomicBool::new(false));
    let vid_fec_capable = peer_fec_capable.clone();
    let vid_recent_loss = sub_recent_loss.clone();
    let vid_local_idr = pipe.local_force_idr.clone();
    let mut vid_send_cancel = cancel_tx.subscribe();

    // Per-subscriber video pacing, credit window, adaptive RS-FEC datagrams, and delivery-rate ABR task.
    let video_task = tokio::spawn(async move {
        // Hold 1ms Windows multimedia timer resolution for the duration of an active video
        // session so Session-0 service mode never suffers 15.6ms timer-wheel quantization in
        // Quinn's QUIC pacer or frame pacing sleeps!
        #[cfg(windows)]
        struct HostTimerPeriodGuard;
        #[cfg(windows)]
        impl HostTimerPeriodGuard {
            fn new() -> Self {
                #[link(name = "winmm")]
                extern "system" {
                    fn timeBeginPeriod(uPeriod: u32) -> u32;
                }
                unsafe {
                    let _ = timeBeginPeriod(1);
                }
                Self
            }
        }
        #[cfg(windows)]
        impl Drop for HostTimerPeriodGuard {
            fn drop(&mut self) {
                #[link(name = "winmm")]
                extern "system" {
                    fn timeEndPeriod(uPeriod: u32) -> u32;
                }
                unsafe {
                    let _ = timeEndPeriod(1);
                }
            }
        }
        #[cfg(windows)]
        let _host_timer_guard = HostTimerPeriodGuard::new();

        let init_rtt = conn_vid.rtt().as_millis().clamp(4, 200) as u64;
        let mut cur_bucket_min = init_rtt;
        let mut prev_bucket_min = init_rtt;
        let mut bucket_ts = Instant::now();
        let mut last_cap_kbps = vid_cap_kbps.load(Ordering::Relaxed).clamp(800, 60_000);
        let mut last_abr_fps = vid_live_fps.load(Ordering::Relaxed).clamp(15, 144);
        let mut live_kbps = vid_init_kbps.clamp(800, 60_000);
        let mut safe_ceil_kbps = last_cap_kbps;
        let mut ceil_hold_until = Instant::now();
        let mut abr_win_ts = Instant::now();
        let mut abr_frames: u32 = 0;
        let mut abr_bytes: u64 = 0;
        let mut abr_clean_ticks: u32 = 0;
        let mut ceil_probe_ticks: u32 = 0;
        let mut queue_streak: u8 = 0;
        let mut qsv_severe_streak: u8 = 0;
        let mut watcher_local_ceil: u32 = 0;
        let mut watcher_clean_ticks: u32 = 0;
        let mut watcher_pressure_ticks = 0u8;
        let mut loss_pct_ema: f32 = 0.0;
        let mut outage = uu_net::video_rate::Outage::default();
        let mut burst_guard = uu_net::video_rate::BurstGuard::default();
        let mut weak_link = uu_net::video_rate::WeakLink::default();
        let mut fec_loss_pct: u32 = 0;
        let mut fec_loss_streak: u8 = 0;
        let mut fec_clean_ticks: u32 = 0;
        let mut fec_bloat_streak: u8 = 0;
        let mut log_fec_frames: u64 = 0;
        let init_qstats = conn_vid.stats();
        let mut prev_lost_pkts = init_qstats.path.lost_packets;
        let mut prev_tx_dgrams = init_qstats.udp_tx.datagrams;
        let mut prev_tx_bytes = init_qstats.udp_tx.bytes;
        let mut prev_lost_bytes = init_qstats.path.lost_bytes;
        let mut log_win = Instant::now();
        let mut log_frames: u64 = 0;
        let mut log_q_ms_sum: u64 = 0;
        let mut log_q_ms_max: u64 = 0;
        let mut queue_max_ms = 0u64;
        let mut ack_max_ms = 0u64;
        let mut send_max_ms = 0u64;
        let mut first_seq_seen = false;
        let mut reliable_barrier_seq: u64 = 0;
        let mut last_reliable_seq: u64 = 0;
        let mut in_flight_wait_ms: u64 = 0;
        let mut in_flight = InFlightSeqWindow::default();
        let mut resync_since: Option<Instant> = None;
        let mut last_timeout_idr: Option<Instant> = None;
        let mut silence = crate::link_health::RxSilence::new(
            conn_vid.stats().udp_rx.datagrams, Instant::now(),
        );
        loop {
            // Capture can itself be waiting for credit. Waiting for another
            // packet before arming the timeout adds a second, hidden stall.
            let window = vid_win.load(Ordering::Relaxed).max(1);
            in_flight.on_ack(*ack_rx.borrow_and_update());
            if in_flight.count() >= window {
                let since = Instant::now();
                let rtt = conn_vid.rtt().as_millis() as u64;
                let (early, normal) = uu_net::video_rate::credit_deadlines(rtt);
                let mut deadline = if vid_fec_capable.load(Ordering::Acquire) { early } else { normal };
                while in_flight.count() >= window {
                    tokio::select! {
                        _ = vid_send_cancel.changed() => return,
                        res = ack_rx.changed() => {
                            if res.is_err() { return; }
                            in_flight.on_ack(*ack_rx.borrow_and_update());
                        }
                        _ = tokio::time::sleep_until((since + Duration::from_millis(deadline)).into()) => {
                            in_flight.on_ack(*ack_rx.borrow_and_update());
                            if in_flight.count() < window { break; }
                            let stats = conn_vid.stats();
                            let severe = uu_net::video_rate::severe_burst(
                                stats.udp_tx.datagrams.saturating_sub(prev_tx_dgrams),
                                stats.path.lost_packets.saturating_sub(prev_lost_pkts),
                            );
                            if !severe && deadline < normal {
                                deadline = normal;
                                continue;
                            }
                            let silent = silence.observe(stats.udp_rx.datagrams, Instant::now());
                            // The far end has stopped responding even to transport probes.
                            // Avoid generating a chain of full IDRs into a frozen queue.
                            // Recheck at 100ms, wake immediately on ACK, keep a bounded
                            // fallback and never hold shared capture for a second viewer.
                            if silent >= Duration::from_secs(2) && deadline < 1500
                                && vid_hub.state.lock().await.subscribers.len() == 1
                            {
                                deadline = (deadline + 100).min(1500);
                                continue;
                            }
                            if let Some(seq) = in_flight.clear_and_last() {
                                // Advance capture credit only, never invent a receiver ACK.
                                vid_acked_seq.fetch_max(seq, Ordering::Release);
                                reliable_barrier_seq = 0;
                                let idr_allowed = last_timeout_idr
                                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(1200));
                                if idr_allowed {
                                    last_timeout_idr = Some(Instant::now());
                                    resync_since = Some(Instant::now());
                                }
                                if let Some(ref tx) = vid_abr_tx {
                                    let (permit, driver) = {
                                        let hub = vid_hub.state.lock().await;
                                        (hub.effective_permit(), hub.is_abr_driver(vid_sid))
                                    };
                                    if driver && severe && !vid_hold_qsv_bitrate && vid_fec_capable.load(Ordering::Acquire) {
                                        let rescue = uu_net::video_rate::rescue_rate(
                                            live_kbps, vid_live_fps.load(Ordering::Relaxed),
                                            stats.udp_tx.datagrams.saturating_sub(prev_tx_dgrams),
                                            stats.path.lost_packets.saturating_sub(prev_lost_pkts),
                                        );
                                        if rescue < live_kbps {
                                            live_kbps = rescue;
                                            let _ = tx.send(ControlMsg::SetStreamParams {
                                                width: u32::MAX, height: u32::MAX, fps: 0,
                                                kbps: rescue, quality_mode: u8::MAX,
                                            });
                                        }
                                    }
                                    if idr_allowed {
                                        let _ = tx.send(ControlMsg::RequestKeyframe);
                                    }
                                    let _ = tx.send(ControlMsg::FrameAck { seq: permit });
                                } else if idr_allowed {
                                    vid_local_idr.store(true, Ordering::Release);
                                }
                                if idr_allowed {
                                    warn!("host video (sid={}): ACK timeout ({}ms, rtt={}ms severe={} rx_silent_ms={}), requesting fresh IDR",
                                        vid_sid, deadline, rtt, severe, silent.as_millis());
                                }
                            }
                            break;
                        }
                    }
                }
                let waited = since.elapsed().as_millis() as u64;
                ack_max_ms = ack_max_ms.max(waited);
                // The old check was after dequeue. Do not interpret the time
                // until the next normal capture as extra backpressure.
                let frame_ms = 1000 / u64::from(vid_live_fps.load(Ordering::Relaxed).clamp(15, 144));
                in_flight_wait_ms = in_flight_wait_ms.saturating_add(waited.saturating_sub(frame_ms));
            }
            let (pkt, queued_at) = tokio::select! {
                _ = vid_send_cancel.changed() => {
                    if *vid_send_cancel.borrow() { break; }
                    continue;
                }
                v = sub_video_rx.recv() => match v {
                    Some(p) => p,
                    None => break,
                }
            };
            if let Some(since) = resync_since {
                if !pkt.keyframe || queued_at < since {
                    // Dependent frames cannot be used after skipping old data.
                    // Release each discarded credit even if the encoder defers the IDR.
                    vid_acked_seq.fetch_max(pkt.seq, Ordering::Release);
                    let retry = since.elapsed() >= Duration::from_millis(300);
                    if let Some(ref tx) = vid_abr_tx {
                        let permit = vid_hub.state.lock().await.effective_permit();
                        let _ = tx.send(ControlMsg::FrameAck { seq: permit });
                        if retry { let _ = tx.send(ControlMsg::RequestKeyframe); }
                    } else if retry {
                        vid_local_idr.store(true, Ordering::Release);
                    }
                    if retry { resync_since = Some(Instant::now()); }
                    continue;
                }
                resync_since = None;
                // The new IDR starts an independent GOP. A late ACK for the
                // abandoned stream must not block the FEC recovery keyframe.
                last_reliable_seq = 0;
            }
            queue_max_ms = queue_max_ms.max(queued_at.elapsed().as_millis() as u64);
            // CRITICAL for mid-stream watchers: initialize local ACK baseline from the first
            // frame seq received so joining at seq=5000 starts clean.
            if !first_seq_seen {
                first_seq_seen = true;
                let init_ack = pkt.seq.saturating_sub(1);
                vid_ack_tx.send_replace(init_ack);
                vid_acked_seq.store(init_ack, Ordering::Release);
            }

            let cur_rtt_ms = conn_vid.rtt().as_millis().clamp(2, 400) as u64;
            // Use 25s min-RTT buckets (25-50s memory) so standing bufferbloat never drifts
            // `min_rtt_ms` upward after 10s and blinds ABR to EasyTier/WAN queue latency.
            if bucket_ts.elapsed() >= Duration::from_secs(25) {
                prev_bucket_min = cur_bucket_min;
                cur_bucket_min = cur_rtt_ms.min(200);
                bucket_ts = Instant::now();
            } else {
                cur_bucket_min = cur_bucket_min.min(cur_rtt_ms.min(200));
            }
            let min_rtt_ms = cur_bucket_min.min(prev_bucket_min).max(2);

            let cur_fps = vid_live_fps.load(Ordering::Relaxed).clamp(15, 144);
            let max_in_flight = compute_max_in_flight(min_rtt_ms, cur_rtt_ms, cur_fps);
            let prev_win = vid_win.swap(max_in_flight, Ordering::Relaxed);
            if max_in_flight > prev_win {
                let permit = vid_hub.state.lock().await.effective_permit();
                if let Some(ref tx) = vid_abr_tx {
                    let _ = tx.send(ControlMsg::FrameAck { seq: permit });
                }
            }

            abr_frames = abr_frames.saturating_add(1);
            abr_bytes = abr_bytes.saturating_add(pkt.data.len() as u64);

            let ipc_q_ms = now_us().saturating_sub(pkt.ts_us) / 1000;
            log_frames = log_frames.saturating_add(1);
            log_q_ms_sum = log_q_ms_sum.saturating_add(ipc_q_ms);
            log_q_ms_max = log_q_ms_max.max(ipc_q_ms);

            let abr_el = abr_win_ts.elapsed();
            let adaptive_wan = min_rtt_ms >= 18 && !vid_hold_qsv_bitrate
                && vid_fec_capable.load(Ordering::Acquire);
            let abr_due = abr_el >= Duration::from_millis(500)
                || (adaptive_wan && burst_guard.sample_due(abr_el.as_millis() as u64, || {
                    let stats = conn_vid.stats();
                    (
                        stats.udp_tx.datagrams.saturating_sub(prev_tx_dgrams),
                        stats.path.lost_packets.saturating_sub(prev_lost_pkts),
                    )
                }));
            if abr_due {
                let (is_driver, watcher_ceil) = {
                    let st = vid_hub.state.lock().await;
                    (st.is_abr_driver(vid_sid), st.watcher_abr_ceiling())
                };
                let drops_delta = vid_dropped.swap(0, Ordering::Relaxed);
                let qstats = conn_vid.stats();
                let lost_delta = qstats.path.lost_packets.saturating_sub(prev_lost_pkts);
                let tx_delta = qstats.udp_tx.datagrams.saturating_sub(prev_tx_dgrams);
                let wire_bytes = qstats.udp_tx.bytes.saturating_sub(prev_tx_bytes);
                let lost_bytes = qstats.path.lost_bytes.saturating_sub(prev_lost_bytes);
                prev_tx_bytes = qstats.udp_tx.bytes;
                prev_lost_bytes = qstats.path.lost_bytes;
                prev_lost_pkts = qstats.path.lost_packets;
                prev_tx_dgrams = qstats.udp_tx.datagrams;
                let loss_pct = if tx_delta > 0 {
                    (lost_delta.saturating_mul(100)) / tx_delta
                } else {
                    0
                };
                let el_ms = abr_el.as_millis().max(1) as u64;
                let tx_kbps = ((abr_bytes.saturating_mul(8)) / el_ms) as u32;
                outage.observe(tx_delta, lost_delta);
                outage.measure(wire_bytes, lost_bytes, el_ms, live_kbps);
                let rtt_infl = cur_rtt_ms.saturating_sub(min_rtt_ms);
                let queue_thresh = if min_rtt_ms < 25 {
                    14
                } else {
                    (min_rtt_ms * 35 / 100).clamp(22, 36)
                };
                let cong_rtt_thresh = queue_thresh.saturating_add(12);
                let real_loss = lost_delta >= 2 && (lost_delta >= 4 || loss_pct >= 2);
                // Smooth loss EMA (fast attack on cross-ISP drops, gradual decay on clean ticks).
                if loss_pct > 0 {
                    loss_pct_ema = (loss_pct_ema * 0.55 + (loss_pct as f32) * 0.45).min(35.0);
                } else {
                    loss_pct_ema *= 0.78;
                }
                // Distinguish TRUE bandwidth congestion (baseline-scaled queue inflation or >=30% collapse)
                // from cross-ISP evening random UDP drops (e.g. Mobile<->Telecom 10-20% loss @ 60-80ms).
                let congestion_loss = real_loss && (rtt_infl >= cong_rtt_thresh || loss_pct >= 30);
                let random_isp_loss = real_loss && !congestion_loss;

                // Detect true uplink saturation via credit-window backpressure (`in_flight_wait_ms`):
                // react early (>= 80ms / 500ms) so ABR settles at the link's true clean capacity
                // before standing bufferbloat adds 100ms+ of mouse-to-photon lag.
                let backpressure_congested = in_flight_wait_ms >= 80 && abr_frames >= 3;
                let backpressure_busy = in_flight_wait_ms >= 20;
                weak_link.observe(min_rtt_ms, loss_pct, lost_delta, backpressure_congested);
                // Engage adaptive GF(256) RS-FEC over paced QUIC Datagrams whenever real UDP loss >= 4%.
                // CRITICAL: Do NOT kill FEC on a +22ms jitter bump! On a 10% loss link, turning FEC off
                // dumps 11-packet 2K frames onto the reliable QUIC stream where 69% of frames stall 1-3 RTTs,
                // which inflates RTT further and creates a permanent reliable-stream HoL death spiral!
                // Only back off FEC if extreme sustained queue bloat (>= queue_thresh + 55ms for >= 2s) persists.
                if vid_fec_capable.load(Ordering::Acquire) {
                    let extreme_bloat = fec_loss_pct >= 4
                        && rtt_infl >= queue_thresh.saturating_add(55)
                        && abr_frames >= 2;
                    if extreme_bloat {
                        fec_bloat_streak = fec_bloat_streak.saturating_add(1);
                    } else {
                        fec_bloat_streak = 0;
                    }
                    if fec_bloat_streak >= 4 {
                        fec_loss_streak = 0;
                        fec_loss_pct = 0;
                        fec_clean_ticks = 0;
                        fec_bloat_streak = 0;
                    } else if (weak_link.sustained_drops() || (fec_loss_pct == 4 && lost_delta > 0)
                        || (adaptive_wan && cur_fps <= 60 && lost_delta >= 5 && loss_pct == 3))
                        && loss_pct < 4 && loss_pct_ema < 4.0
                    {
                        // Even 1% packet loss frequently blocks a 20-packet reliable frame.
                        // Use light parity after two active windows, with the same handoff barrier.
                        if fec_loss_pct < 4 && last_reliable_seq > *ack_rx.borrow() {
                            reliable_barrier_seq = reliable_barrier_seq.max(last_reliable_seq);
                        }
                        fec_loss_pct = 4;
                        fec_clean_ticks = 0;
                    } else if (loss_pct >= 4 && lost_delta >= 3) || loss_pct_ema >= 4.0 {
                        fec_loss_streak = fec_loss_streak.saturating_add(1);
                        fec_clean_ticks = 0;
                        let fast_trigger = lost_delta >= 5
                            && (loss_pct >= 8 || (adaptive_wan && cur_fps <= 60 && loss_pct >= 4));
                        if fec_loss_pct >= 4 || fast_trigger || fec_loss_streak >= 2 {
                            let was_off = fec_loss_pct < 4;
                            let target_p = (loss_pct_ema.ceil() as u32)
                                .max(loss_pct.min(28) as u32)
                                .clamp(6, 28);
                            fec_loss_pct = target_p;
                            if was_off && last_reliable_seq > *ack_rx.borrow() {
                                reliable_barrier_seq = reliable_barrier_seq.max(last_reliable_seq);
                            }
                        }
                    } else {
                        fec_loss_streak = 0;
                        if fec_loss_pct > 0 {
                            fec_clean_ticks = fec_clean_ticks.saturating_add(1);
                            if fec_clean_ticks >= 8 || (loss_pct_ema < 2.0
                                && (fec_loss_pct != 4 || fec_clean_ticks >= 3))
                            {
                                fec_loss_pct = 0;
                                fec_clean_ticks = 0;
                            } else {
                                fec_loss_pct = (loss_pct_ema.ceil() as u32).clamp(4, fec_loss_pct);
                            }
                        }
                    }
                } else {
                    fec_loss_streak = 0;
                    fec_loss_pct = 0;
                    fec_bloat_streak = 0;
                }
                if adaptive_wan {
                    fec_loss_pct = burst_guard.observe(
                        wire_bytes, lost_bytes, el_ms, cur_fps, fec_loss_pct,
                    );
                }
                vid_recent_loss.store(
                    fec_loss_pct >= 4 || loss_pct >= 2 || lost_delta >= 4,
                    Ordering::Relaxed,
                );
                let raw_queue = rtt_infl >= queue_thresh && abr_frames >= 2;
                if raw_queue {
                    queue_streak = queue_streak.saturating_add(1);
                } else {
                    queue_streak = 0;
                }
                // Mild RTT bump waits 2 ticks (1s) to ignore EasyTier/wireless jitter, while a severe
                // queue spike reacts IMMEDIATELY on tick 1!
                let severe_queue = rtt_infl >= queue_thresh.saturating_add(18) && abr_frames >= 2;
                let early_queue = severe_queue || queue_streak >= 2;

                if !is_driver {
                    // Secondary co-watcher (e.g. 5G phone watching alongside a 20Mbps PC): ONLY
                    // lower the shared ceiling on ACTUAL queue drops or congested packet loss — NEVER on
                    // flat-RTT random ISP drops or minor wireless RTT jitter!
                    let raw_cap = vid_cap_kbps.load(Ordering::Relaxed).clamp(800, 60_000);
                    // A transient stall on one observer should not throttle the controller.
                    // Give it one ABR interval to recover, unless it already lost a full queue.
                    watcher_pressure_ticks = if drops_delta > 0 || congestion_loss {
                        watcher_pressure_ticks.saturating_add(1)
                    } else {
                        0
                    };
                    let floor = raw_cap.min(2_400);
                    if watcher_pressure_ticks >= 2 || drops_delta >= 6 {
                        watcher_clean_ticks = 0;
                        let cur_base = if watcher_local_ceil > 0 {
                            watcher_local_ceil
                        } else {
                            raw_cap
                        };
                        let stepped = (cur_base * 82 / 100).max(floor);
                        let est = if drops_delta >= 1 && tx_kbps >= 1_200 {
                            (tx_kbps * 90 / 100).clamp(floor, raw_cap).min(stepped)
                        } else if tx_kbps >= (cur_base * 65 / 100) {
                            (tx_kbps * 90 / 100).clamp(floor, raw_cap)
                        } else {
                            stepped
                        };
                        watcher_local_ceil = est.clamp(floor, raw_cap);
                        vid_abr_ceil.store(watcher_local_ceil, Ordering::Relaxed);
                    } else if watcher_pressure_ticks == 0 && watcher_local_ceil > 0
                        && rtt_infl <= 14
                        && lost_delta == 0
                        && abr_frames >= 2
                    {
                        watcher_clean_ticks = watcher_clean_ticks.saturating_add(1);
                        if watcher_clean_ticks >= 3 {
                            watcher_clean_ticks = 0;
                            let next_w = watcher_local_ceil.saturating_add(900);
                            if next_w >= raw_cap {
                                watcher_local_ceil = 0;
                                vid_abr_ceil.store(0, Ordering::Relaxed);
                            } else {
                                watcher_local_ceil = next_w;
                                vid_abr_ceil.store(watcher_local_ceil, Ordering::Relaxed);
                            }
                        }
                    } else {
                        watcher_clean_ticks = 0;
                    }
                } else if vid_abr_tx.is_some() {
                    watcher_pressure_ticks = 0;
                    if watcher_local_ceil != 0 {
                        watcher_local_ceil = 0;
                        vid_abr_ceil.store(0, Ordering::Relaxed);
                    }
                    let raw_cap = vid_cap_kbps.load(Ordering::Relaxed).clamp(800, 60_000);
                    let cap_kbps = watcher_ceil.map(|w| raw_cap.min(w)).unwrap_or(raw_cap);
                    let mut next_kbps = live_kbps;
                    if vid_hold_qsv_bitrate {
                        // Intel QuickSync ignores runtime SetValue and needs a ~1.2s full rebuild
                        // to change bitrate: hold steady at the initialized target ceiling during
                        // normal ticks, while STILL honoring explicit HUD overrides, multi-viewer
                        // `watcher_ceil` coordination, and sustained (>=2s) severe congestion!
                        let qsv_target_ceil = cap_kbps.min(vid_init_kbps.max(5_500).min(14_000));
                        if cap_kbps != last_cap_kbps {
                            last_cap_kbps = cap_kbps;
                            safe_ceil_kbps = cap_kbps;
                            qsv_severe_streak = 0;
                            abr_clean_ticks = 0;
                            next_kbps = cap_kbps;
                        } else if live_kbps > qsv_target_ceil && watcher_ceil.is_some() {
                            qsv_severe_streak = 0;
                            abr_clean_ticks = 0;
                            next_kbps = qsv_target_ceil;
                        } else if congestion_loss || drops_delta >= 1 || backpressure_congested {
                            abr_clean_ticks = 0;
                            qsv_severe_streak = qsv_severe_streak.saturating_add(1);
                            if qsv_severe_streak >= 4 {
                                qsv_severe_streak = 0;
                                let stepped = (live_kbps * 75 / 100).max(4_000);
                                next_kbps = if tx_kbps >= 2_000 {
                                    stepped.min((tx_kbps * 90 / 100).max(4_000))
                                } else {
                                    stepped
                                };
                                safe_ceil_kbps = next_kbps;
                                ceil_hold_until = Instant::now() + Duration::from_secs(12);
                            }
                        } else {
                            qsv_severe_streak = 0;
                            if live_kbps < qsv_target_ceil
                                && Instant::now() >= ceil_hold_until
                                && rtt_infl <= 8
                                && lost_delta == 0
                                && abr_frames >= 2
                                && !backpressure_busy
                            {
                                abr_clean_ticks = abr_clean_ticks.saturating_add(1);
                                if abr_clean_ticks >= 10 {
                                    next_kbps = qsv_target_ceil;
                                    safe_ceil_kbps = qsv_target_ceil;
                                    abr_clean_ticks = 0;
                                }
                            } else {
                                abr_clean_ticks = 0;
                            }
                        }
                    } else if cap_kbps != last_cap_kbps {
                        last_cap_kbps = cap_kbps;
                        safe_ceil_kbps = cap_kbps;
                        ceil_hold_until = Instant::now();
                        abr_clean_ticks = 0;
                        ceil_probe_ticks = 0;
                        queue_streak = 0;
                        // Honor explicit user bitrate selection immediately so raising bitrate
                        // visibly sharpens the stream on the very next frame (ABR still reacts if
                        // real packet loss occurs afterwards).
                        next_kbps = cap_kbps;
                    } else if cur_fps != last_abr_fps {
                        let prev_f = last_abr_fps;
                        last_abr_fps = cur_fps;
                        // When controller steps up to 120/144fps on a clean link, immediately lift
                        // bitrate headroom so high-FPS frames start sharp instead of waiting 20s.
                        if cur_fps > prev_f && cur_fps >= 90 && rtt_infl <= 14 && lost_delta == 0 {
                            next_kbps = if min_rtt_ms < 12 {
                                cap_kbps
                            } else {
                                (live_kbps * 145 / 100)
                                    .max(8_000)
                                    .min(safe_ceil_kbps)
                                    .min(cap_kbps)
                            };
                        }
                    } else {
                        let now_t = Instant::now();
                        // Only treat `tx_kbps` as a measured link ceiling when the encoder is
                        // actually saturating `live_kbps` (or dropping frames), NEVER when the
                        // desktop is semi-static and naturally emits only 100-300 KB/s!
                        let link_saturated =
                            drops_delta >= 1 || tx_kbps >= (live_kbps.saturating_mul(65) / 100);
                        // When RS-FEC parity is active, reserve exact binomial-sigma parity headroom
                        // so total wire bitrate (video + FEC) stays safely inside the link ceiling
                        // without tripping cross-ISP UDP burst policers.
                        let fec_overhead_pct = if fec_loss_pct >= 4 {
                            (uu_proto::fec::fec_parity_shards(12, fec_loss_pct, false) as u32)
                                .saturating_mul(100)
                                / 12
                        } else {
                            0
                        };
                        let eff_cap_kbps = if fec_overhead_pct > 0 {
                            (cap_kbps.saturating_mul(100) / (100 + fec_overhead_pct))
                                .max(3_600)
                                .min(cap_kbps)
                        } else {
                            cap_kbps
                        };
                        // On WAN/P2P links (min_rtt >= 18ms), NEVER blindly ramp `live_kbps` to
                        // 18-25Mbps while a static desktop only sends 3Mbps — an untested 20Mbps
                        // ceiling causes sudden motion bursts to trip residential ISP UDP policers!
                        // Allow up to max(9500, tx_kbps * 1.85) unprobed headroom, and climb smoothly
                        // whenever actual motion saturates >= 55% of current `live_kbps`.
                        let wan_probed_cap = if min_rtt_ms >= 18 {
                            tx_kbps
                                .saturating_mul(185)
                                .checked_div(100)
                                .unwrap_or(eff_cap_kbps)
                                .max(9_500)
                                .min(eff_cap_kbps)
                        } else {
                            eff_cap_kbps
                        };
                        if congestion_loss || drops_delta >= 1 || backpressure_congested {
                            abr_clean_ticks = 0;
                            ceil_probe_ticks = 0;
                            let decayed = if backpressure_congested && !congestion_loss && drops_delta == 0 {
                                (live_kbps * 88 / 100).max(2_000)
                            } else {
                                (live_kbps * 80 / 100).max(800)
                            };
                            let measured_cap = if (link_saturated || backpressure_congested) && tx_kbps >= 600 {
                                (tx_kbps * 88 / 100).max(if backpressure_congested { 2_000 } else { 800 })
                            } else {
                                decayed
                            };
                            next_kbps = decayed.min(measured_cap).max(800);
                            safe_ceil_kbps = next_kbps.max(if backpressure_congested { 2_400 } else { 1_200 });
                            ceil_hold_until = now_t + Duration::from_secs(if backpressure_congested { 8 } else { 6 });
                        } else if early_queue {
                            abr_clean_ticks = 0;
                            ceil_probe_ticks = 0;
                            queue_streak = 0;
                            let decay_pct = if severe_queue { 82 } else { 90 };
                            let decayed = (live_kbps * decay_pct / 100).max(1_200);
                            let measured_cap = if link_saturated && tx_kbps >= 800 {
                                (tx_kbps * 90 / 100).max(1_200)
                            } else {
                                decayed
                            };
                            next_kbps = decayed.min(measured_cap).max(1_200);
                            safe_ceil_kbps = safe_ceil_kbps.min(next_kbps.max(2_000));
                            ceil_hold_until = now_t + Duration::from_secs(if severe_queue { 6 } else { 4 });
                        } else if random_isp_loss {
                            // Non-congestion random ISP UDP drop (flat RTT, zero drops):
                            // NEVER crush 2K bitrate to 800kbps / 32fps! Keep bitrate inside FEC budget
                            // and gently recover upward while RTT stays flat (<= 14ms inflation).
                            if live_kbps > eff_cap_kbps {
                                next_kbps = eff_cap_kbps;
                                abr_clean_ticks = 0;
                            } else if rtt_infl <= 14 && abr_frames >= 2 && !backpressure_busy {
                                abr_clean_ticks = abr_clean_ticks.saturating_add(1);
                                let target_ceil = safe_ceil_kbps.max(4_500).min(wan_probed_cap);
                                if live_kbps < target_ceil {
                                    if abr_clean_ticks >= 2 {
                                        next_kbps = (live_kbps + 700).min(target_ceil);
                                        abr_clean_ticks = 0;
                                    }
                                } else if now_t >= ceil_hold_until && safe_ceil_kbps < wan_probed_cap {
                                    ceil_probe_ticks = ceil_probe_ticks.saturating_add(1);
                                    if ceil_probe_ticks >= 3 {
                                        safe_ceil_kbps = (safe_ceil_kbps + 600).min(wan_probed_cap);
                                        next_kbps = safe_ceil_kbps;
                                        ceil_probe_ticks = 0;
                                    }
                                }
                            } else {
                                abr_clean_ticks = 0;
                                ceil_probe_ticks = 0;
                            }
                        } else if rtt_infl <= 8 && lost_delta == 0 && abr_frames >= 2 && !backpressure_busy {
                            let step_kbps = if cur_fps >= 90 { 1_400 } else { 950 };
                            let probe_kbps = if cur_fps >= 90 { 1_000 } else { 700 };
                            abr_clean_ticks = abr_clean_ticks.saturating_add(1);
                            if live_kbps < safe_ceil_kbps.min(wan_probed_cap) {
                                if abr_clean_ticks >= 2 {
                                    next_kbps = (live_kbps + step_kbps)
                                        .min(safe_ceil_kbps)
                                        .min(wan_probed_cap);
                                    abr_clean_ticks = 0;
                                }
                            } else if now_t >= ceil_hold_until && safe_ceil_kbps < wan_probed_cap {
                                ceil_probe_ticks = ceil_probe_ticks.saturating_add(1);
                                if ceil_probe_ticks >= 3 {
                                    safe_ceil_kbps = (safe_ceil_kbps + probe_kbps).min(wan_probed_cap);
                                    next_kbps = safe_ceil_kbps;
                                    ceil_probe_ticks = 0;
                                }
                            }
                        } else {
                            abr_clean_ticks = 0;
                            ceil_probe_ticks = 0;
                        }
                    }
                    if !vid_hold_qsv_bitrate {
                        let parity_pct = if fec_loss_pct >= 4 {
                            uu_proto::fec::fec_parity_shards(12, fec_loss_pct, false) as u64 * 100 / 12
                        } else {
                            0
                        };
                        if fec_loss_pct == 4 && min_rtt_ms >= 18 {
                            let budget = uu_net::video_rate::WeakLink::light_fec_ceiling(
                                qstats.path.cwnd, cur_rtt_ms, parity_pct,
                            );
                            next_kbps = next_kbps.min(budget);
                        }
                        weak_link.observe_delivery(wire_bytes, lost_bytes, el_ms, live_kbps, parity_pct);
                        let probe_busy = backpressure_busy || rtt_infl > 8 || drops_delta > 0
                            || abr_frames < 3 || cap_kbps != raw_cap;
                        let burst_budget = if adaptive_wan {
                            burst_guard.budget(live_kbps, tx_kbps, loss_pct, probe_busy)
                        } else {
                            None
                        };
                        if adaptive_wan && cur_fps <= 60 && vid_init_kbps == 4_800 {
                            if let Some(probe) = burst_guard.startup_probe(live_kbps, tx_kbps, loss_pct, probe_busy) {
                                next_kbps = next_kbps.max(probe).min(cap_kbps);
                            }
                        }
                        if burst_budget.is_none() {
                            if let Some(probe) = weak_link.recovery_probe(live_kbps, tx_kbps, probe_busy) {
                                next_kbps = next_kbps.max(probe);
                            }
                        }
                        if let Some(budget) = burst_budget {
                            next_kbps = if probe_busy || congestion_loss || early_queue {
                                next_kbps.min(budget)
                            } else {
                                budget
                            }.min(cap_kbps);
                            next_kbps = next_kbps.min(uu_net::video_rate::WeakLink::light_fec_ceiling(
                                qstats.path.cwnd, cur_rtt_ms, parity_pct,
                            ));
                            abr_clean_ticks = 0;
                            ceil_probe_ticks = 0;
                        } else if let Some(budget) = weak_link.ceiling(qstats.path.cwnd, cur_rtt_ms, parity_pct) {
                            // A low-RTT lossy interval is not a clean bandwidth probe.
                            // In particular, don't jump back toward 4500 during a hold.
                            next_kbps = next_kbps.min(budget).min(cap_kbps);
                            if severe_queue || congestion_loss || backpressure_congested {
                                next_kbps = next_kbps.min(live_kbps);
                            }
                            abr_clean_ticks = 0;
                            ceil_probe_ticks = 0;
                        }
                    }
                    if adaptive_wan && cur_fps <= 60 {
                        if let Some(probe) = outage.probe(live_kbps, tx_kbps,
                            backpressure_busy || rtt_infl > 6 || drops_delta > 0 || early_queue
                            || cap_kbps != raw_cap || abr_frames < 3, cap_kbps) {
                            next_kbps = next_kbps.max(probe);
                        }
                    }
                    if next_kbps != live_kbps {
                        live_kbps = next_kbps;
                        if let Some(ref tx) = vid_abr_tx {
                            let _ = tx.send(ControlMsg::SetStreamParams {
                                width: u32::MAX,
                                height: u32::MAX,
                                fps: 0,
                                kbps: live_kbps,
                                quality_mode: u8::MAX,
                            });
                        }
                        info!(
                            "host ABR (sid={}): live_kbps={} ceil={} tx={}kbps wait={}ms (cap={}, win={}, loss={}pkts/{}%, rtt={}ms, base={}ms, cwnd={}KB)",
                            vid_sid,
                            live_kbps,
                            safe_ceil_kbps,
                            tx_kbps,
                            in_flight_wait_ms,
                            cap_kbps,
                            max_in_flight,
                            lost_delta,
                            loss_pct,
                            cur_rtt_ms,
                            min_rtt_ms,
                            qstats.path.cwnd / 1024
                        );
                    }
                }
                in_flight_wait_ms = 0;
                if log_win.elapsed() >= Duration::from_secs(5) {
                    let avg_q = log_q_ms_sum / log_frames.max(1);
                    info!(
                        "host video stats (sid={}): sent={} fec_sent={} fec_loss={}% win={} live_kbps={} ipc_q_avg={}ms ipc_q_max={}ms subscriber_q_max={queue_max_ms}ms ack_wait_max={ack_max_ms}ms write_max={send_max_ms}ms rtt={}ms base={}ms cwnd={}KB lost_total={} wire_bytes_total={} lost_bytes_total={}",
                        vid_sid,
                        log_frames,
                        log_fec_frames,
                        fec_loss_pct,
                        max_in_flight,
                        live_kbps,
                        avg_q,
                        log_q_ms_max,
                        cur_rtt_ms,
                        min_rtt_ms,
                        qstats.path.cwnd / 1024,
                        qstats.path.lost_packets,
                        qstats.udp_tx.bytes,
                        qstats.path.lost_bytes
                    );
                    log_frames = 0;
                    log_fec_frames = 0;
                    log_q_ms_sum = 0;
                    log_q_ms_max = 0;
                    queue_max_ms = 0;
                    ack_max_ms = 0;
                    send_max_ms = 0;
                    log_win = Instant::now();
                }
                abr_frames = 0;
                abr_bytes = 0;
                abr_win_ts = Instant::now();
            }

            let write_start = Instant::now();
            let frame_us = 1_000_000 / u64::from(cur_fps.max(15));
            let (pacing_bps, max_spread) = if min_rtt_ms < 12 {
                (0u64, Duration::ZERO)
            } else {
                let spread_us = if pkt.keyframe {
                    (frame_us * 90 / 100).min(16_000)
                } else {
                    (frame_us * 35 / 100).min(6_000)
                };
                (
                    (live_kbps as u64).saturating_mul(1_600).max(1_600_000),
                    Duration::from_micros(spread_us),
                )
            };

            // Adaptive zero-HoL RS-FEC Datagram delivery when peer supports `UFEC` and link has >= 2% loss.
            // CRITICAL ORDERING BARRIER (`reliable_barrier_seq`):
            // Whenever a frame (e.g. an oversized >125KB 2K IDR keyframe) is sent on the reliable
            // QUIC `video_tx` stream, subsequent P-frames MUST ALSO stay on the reliable stream
            // until the viewer ACKs `reliable_barrier_seq`! Otherwise small datagram P-frames
            // arrive in 23ms (overtaking the 200ms reliable IDR), get discarded while the viewer
            // is `awaiting_idr`, and leave a permanent seq gap right after the IDR arrives —
            // causing a catastrophic 3 FPS infinite IDR storm!
            let cur_acked_seq = *ack_rx.borrow();
            if fec_loss_pct < 4 || (reliable_barrier_seq > 0 && cur_acked_seq >= reliable_barrier_seq) {
                reliable_barrier_seq = 0;
            }
            // Send BOTH P-frames (<= 48 KB) and moderate IDR keyframes (<= 72 KB) over smoothly paced
            // GF(256) RS-FEC QUIC datagrams whenever link loss >= 4%, eliminating reliable-stream HoL
            // stalls and `reliable_barrier_seq` hiccups. Oversized >72KB keyframes still ride the
            // paced reliable stream with `reliable_barrier_seq`.
            let max_fec_bytes = if pkt.keyframe { 73_728 } else { 49_152 };
            let can_use_fec = fec_loss_pct >= 4
                && reliable_barrier_seq == 0
                && pkt.data.len() <= max_fec_bytes;
            let mut sent_via_fec = false;
            if can_use_fec {
                if let Some(max_dg) = conn_vid.max_datagram_size().map(|m| m.min(1020)) {
                    if let Some(dgrams) =
                        uu_proto::fec::encode_fec_limited(&pkt, max_dg, fec_loss_pct,
                            outage.parity_limit(live_kbps, cur_fps, pkt.keyframe))
                    {
                        let n = dgrams.len();
                        let batches = if max_spread.is_zero() || n <= 4 {
                            1
                        } else {
                            n.div_ceil(4).clamp(2, 6)
                        };
                        let spread_us = if pkt.keyframe {
                            (frame_us * 85 / 100).min(22_000)
                        } else {
                            (frame_us * 55 / 100).min(14_000)
                        };
                        let start = tokio::time::Instant::now();
                        let mut all_ok = true;
                        let mut packets = dgrams.into_iter();
                        for idx in 0..batches {
                            if idx > 0 {
                                let target = start + Duration::from_micros(
                                    spread_us * idx as u64 / (batches - 1) as u64,
                                );
                                if target > tokio::time::Instant::now() {
                                    tokio::time::sleep_until(target).await;
                                }
                            }
                            let count = uu_proto::fec::paced_batch_size(
                                n, batches, idx, fec_loss_pct <= 6,
                            );
                            for dg in packets.by_ref().take(count) {
                                if conn_vid.send_datagram(dg.into()).is_err() {
                                    all_ok = false;
                                    break;
                                }
                            }
                            if !all_ok {
                                break;
                            }
                        }
                        if all_ok {
                            sent_via_fec = true;
                            log_fec_frames = log_fec_frames.saturating_add(1);
                        }
                    }
                }
            }
            if !sent_via_fec {
                if fec_loss_pct >= 4
                    && (reliable_barrier_seq == 0 || pkt.keyframe || pkt.data.len() > max_fec_bytes)
                {
                    reliable_barrier_seq = pkt.seq;
                }
                if write_frame_paced(&mut video_tx, &*pkt, pacing_bps, max_spread)
                    .await
                    .is_err()
                {
                    break;
                }
                last_reliable_seq = pkt.seq;
            }
            send_max_ms = send_max_ms.max(write_start.elapsed().as_millis() as u64);
            in_flight.on_sent(pkt.seq);
        }
    });

    // Track currently held mouse buttons on this session so stale out-of-order `UM` hover
    // datagrams arriving right after `MouseButton(down)` NEVER teleport the cursor mid-drag.
    let buttons_held_mask = Arc::new(AtomicU8::new(0));

    // Zero-HoL QUIC datagram receiver for capability probes, cumulative FrameAck (`UK`),
    // raw UDP Ping/Pong (`UP`), instant IDR requests (`UI`), and mouse moves (`UM`/`UD`/`UR`):
    // ALWAYS spawned so live Watch->Control upgrade works seamlessly, while STRICTLY dropping
    // mouse input datagrams whenever `session_is_controller == false`!
    {
        let conn_dg = conn.clone();
        let dg_agent_tx = pipe.agent_cmd_tx.clone();
        let dg_game = pipe.game_activity.clone();
        let dg_local_idr = pipe.local_force_idr.clone();
        let dg_svc = cfg.service_mode;
        let dg_ctrl = session_is_controller.clone();
        let dg_held = buttons_held_mask.clone();
        let dg_fec = peer_fec_capable.clone();
        let dg_clip_files = peer_clip_files_capable.clone();
        let dg_ack_tx = ack_tx.clone();
        let dg_acked_seq = sub_acked_seq.clone();
        let dg_hub = hub.clone();
        let dg_sid = session_id;
        let mut dg_cancel = cancel_tx.subscribe();
        tokio::spawn(async move {
            let mut uplink = crate::link_health::Loss::default();
            uplink.delta(&conn_dg.stats());
            let mut last_report = Instant::now();
            let mut last_tick = 0;
            loop {
                tokio::select! {
                    _ = dg_cancel.changed() => {
                        if *dg_cancel.borrow() { break; }
                    }
                    res = conn_dg.read_datagram() => {
                        let Ok(bytes) = res else { break; };
                        if let Some(f) = crate::link_health::Feedback::parse(&bytes) {
                            if f.tick > last_tick && last_report.elapsed() >= Duration::from_millis(500) {
                                last_tick = f.tick;
                                last_report = Instant::now();
                                let up = uplink.delta(&conn_dg.stats());
                                let _ = conn_dg.send_datagram(f.reply(up).into());
                                if f.tick % 5 == 0 || up.percent() >= 5 || f.reverse.percent() >= 5 || f.age >= 250 {
                                    info!("peer video stats (sid={}): up_loss={}% up_sent={} reverse_loss={}% reverse_sent={} rx={} decoded={} presented={} decode_us={} present_us={} age={}ms",
                                        dg_sid, up.percent(), up.packets, f.reverse.percent(), f.reverse.packets,
                                        f.rx, f.decoded, f.presented, f.decode_us, f.present_us, f.age);
                                }
                            }
                            continue;
                        }
                        // Negotiate RS-FEC video datagram, CF_HDROP clipboard files, & out-of-band bulk
                        // uni-stream capabilities without breaking wire compatibility with older clients.
                        if bytes.as_ref() == crate::transfer::DROP_CAP {
                            let _ = conn_dg.send_datagram(crate::transfer::DROP_CAP.to_vec().into());
                            continue;
                        }
                        if bytes.as_ref() == crate::log_bundle::CAP {
                            let _ = conn_dg.send_datagram(crate::log_bundle::CAP.to_vec().into());
                            continue;
                        }
                        if bytes.as_ref() == crate::transfer::CAP {
                            let _ = conn_dg.send_datagram(crate::transfer::CAP.to_vec().into());
                            continue;
                        }
                        if bytes.as_ref() == uu_proto::fec::CAP_PROBE_V3 {
                            let first_v3 = !dg_clip_files.swap(true, Ordering::AcqRel);
                            dg_fec.store(true, Ordering::Release);
                            let _ = conn_dg.send_datagram(uu_proto::fec::CAP_PROBE_V3.to_vec().into());
                            if first_v3 {
                                info!("session {} peer negotiated v3.9.14 Out-of-Band Bulk Stream + ClipboardFiles (UFC3)", dg_sid);
                            }
                            continue;
                        }
                        if bytes.as_ref() == uu_proto::fec::CAP_PROBE_V2 {
                            let first_v2 = !dg_clip_files.swap(true, Ordering::AcqRel);
                            dg_fec.store(true, Ordering::Release);
                            let _ = conn_dg.send_datagram(uu_proto::fec::CAP_PROBE_V2.to_vec().into());
                            if first_v2 {
                                info!("session {} peer negotiated v3.9.9 RS-FEC + ClipboardFiles (UFC2)", dg_sid);
                            }
                            continue;
                        }
                        if bytes.as_ref() == uu_proto::fec::FEC_CAP_PROBE {
                            if !dg_fec.swap(true, Ordering::AcqRel) {
                                info!("session {} peer advertised RS-FEC video datagram support (UFEC)", dg_sid);
                            }
                            continue;
                        }
                        if bytes.as_ref() == uu_proto::fec::DRAG_CAP_PROBE
                            || bytes.as_ref() == uu_proto::fec::FAST_ACK_CAP_PROBE
                        {
                            let _ = conn_dg.send_datagram(bytes.clone());
                            continue;
                        }
                        // Zero-HoL cumulative FrameAck (`UK`) & raw UDP Ping/Pong (`UP`) & fast IDR (`UI`)
                        // apply to BOTH controllers and watchers so 10% reverse UDP loss never stalls
                        // the reliable control stream or the host's in-flight video credit window.
                        if bytes.len() == 10 && bytes[0] == b'U' && bytes[1] == b'K' {
                            let seq = u64::from_le_bytes([
                                bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                                bytes[8], bytes[9],
                            ]);
                            let advanced = dg_ack_tx.send_if_modified(|cur| {
                                if seq > *cur {
                                    *cur = seq;
                                    true
                                } else {
                                    false
                                }
                            });
                            if advanced {
                                dg_acked_seq.fetch_max(seq, Ordering::Release);
                                if let Some(ref tx) = dg_agent_tx {
                                    let permit = dg_hub.state.lock().await.effective_permit();
                                    let _ = tx.send(ControlMsg::FrameAck { seq: permit });
                                }
                            }
                            continue;
                        }
                        if bytes.len() == 10 && bytes[0] == b'U' && bytes[1] == b'P' {
                            let _ = conn_dg.send_datagram(bytes.clone());
                            continue;
                        }
                        if bytes.len() == 2 && bytes[0] == b'U' && bytes[1] == b'I' {
                            let mut st = dg_hub.state.lock().await;
                            if st.last_idr_req.elapsed() >= Duration::from_millis(250) {
                                st.last_idr_req = Instant::now();
                                drop(st);
                                if let Some(ref tx) = dg_agent_tx {
                                    let _ = tx.send(ControlMsg::RequestKeyframe);
                                } else {
                                    dg_local_idr.store(true, Ordering::Release);
                                }
                            }
                            continue;
                        }
                        if !dg_ctrl.load(Ordering::Acquire) {
                            continue;
                        }
                        if bytes.len() == 10 && bytes[0] == b'U' {
                            if bytes[1] == b'M' {
                                if dg_held.load(Ordering::Acquire) != 0 {
                                    continue;
                                }
                                let x = f32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
                                let y = f32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
                                if let Some(ref tx) = dg_agent_tx {
                                    let _ = tx.send(ControlMsg::MouseMove { x, y });
                                } else if !dg_svc {
                                    dg_game.mark();
                                    let _ = input::inject_mouse_move(x, y);
                                }
                            } else if bytes[1] == b'D' {
                                // Drag moves are only valid while a button is held. The button
                                // down/up events stay on the ordered control stream; datagrams
                                // before down or after up are discarded here.
                                if dg_held.load(Ordering::Acquire) == 0 {
                                    continue;
                                }
                                let x = f32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
                                let y = f32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
                                if let Some(ref tx) = dg_agent_tx {
                                    let _ = tx.send(ControlMsg::MouseMove { x, y });
                                } else if !dg_svc {
                                    dg_game.mark();
                                    let _ = input::inject_mouse_move(x, y);
                                }
                            } else if bytes[1] == b'R' {
                                let dx = i32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
                                let dy = i32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
                                if let Some(ref tx) = dg_agent_tx {
                                    let _ = tx.send(ControlMsg::MouseRelative { dx, dy });
                                } else if !dg_svc {
                                    dg_game.mark();
                                    let _ = input::inject_mouse_relative(dx, dy);
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    // One additional bi-stream at a time, only after the session was admitted.
    // Its stream ID binds request, payload, resume negotiation and acknowledgement.
    {
        let files = conn.clone();
        let controller = session_is_controller.clone();
        let root = cfg.shared_dir.clone();
        let mut cancelled = cancel_tx.subscribe();
        let agent = pipe.agent_cmd_tx.clone();
        let svc = cfg.service_mode;
        let log_handled = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            let run = async {
                while let Ok((tx, mut rx)) = files.accept_bi().await {
                    let mut prefix = [0u8; 2];
                    if tokio::io::AsyncReadExt::read_exact(&mut rx, &mut prefix).await.is_err() {
                        continue;
                    }
                    if prefix == crate::log_bundle::PREFIX {
                        let mut suffix = [0u8; 2];
                        if tokio::io::AsyncReadExt::read_exact(&mut rx, &mut suffix).await.is_ok()
                            && suffix == crate::log_bundle::SUFFIX
                            && !log_handled.swap(true, Ordering::AcqRel)
                        {
                            tokio::spawn(async move {
                                if let Err(e) = crate::log_bundle::serve_host(tx, rx, session_id).await {
                                    warn!("session {session_id} full log exchange failed: {e}");
                                }
                            });
                        }
                        continue;
                    }
                    static NEXT_DROP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                    let id = NEXT_DROP.fetch_add(1, Ordering::Relaxed);
                    let mut local = None;
                    let prepare = |point| {
                        if let Some(ref tx) = agent {
                            let _ = tx.send(ControlMsg::PrepareDrop { id, point });
                        } else if !svc {
                            local = crate::drop_target::Target::capture(point, None);
                        }
                    };
                    match crate::transfer::serve_with_prefix(tx, rx, prefix, &root, &controller, &files, prepare).await {
                        Ok(Some((saved, true))) if controller.load(Ordering::Acquire) => {
                            if let Some(ref tx) = agent {
                                let _ = tx.send(ControlMsg::FinishDrop { id, path: saved.to_string_lossy().into_owned() });
                            } else if let Some(target) = local {
                                tokio::task::spawn_blocking(move || target.deliver(&saved));
                            }
                        }
                        Ok(Some((saved, false))) => {
                            // Avoid duplicating multi-GB files onto the interactive desktop.
                            if tokio::fs::metadata(&saved).await.is_ok_and(|m| m.len() <= MAX_FILE_TRANSFER_BYTES) {
                                if let Some(ref tx) = agent {
                                    let _ = tx.send(ControlMsg::FilePush {
                                        name: format!("__LOCAL_COPY__:{}", saved.display()),
                                        data: Vec::new(),
                                    });
                                } else if !svc {
                                    tokio::task::spawn_blocking(move || {
                                        let _ = clipboard::copy_file_to_user_desktop(&saved);
                                    });
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => warn!("direct file transfer ended: {e}"),
                    }
                }
            };
            tokio::select! {
                _ = cancelled.changed() => {}
                _ = files.closed() => {}
                _ = run => {}
            }
        });
    }

    // Out-of-band client->host bulk unidirectional stream acceptor (`UFC3`):
    // receives `FilePush`, `ClipboardFiles`, and `ClipboardImage` on dedicated low-priority QUIC
    // streams so 15-30 MB drag-and-drop uploads NEVER head-of-line block `FrameAck` or mouse/key input!
    {
        let conn_bulk = conn.clone();
        let mut bulk_cancel = cancel_tx.subscribe();
        let bulk_ctrl_flag = session_is_controller.clone();
        let bulk_shared_dir = cfg.shared_dir.clone();
        let bulk_ctrl_out = ctrl_out_tx.clone();
        let bulk_agent_tx = pipe.agent_cmd_tx.clone();
        let bulk_svc = cfg.service_mode;
        let bulk_sem = Arc::new(tokio::sync::Semaphore::new(4));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = bulk_cancel.changed() => {
                        if *bulk_cancel.borrow() { break; }
                    }
                    accepted = conn_bulk.accept_uni() => {
                        let Ok(mut uni) = accepted else { break; };
                        let Ok(permit) = bulk_sem.clone().acquire_owned().await else { break; };
                        let ctrl_flag = bulk_ctrl_flag.clone();
                        let root = bulk_shared_dir.clone();
                        let out = bulk_ctrl_out.clone();
                        let agent_tx = bulk_agent_tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let Ok(msg) = read_frame::<_, ControlMsg>(&mut uni).await else {
                                return;
                            };
                            let can_control = ctrl_flag.load(Ordering::Acquire);
                            match msg {
                                ControlMsg::FilePush { name, data } => {
                                    spawn_handle_file_push(
                                        can_control,
                                        root,
                                        out,
                                        agent_tx,
                                        bulk_svc,
                                        name,
                                        data,
                                    );
                                }
                                ControlMsg::ClipboardText { text } if can_control => {
                                    if let Some(ref tx) = agent_tx {
                                        let _ = tx.send(ControlMsg::ClipboardText { text });
                                    } else if !bulk_svc {
                                        tokio::task::spawn_blocking(move || {
                                            let _ = clipboard::write_text(&text);
                                        });
                                    }
                                }
                                ControlMsg::PasteImage { jpeg } if can_control => {
                                    if let Some(ref tx) = agent_tx {
                                        let _ = tx.send(ControlMsg::PasteImage { jpeg });
                                    } else if !bulk_svc {
                                        let focus = crate::drop_target::foreground();
                                        tokio::task::spawn_blocking(move || {
                                            if ctrl_flag.load(Ordering::Acquire) {
                                                let _ = crate::drop_target::paste_image(&jpeg, focus);
                                            }
                                        });
                                    }
                                }
                                ControlMsg::ClipboardImage { jpeg } if can_control => {
                                    if let Some(ref tx) = agent_tx {
                                        let _ = tx.send(ControlMsg::ClipboardImage { jpeg });
                                    } else if !bulk_svc {
                                        tokio::task::spawn_blocking(move || {
                                            let _ = clipboard::write_image_jpeg(&jpeg);
                                        });
                                    }
                                }
                                ControlMsg::ClipboardFiles { files } if can_control => {
                                    if let Some(ref tx) = agent_tx {
                                        let _ = tx.send(ControlMsg::ClipboardFiles { files });
                                    } else if !bulk_svc {
                                        tokio::task::spawn_blocking(move || {
                                            if let Ok(paths) = clipboard::stage_clipboard_files(&files) {
                                                let _ = clipboard::write_file_paths(&paths);
                                            }
                                        });
                                    }
                                }
                                _ => {}
                            }
                        });
                    }
                }
            }
        });
    }

    // High-priority control + input + clipboard + mode-switch + FrameAck loop.
    let shared_dir = cfg.shared_dir.clone();
    loop {
        tokio::select! {
            _ = host_shutdown.changed() => {
                if *host_shutdown.borrow() { break; }
            }
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() { break; }
            }
            msg = read_frame::<_, ControlMsg>(&mut recv) => {
                let Ok(msg) = msg else { break; };
                let can_control = session_is_controller.load(Ordering::Acquire);
                match msg {
                    ControlMsg::SetControlMode { want_control } => {
                        let (controlling, holder, new_permit) = {
                            let mut st = hub.state.lock().await;
                            let (c, h) = st.lock.set_mode(
                                session_id,
                                &client_id,
                                &client_name,
                                want_control,
                            );
                            session_is_controller.store(c, Ordering::Release);
                            if !c {
                                buttons_held_mask.store(0, Ordering::Release);
                            }
                            let p = st.effective_permit();
                            (c, h, p)
                        };
                        hub.sync_session_status(&cfg).await;
                        // Always refresh capture-agent credit permit & keyframe on BOTH Control<->Watch transitions
                        // so switching modes never stalls capture pacing or lingers on stale congestion state.
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(ControlMsg::FrameAck { seq: new_permit });
                        }
                        pipe.request_keyframe();
                        info!(
                            "session {} ('{}') SetControlMode(want={}) -> controlling={} holder={:?}",
                            session_id, client_name, want_control, controlling, holder
                        );
                        let _ = ctrl_out_tx.send(ControlMsg::ControlModeResult {
                            controlling,
                            holder,
                        });
                    }
                    ControlMsg::FrameAck { seq } => {
                        let advanced = ack_tx.send_if_modified(|cur| {
                            if seq > *cur {
                                *cur = seq;
                                true
                            } else {
                                false
                            }
                        });
                        if advanced {
                            sub_acked_seq.fetch_max(seq, Ordering::Release);
                            if let Some(ref tx) = pipe.agent_cmd_tx {
                                let permit = hub.state.lock().await.effective_permit();
                                let _ = tx.send(ControlMsg::FrameAck { seq: permit });
                            }
                        }
                    }
                    ControlMsg::RequestKeyframe => {
                        let mut st = hub.state.lock().await;
                        if st.last_idr_req.elapsed() >= Duration::from_millis(250) {
                            st.last_idr_req = Instant::now();
                            pipe.request_keyframe();
                        }
                    }
                    ControlMsg::SetAudio { enabled } => {
                        // Per-subscriber mute so a watcher muting audio never silences the controller.
                        sub_audio_muted.store(!enabled, Ordering::Relaxed);
                        if can_control {
                            let any_unmuted = hub
                                .state
                                .lock()
                                .await
                                .subscribers
                                .iter()
                                .any(|s| !s.audio_muted.load(Ordering::Relaxed));
                            if let Some(ref tx) = pipe.agent_cmd_tx {
                                let _ = tx.send(ControlMsg::SetAudio { enabled: any_unmuted });
                            }
                        }
                    }
                    ControlMsg::SetStreamParams {
                        width,
                        height,
                        fps,
                        kbps,
                        quality_mode,
                    } => {
                        // Allow Watch Mode viewers to freely tune resolution, FPS, bitrate & quality
                        // whenever no other active controller owns the desktop.
                        let allowed = can_control
                            || hub.state.lock().await.lock.controller.is_none();
                        if allowed {
                            if fps > 0 {
                                pipe.live_fps.store(fps.clamp(15, 144), Ordering::Relaxed);
                            }
                            let mut forward_kbps = kbps;
                            if kbps > 0 {
                                let clamped = kbps.clamp(800, 60_000);
                                pipe.user_cap_kbps.store(clamped, Ordering::Relaxed);
                                // Clear any stale watcher ceiling when user explicitly requests a
                                // new bitrate so the sharpness change takes effect immediately.
                                {
                                    let st = hub.state.lock().await;
                                    for sub in &st.subscribers {
                                        sub.abr_ceil_kbps.store(0, Ordering::Relaxed);
                                    }
                                }
                                forward_kbps = clamped;
                            }
                            if let Some(ref tx) = pipe.agent_cmd_tx {
                                let _ = tx.send(ControlMsg::SetStreamParams {
                                    width,
                                    height,
                                    fps,
                                    kbps: forward_kbps,
                                    quality_mode,
                                });
                            }
                        }
                    }
                    ControlMsg::WatchAnnotation { .. } => {
                        // Watch-mode visual annotation is read-only (click-through overlay on host)
                        // so both watchers and controllers can highlight spots on screen safely.
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(msg);
                        }
                    }
                    ControlMsg::SelectMonitor { index } => {
                        let allowed = can_control
                            || hub.state.lock().await.lock.controller.is_none();
                        if allowed {
                            if let Some(ref tx) = pipe.agent_cmd_tx {
                                let _ = tx.send(ControlMsg::SelectMonitor { index });
                            } else {
                                pipe.local_monitor.store(index, Ordering::Release);
                            }
                        } else if let Some(dl) = hub.state.lock().await.last_display_list.clone() {
                            let _ = ctrl_out_tx.send(dl);
                        }
                    }
                    ControlMsg::SetPreferCodec { codec: VideoCodec::Lz4Bgra } => {
                        if can_control && hub.state.lock().await.subscribers.len() == 1 {
                            if let Some(ref tx) = pipe.agent_cmd_tx {
                                let _ = tx.send(msg);
                            }
                        }
                    }
                    ControlMsg::SetCaptureCompat { .. } | ControlMsg::SetPreferCodec { .. } => {
                        let allowed = can_control
                            || hub.state.lock().await.lock.controller.is_none();
                        if allowed {
                            if let Some(ref tx) = pipe.agent_cmd_tx {
                                let _ = tx.send(msg);
                            }
                        }
                    }
                    ControlMsg::SetPrivacyScreen { .. } if can_control => {
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(msg);
                        } else if let ControlMsg::SetPrivacyScreen { enabled } = msg {
                            let _ = ctrl_out_tx.send(ControlMsg::PrivacyScreenState {
                                enabled: false,
                                error: if enabled {
                                    Some("隐私屏仅在被控服务模式 (Session 1) 下可用".into())
                                } else {
                                    None
                                },
                            });
                        }
                    }
                    ControlMsg::HostAction { ref action } if can_control => {
                        if action == "ctrl_alt_del" {
                            let ok = tokio::task::spawn_blocking(input::send_sas_ctrl_alt_del)
                                .await
                                .unwrap_or(false);
                            info!("host(Session 0): SendSAS Ctrl+Alt+Del ok={ok}");
                        } else if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(msg);
                        } else if !cfg.service_mode {
                            match action.as_str() {
                                "lock" => {
                                    let _ = uu_media::privacy::lock_workstation();
                                }
                                "wake_display" => uu_media::display::wake_display_gentle(),
                                "recover_display" => {
                                    let _ = uu_media::display::recover_headless_display();
                                }
                                "reboot" | "shutdown" => {
                                    let _ = input::execute_power_action(action);
                                }
                                _ => {}
                            }
                        }
                    }
                    ControlMsg::ClipboardText { text } if can_control => {
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(ControlMsg::ClipboardText { text });
                        } else if !cfg.service_mode {
                            tokio::task::spawn_blocking(move || {
                                let _ = clipboard::write_text(&text);
                            });
                        }
                    }
                    ControlMsg::ClipboardImage { jpeg } if can_control => {
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(ControlMsg::ClipboardImage { jpeg });
                        } else if !cfg.service_mode {
                            tokio::task::spawn_blocking(move || {
                                let _ = clipboard::write_image_jpeg(&jpeg);
                            });
                        }
                    }
                    ControlMsg::ClipboardFiles { files } if can_control => {
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(ControlMsg::ClipboardFiles { files });
                        } else if !cfg.service_mode {
                            tokio::task::spawn_blocking(move || {
                                if let Ok(paths) = clipboard::stage_clipboard_files(&files) {
                                    let _ = clipboard::write_file_paths(&paths);
                                }
                            });
                        }
                    }
                    ControlMsg::MouseMove { .. }
                    | ControlMsg::MouseRelative { .. }
                    | ControlMsg::MouseButton { .. }
                    | ControlMsg::MouseWheel { .. }
                    | ControlMsg::KeyEvent { .. }
                    | ControlMsg::GamepadInput(_)
                        if can_control =>
                    {
                        if pipe.agent_cmd_tx.is_none() { pipe.game_activity.input(&msg); }
                        if let ControlMsg::MouseButton { button, down } = msg {
                            if button < 8 {
                                let bit = 1u8 << button;
                                if down {
                                    buttons_held_mask.fetch_or(bit, Ordering::Release);
                                } else {
                                    buttons_held_mask.fetch_and(!bit, Ordering::Release);
                                }
                            }
                        }
                        if let Some(ref tx) = pipe.agent_cmd_tx {
                            let _ = tx.send(msg);
                        } else if !cfg.service_mode {
                            match msg {
                                ControlMsg::MouseMove { x, y } => {
                                    let _ = input::inject_mouse_move(x, y);
                                }
                                ControlMsg::MouseRelative { dx, dy } => {
                                    let _ = input::inject_mouse_relative(dx, dy);
                                }
                                ControlMsg::MouseButton { button, down } => {
                                    let _ = input::inject_mouse_button(button, down);
                                }
                                ControlMsg::MouseWheel { dx, dy } => {
                                    let _ = input::inject_mouse_wheel(dx, dy);
                                }
                                ControlMsg::KeyEvent { vk, scan, down } => {
                                    let _ = input::inject_key(vk, scan, down);
                                }
                                _ => {}
                            }
                        }
                    }
                    ControlMsg::Ping { ts_us } => {
                        let _ = ctrl_out_tx.send(ControlMsg::Pong { ts_us });
                    }
                    ControlMsg::Reject { reason } => {
                        info!("session {session_id}: client disconnected cleanly ({reason})");
                        break;
                    }
                    ControlMsg::FileListReq { rel_path } => {
                        let root = shared_dir.clone();
                        let out = ctrl_out_tx.clone();
                        tokio::spawn(async move {
                            if let Ok(resp) = tokio::task::spawn_blocking(move || {
                                handle_file_list(&root, &rel_path)
                            })
                            .await
                            {
                                let _ = out.send(resp);
                            }
                        });
                    }
                    ControlMsg::FilePullReq { rel_path } => {
                        let root = shared_dir.clone();
                        let out = ctrl_out_tx.clone();
                        tokio::spawn(async move {
                            if let Ok(resp) = tokio::task::spawn_blocking(move || {
                                handle_file_pull(&root, &rel_path)
                            })
                            .await
                            {
                                let _ = out.send(resp);
                            }
                        });
                    }
                    ControlMsg::FilePush { name, data } => {
                        spawn_handle_file_push(
                            can_control,
                            shared_dir.clone(),
                            ctrl_out_tx.clone(),
                            pipe.agent_cmd_tx.clone(),
                            cfg.service_mode,
                            name,
                            data,
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = cancel_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_millis(400), video_task).await;
    let _ = ctrl_writer_task.await;
    hub.remove_subscriber(session_id, &cfg).await;
    Ok(())
}

async fn wait_for_agent_ready<R: tokio::io::AsyncRead + Unpin>(
    rd: &mut R,
    timeout: Duration,
) -> Result<(u32, u32, u32, VideoCodec, EncoderBackend)> {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            anyhow::bail!("timed out waiting for AgentMsg::Ready");
        }
        match tokio::time::timeout(rem, read_frame::<_, AgentMsg>(rd)).await {
            Ok(Ok(AgentMsg::Ready {
                width,
                height,
                fps,
                codec,
                backend,
            })) => return Ok((width, height, fps, codec, backend)),
            Ok(Ok(AgentMsg::Control(ControlMsg::Reject { reason }))) => anyhow::bail!("{reason}"),
            // Gracefully skip any early cursor/audio/video frames emitted before Ready.
            Ok(Ok(AgentMsg::Control(_)))
            | Ok(Ok(AgentMsg::AudioDatagram(_)))
            | Ok(Ok(AgentMsg::Video(_))) => continue,
            Ok(Err(e)) => return Err(e),
            Err(_) => anyhow::bail!("timed out waiting for AgentMsg::Ready"),
        }
    }
}

async fn try_start_session1_agent(
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    probe_wan: bool,
    prefer_codec: VideoCodec,
    view_only: bool,
    client_name: &str,
    virtual_display: bool,
) -> Result<AgentSession> {
    for attempt in 1..=2u32 {
        let t0 = Instant::now();
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                warn!("session-1 agent bind failed (attempt {attempt}): {e}");
                continue;
            }
        };
        let port = listener.local_addr()?.port();
        let token = rand_agent_token();

        let tok_spawn = token.clone();
        let cn_spawn = client_name.to_string();
        let spawned = tokio::task::spawn_blocking(move || {
            capture_agent::spawn_in_user_session(
                port,
                &tok_spawn,
                width,
                height,
                fps,
                kbps,
                probe_wan,
                prefer_codec,
                view_only,
                &cn_spawn,
            )
        })
        .await?;
        let pid = match spawned {
            Ok(p) => p,
            Err(e) => {
                warn!(
                    "session-1 capture-agent spawn failed (attempt {attempt}, {}ms): {e}",
                    t0.elapsed().as_millis()
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            }
        };

        let accepted = tokio::time::timeout(Duration::from_secs(30), listener.accept()).await;
        let stream = match accepted {
            Ok(Ok((s, peer_addr))) if peer_addr.ip().is_loopback() => s,
            Ok(Ok((_, peer_addr))) => {
                warn!("session-1 agent rejected non-loopback peer {peer_addr}");
                capture_agent::terminate_agent_pid(pid);
                continue;
            }
            Ok(Err(e)) => {
                warn!(
                    "session-1 agent accept error (attempt {attempt}, pid={pid}, {}ms): {e}",
                    t0.elapsed().as_millis()
                );
                capture_agent::terminate_agent_pid(pid);
                continue;
            }
            Err(_) => {
                warn!(
                    "session-1 agent accept timed out after 30s (attempt {attempt}, pid={pid})"
                );
                capture_agent::terminate_agent_pid(pid);
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let (mut rd, mut wr) = stream.into_split();

        let hello_res =
            tokio::time::timeout(Duration::from_secs(10), read_frame::<_, ControlMsg>(&mut rd))
                .await;
        match hello_res {
            Ok(Ok(ControlMsg::Hello { room_token, .. }))
                if bool::from(room_token.as_bytes().ct_eq(token.as_bytes())) => {}
            other => {
                warn!(
                    "session-1 agent Hello failed (attempt {attempt}, pid={pid}, {}ms): {:?}",
                    t0.elapsed().as_millis(),
                    other.err()
                );
                capture_agent::terminate_agent_pid(pid);
                continue;
            }
        }

        let lease = match crate::virtual_screen::prepare_service(&mut rd, &mut wr, virtual_display).await {
            Ok(v) => v,
            Err(e) => {
                capture_agent::terminate_agent_pid(pid);
                return Err(e);
            }
        };
        match wait_for_agent_ready(&mut rd, Duration::from_secs(if virtual_display { 16 } else { 10 })).await {
            Ok((width, height, eff_fps, codec, backend)) => {
                info!(
                    "session-1 agent ready (pid={pid}, {}x{}@{}fps, {:?}/{:?}, {}ms)",
                    width,
                    height,
                    eff_fps,
                    codec,
                    backend,
                    t0.elapsed().as_millis()
                );
                update_cached_displays(Vec::new(), width, height, eff_fps);
                return Ok(AgentSession {
                    virtual_display: lease,
                    rd,
                    wr,
                    pid,
                    width,
                    height,
                    fps: eff_fps,
                    codec,
                    backend,
                });
            }
            Err(e) => {
                warn!(
                    "session-1 agent Ready failed (attempt {attempt}, pid={pid}, {}ms): {e}",
                    t0.elapsed().as_millis()
                );
                capture_agent::terminate_agent_pid(pid);
                if virtual_display { return Err(e); }
                continue;
            }
        }
    }
    anyhow::bail!("session-1 capture-agent unavailable")
}

pub(crate) fn resolve_within_shared(root: &Path, rel: &str) -> Option<PathBuf> {
    let canon_root = std::fs::canonicalize(root).ok()?;
    let target = if rel.trim().is_empty() {
        canon_root.clone()
    } else {
        std::fs::canonicalize(canon_root.join(rel)).ok()?
    };
    if target.starts_with(&canon_root)
        && !target.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with(crate::transfer::RESERVED))
    {
        Some(target)
    } else {
        None
    }
}

fn handle_file_list(root: &Path, rel: &str) -> ControlMsg {
    let Some(dir) = resolve_within_shared(root, rel) else {
        return ControlMsg::FileListResp {
            entries: Vec::new(),
            error: Some("path outside shared root".into()),
        };
    };
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let meta = ent.metadata().ok();
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.to_ascii_lowercase().starts_with(crate::transfer::RESERVED) {
                continue;
            }
            let rel_path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", rel.trim_end_matches('/'), name)
            };
            entries.push(FileEntry {
                name,
                rel_path,
                is_dir: meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            });
        }
    }
    ControlMsg::FileListResp {
        entries,
        error: None,
    }
}

fn handle_file_pull(root: &Path, rel: &str) -> ControlMsg {
    let Some(path) = resolve_within_shared(root, rel) else {
        return ControlMsg::FileData {
            name: String::new(),
            data: Vec::new(),
            error: Some("path outside shared root".into()),
        };
    };
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match std::fs::metadata(&path) {
        Ok(meta) => {
            if !meta.is_file() {
                return ControlMsg::FileData {
                    name,
                    data: Vec::new(),
                    error: Some("not a regular file".into()),
                };
            }
            if meta.len() > MAX_FILE_TRANSFER_BYTES {
                return ControlMsg::FileData {
                    name,
                    data: Vec::new(),
                    error: Some(format!(
                        "file exceeds max transfer size ({} MB)",
                        MAX_FILE_TRANSFER_BYTES / (1024 * 1024)
                    )),
                };
            }
        }
        Err(e) => {
            return ControlMsg::FileData {
                name,
                data: Vec::new(),
                error: Some(e.to_string()),
            };
        }
    }
    match crate::transfer::read_legacy(&path) {
        Ok(data) => ControlMsg::FileData {
            name,
            data,
            error: None,
        },
        Err(e) => ControlMsg::FileData {
            name,
            data: Vec::new(),
            error: Some(e.to_string()),
        },
    }
}

pub(crate) fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn spawn_handle_file_push(
    can_control: bool,
    root: PathBuf,
    out: mpsc::UnboundedSender<ControlMsg>,
    agent_tx: Option<mpsc::UnboundedSender<ControlMsg>>,
    svc_mode: bool,
    name: String,
    data: Vec<u8>,
) {
    if !can_control {
        let _ = out.send(ControlMsg::FilePushAck {
            ok: false,
            error: Some("观看模式不可上传文件，请先切换为控制模式".into()),
        });
        return;
    }
    tokio::spawn(async move {
        if let Ok((resp, saved_path)) = tokio::task::spawn_blocking(move || {
            let (r, dst_opt) = handle_file_push_with_path(&root, &name, &data);
            if !svc_mode {
                if let Some(ref saved) = dst_opt {
                    let _ = clipboard::copy_file_to_user_desktop(saved);
                }
            }
            (r, dst_opt)
        })
        .await
        {
            if matches!(resp, ControlMsg::FilePushAck { ok: true, .. }) {
                if let (Some(tx), Some(saved)) = (agent_tx, saved_path) {
                    // Send a ~70-byte local path marker instead of multi-MB bytes over the
                    // Session-1 mouse/keyboard named pipe so desktop copy NEVER stalls input!
                    let _ = tx.send(ControlMsg::FilePush {
                        name: format!("__LOCAL_COPY__:{}", saved.display()),
                        data: Vec::new(),
                    });
                }
            }
            let _ = out.send(resp);
        }
    });
}

fn handle_file_push(root: &Path, name: &str, data: &[u8]) -> ControlMsg {
    handle_file_push_with_path(root, name, data).0
}

fn handle_file_push_with_path(
    root: &Path,
    name: &str,
    data: &[u8],
) -> (ControlMsg, Option<PathBuf>) {
    if data.len() as u64 > MAX_FILE_TRANSFER_BYTES {
        return (
            ControlMsg::FilePushAck {
                ok: false,
                error: Some("file exceeds max transfer size".into()),
            },
            None,
        );
    }
    let clean = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !crate::transfer::valid_name(&clean)
    {
        return (
            ControlMsg::FilePushAck {
                ok: false,
                error: Some("invalid file name".into()),
            },
            None,
        );
    }
    match crate::transfer::save_legacy(root, &clean, data) {
        Ok(dst) => (
            ControlMsg::FilePushAck {
                ok: true,
                error: None,
            },
            Some(dst),
        ),
        Err(e) => (
            ControlMsg::FilePushAck {
                ok: false,
                error: Some(e.to_string()),
            },
            None,
        ),
    }
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_push_security_and_pull_size_limit() {
        let tmp = std::env::temp_dir().join(format!("uulite_host_test_{}", now_us()));
        std::fs::create_dir_all(&tmp).unwrap();

        // Reject Windows reserved device names
        match handle_file_push(&tmp, "CON.txt", b"hello") {
            ControlMsg::FilePushAck { ok, .. } => assert!(!ok),
            _ => panic!("unexpected variant"),
        }
        match handle_file_push(&tmp, "nul", b"hello") {
            ControlMsg::FilePushAck { ok, .. } => assert!(!ok),
            _ => panic!("unexpected variant"),
        }
        // Valid push & pull roundtrip (also strips path traversal prefix)
        match handle_file_push(&tmp, "../../safe.txt", b"payload-123") {
            ControlMsg::FilePushAck { ok, error } => {
                assert!(ok, "err={error:?}");
            }
            _ => panic!("unexpected variant"),
        }
        let (ack, saved) = handle_file_push_with_path(&tmp, "safe.txt", b"second");
        assert!(matches!(ack, ControlMsg::FilePushAck { ok: true, .. }));
        assert_eq!(saved.as_deref(), Some(tmp.join("safe (1).txt").as_path()));
        assert_eq!(std::fs::read(saved.unwrap()).unwrap(), b"second");
        match handle_file_pull(&tmp, "safe.txt") {
            ControlMsg::FileData { name, data, error } => {
                assert!(error.is_none());
                assert_eq!(name, "safe.txt");
                assert_eq!(data, b"payload-123");
            }
            _ => panic!("unexpected variant"),
        }
        // Path traversal on pull rejected
        match handle_file_pull(&tmp, "..") {
            ControlMsg::FileData { error, .. } => assert!(error.is_some()),
            _ => panic!("unexpected variant"),
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_wait_for_agent_ready_skips_early_cursor_and_audio() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            write_frame(
                &mut tx,
                &AgentMsg::Control(ControlMsg::CursorShape { shape: 0 }),
            )
            .await
            .unwrap();
            write_frame(&mut tx, &AgentMsg::AudioDatagram(vec![1, 2, 3, 4]))
                .await
                .unwrap();
            write_frame(
                &mut tx,
                &AgentMsg::Ready {
                    width: 2560,
                    height: 1440,
                    fps: 60,
                    codec: VideoCodec::H264,
                    backend: EncoderBackend::Nvenc,
                },
            )
            .await
            .unwrap();
        });
        let (w, h, fps, codec, backend) = wait_for_agent_ready(&mut rx, Duration::from_secs(2))
            .await
            .expect("should skip early CursorShape/AudioDatagram and read Ready");
        assert_eq!((w, h, fps, codec, backend), (2560, 1440, 60, VideoCodec::H264, EncoderBackend::Nvenc));
    }

    #[test]
    fn test_compute_max_in_flight_covers_p2p_without_starvation() {
        // LAN (2ms RTT -> clamped 4ms + 22ms = 26ms): 3 frames at 60fps, 4 at 120fps.
        assert_eq!(compute_max_in_flight(2, 2, 60), 3);
        assert_eq!(compute_max_in_flight(2, 2, 120), 4);
        // Clean EasyTier P2P (48ms RTT + 28ms base = 76ms): 5 frames at 60fps, 11 at 144fps.
        assert_eq!(compute_max_in_flight(48, 48, 60), 5);
        assert_eq!(compute_max_in_flight(48, 48, 144), 11);
        // A 20ms RTT inflation expands the window to 6 so fps stays stable under jitter.
        assert_eq!(compute_max_in_flight(48, 68, 60), 6);
        // High-latency WAN (90ms RTT @ 60fps): capped safely at 8 frames (14 at 144fps).
        assert_eq!(compute_max_in_flight(90, 90, 60), 8);
        assert_eq!(compute_max_in_flight(90, 90, 144), 14);
    }

    #[test]
    fn test_in_flight_seq_window_never_deadlocks_after_dropped_pframes() {
        let mut win = InFlightSeqWindow::default();
        // Subscriber receives & ACKs frames 1..=15.
        for s in 1..=15 {
            win.on_sent(s);
        }
        win.on_ack(15);
        assert_eq!(win.count(), 0);

        // Suppose `need_idr` drops P-frames 16..=40 on the host and then delivers IDR seq=41.
        // Previously `41 > 15 + 8 + 2` deadlocked forever; InFlightSeqWindow has 0 frames in flight!
        win.on_ack(15);
        assert_eq!(win.count(), 0);
        win.on_sent(41);
        assert_eq!(win.count(), 1);
        win.on_ack(41);
        assert_eq!(win.count(), 0);

        // If a burst wipes out unreliable FEC datagrams 42..=51 so the viewer never ACKs them,
        // `clear_and_last` resets the in-flight backlog and returns the highest sent seq (51)
        // so the sender immediately unblocks and triggers a fresh IDR keyframe.
        for s in 42..=51 {
            win.on_sent(s);
        }
        assert_eq!(win.count(), 10);
        assert_eq!(win.clear_and_last(), Some(51));
        assert_eq!(win.count(), 0);
        assert_eq!(win.clear_and_last(), None);
    }

    #[test]
    fn test_controller_exclusivity_and_multi_watcher_rules() {
        let mut lock = ControllerLock::default();

        // 1. PC-A joins as controller -> allowed!
        assert_eq!(
            lock.admit(1, "hwid-A", "PC-A", true, 0),
            AdmitDecision::AllowControl {
                replace_session: None
            }
        );
        assert_eq!(lock.holder_name().as_deref(), Some("PC-A"));

        // 2. PC-B attempts to join as 2nd controller -> HARD DENY with holder name!
        assert_eq!(
            lock.admit(2, "hwid-B", "PC-B", true, 1),
            AdmitDecision::DenyBusy {
                holder: "PC-A".into()
            }
        );
        // Empty client_id also strictly denied (never matches PC-A).
        assert_eq!(
            lock.admit(99, "", "Unknown", true, 1),
            AdmitDecision::DenyBusy {
                holder: "PC-A".into()
            }
        );

        // 3. PC-B & PC-C join as simultaneous watchers alongside active controller -> allowed!
        assert_eq!(
            lock.admit(3, "hwid-B", "PC-B", false, 1),
            AdmitDecision::AllowWatch
        );
        assert_eq!(
            lock.admit(4, "hwid-C", "PC-C", false, 2),
            AdmitDecision::AllowWatch
        );

        // 4. Watcher PC-B tries live upgrade (Alt+Shift+V) while PC-A controls -> DENIED!
        assert_eq!(
            lock.set_mode(3, "hwid-B", "PC-B", true),
            (false, Some("PC-A".into()))
        );
        assert_eq!(lock.holder_name().as_deref(), Some("PC-A"));

        // 5. Same machine PC-A reconnects after brief network blip -> replaces its stale sid=1 cleanly!
        assert_eq!(
            lock.admit(5, "hwid-A", "PC-A", true, 3),
            AdmitDecision::AllowControl {
                replace_session: Some(1)
            }
        );
        // Old stale sid=1 exiting MUST NOT release sid=5's lock!
        assert!(!lock.release(1));
        assert_eq!(lock.holder_name().as_deref(), Some("PC-A"));

        // 6. PC-A steps down to watch mode -> releases lock immediately, then PC-B upgrades cleanly!
        assert_eq!(lock.set_mode(5, "hwid-A", "PC-A", false), (false, None));
        assert_eq!(lock.holder_name(), None);
        assert_eq!(lock.set_mode(3, "hwid-B", "PC-B", true), (true, None));
        assert_eq!(lock.holder_name().as_deref(), Some("PC-B"));

        // 7. PC-A trying to reclaim while PC-B holds control -> DENIED!
        assert_eq!(
            lock.set_mode(5, "hwid-A", "PC-A", true),
            (false, Some("PC-B".into()))
        );

        // 8. Max concurrent subscribers cap enforced.
        assert_eq!(
            lock.admit(6, "hwid-D", "PC-D", false, MAX_CONCURRENT_SUBSCRIBERS),
            AdmitDecision::DenyFull
        );
    }

    #[test]
    fn test_empty_credentials_are_strictly_rejected() {
        // Fresh public install: blank room_secret AND blank access_pin MUST block both Hello and probes.
        assert_eq!(
            authorize_hello_secret("", "", ""),
            Err(ERR_NO_CREDENTIALS_CONFIGURED)
        );
        assert_eq!(
            authorize_hello_secret("   ", "  ", "|"),
            Err(ERR_NO_CREDENTIALS_CONFIGURED)
        );
        assert!(!authorize_probe_credentials("", "", ""));
        assert!(!authorize_probe_credentials("", "", "|"));

        // Room secret configured: matching token accepted, blank/wrong rejected.
        assert!(authorize_hello_secret("my-secret", "", "my-secret").is_ok());
        assert!(authorize_hello_secret("my-secret", "", "my-secret|pin").is_ok());
        assert_eq!(
            authorize_hello_secret("my-secret", "", ""),
            Err("invalid room token")
        );
        assert!(authorize_probe_credentials("my-secret", "", "my-secret"));
        assert!(!authorize_probe_credentials("my-secret", "", "wrong"));

        // Blank room secret + non-empty PIN: Hello proceeds to PIN gate; probes require matching PIN.
        assert!(authorize_hello_secret("", "246810", "").is_ok());
        assert!(!authorize_probe_credentials("", "246810", ""));
        assert!(!authorize_probe_credentials("", "246810", "|000000"));
        assert!(authorize_probe_credentials("", "246810", "|246810"));
    }
}
