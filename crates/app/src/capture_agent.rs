use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{info, warn};
use uu_media::annotation::HostAnnotationOverlay;
use uu_media::audio;
use uu_media::clipboard;
use uu_media::cursor;
use uu_media::display;
use uu_media::gamepad::VirtualGamepadHost;
use uu_media::gpu_pipeline::DesktopStreamPipeline;
use uu_media::input;
use uu_media::privacy::{lock_workstation, HostControlBanner, PrivacyScreenGuard};
use uu_proto::{
    read_frame, write_frame, AgentMsg, ControlMsg, EncoderBackend, HostTelemetry, VideoCodec,
    VideoFrame,
};

#[cfg(windows)]
fn attach_input_desktop() {
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, SetThreadDesktop,
    };
    const GENERIC_ALL: u32 = 0x1000_0000;
    unsafe {
        let hdesk = OpenInputDesktop(0, 0, GENERIC_ALL);
        if !hdesk.is_null() {
            let _ = SetThreadDesktop(hdesk);
            CloseDesktop(hdesk);
        }
    }
}

#[cfg(not(windows))]
fn attach_input_desktop() {}

#[cfg(windows)]
struct TimerPeriodGuard;

#[cfg(windows)]
impl TimerPeriodGuard {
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
impl Drop for TimerPeriodGuard {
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
struct TimerPeriodGuard;
#[cfg(not(windows))]
impl TimerPeriodGuard {
    fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
struct DisplayModeGuard {
    prev_mode: Option<windows_sys::Win32::Graphics::Gdi::DEVMODEW>,
    used_flags: u32,
}

#[cfg(windows)]
impl DisplayModeGuard {
    fn apply(want_w: u32, want_h: u32, want_fps: u32) -> Self {
        use windows_sys::Win32::Graphics::Gdi::{
            ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_UPDATEREGISTRY, DEVMODEW,
            DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS,
        };

        let mut guard = Self {
            prev_mode: None,
            used_flags: 0,
        };
        if want_w == 0 || want_h == 0 {
            return guard;
        }

        unsafe {
            let mut cur: DEVMODEW = std::mem::zeroed();
            cur.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut cur) == 0 {
                return guard;
            }
            if cur.dmPelsWidth == want_w && cur.dmPelsHeight == want_h {
                info!(
                    "capture-agent: desktop already at {}x{}@{}Hz",
                    cur.dmPelsWidth, cur.dmPelsHeight, cur.dmDisplayFrequency
                );
                return guard;
            }

            // Find best matching mode for want_w x want_h (prefer highest refresh >= want_fps).
            let mut best: Option<DEVMODEW> = None;
            let mut idx = 0u32;
            loop {
                let mut dm: DEVMODEW = std::mem::zeroed();
                dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                if EnumDisplaySettingsW(std::ptr::null(), idx, &mut dm) == 0 {
                    break;
                }
                idx += 1;
                if dm.dmPelsWidth == want_w && dm.dmPelsHeight == want_h {
                    let take = match best {
                        None => true,
                        Some(b) => {
                            let cur_meets = dm.dmDisplayFrequency >= want_fps;
                            let best_meets = b.dmDisplayFrequency >= want_fps;
                            (cur_meets && !best_meets)
                                || (cur_meets == best_meets
                                    && dm.dmDisplayFrequency > b.dmDisplayFrequency)
                        }
                    };
                    if take {
                        best = Some(dm);
                    }
                }
            }

            let Some(target) = best else {
                info!(
                    "capture-agent: {}x{} not in display mode list, keeping {}x{}@{}Hz",
                    want_w, want_h, cur.dmPelsWidth, cur.dmPelsHeight, cur.dmDisplayFrequency
                );
                return guard;
            };

            // Try dynamic temporary mode switch (flags=0) first so crashes don't pollute the registry;
            // fall back to CDS_UPDATEREGISTRY only if the virtual display driver rejects dynamic mode.
            let mut flags = 0u32;
            let mut rc = ChangeDisplaySettingsExW(
                std::ptr::null(),
                &target,
                std::ptr::null_mut(),
                flags,
                std::ptr::null_mut(),
            );
            if rc != DISP_CHANGE_SUCCESSFUL {
                flags = CDS_UPDATEREGISTRY;
                rc = ChangeDisplaySettingsExW(
                    std::ptr::null(),
                    &target,
                    std::ptr::null_mut(),
                    flags,
                    std::ptr::null_mut(),
                );
            }
            if rc == DISP_CHANGE_SUCCESSFUL {
                info!(
                    "capture-agent: switched desktop {}x{}@{}Hz -> {}x{}@{}Hz (flags=0x{:x})",
                    cur.dmPelsWidth,
                    cur.dmPelsHeight,
                    cur.dmDisplayFrequency,
                    target.dmPelsWidth,
                    target.dmPelsHeight,
                    target.dmDisplayFrequency,
                    flags
                );
                guard.prev_mode = Some(cur);
                guard.used_flags = flags;
                std::thread::sleep(Duration::from_millis(250));
            } else {
                warn!("capture-agent: ChangeDisplaySettingsExW({}x{}) rc={}", want_w, want_h, rc);
            }
        }
        guard
    }

    /// Dynamically switches desktop resolution mid-session while preserving the
    /// original `prev_mode` so disconnect still restores the user's native display.
    /// Passing `(0, 0)` restores the original mode ("原生分辨率").
    fn switch_to(&mut self, want_w: u32, want_h: u32, want_fps: u32) -> bool {
        use windows_sys::Win32::Graphics::Gdi::{
            ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_UPDATEREGISTRY, DEVMODEW,
            DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS,
        };
        unsafe {
            if want_w == 0 || want_h == 0 {
                if let Some(prev) = self.prev_mode.take() {
                    let rc = ChangeDisplaySettingsExW(
                        std::ptr::null(),
                        &prev,
                        std::ptr::null_mut(),
                        self.used_flags,
                        std::ptr::null_mut(),
                    );
                    if rc == DISP_CHANGE_SUCCESSFUL {
                        info!(
                            "capture-agent: restored native desktop {}x{}@{}Hz",
                            prev.dmPelsWidth, prev.dmPelsHeight, prev.dmDisplayFrequency
                        );
                        std::thread::sleep(Duration::from_millis(180));
                        return true;
                    }
                    self.prev_mode = Some(prev);
                }
                return false;
            }

            let mut cur: DEVMODEW = std::mem::zeroed();
            cur.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut cur) == 0 {
                return false;
            }
            if cur.dmPelsWidth == want_w && cur.dmPelsHeight == want_h {
                return false;
            }

            let mut best: Option<DEVMODEW> = None;
            let mut idx = 0u32;
            loop {
                let mut dm: DEVMODEW = std::mem::zeroed();
                dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                if EnumDisplaySettingsW(std::ptr::null(), idx, &mut dm) == 0 {
                    break;
                }
                idx += 1;
                if dm.dmPelsWidth == want_w && dm.dmPelsHeight == want_h {
                    let take = match best {
                        None => true,
                        Some(b) => {
                            let cur_meets = dm.dmDisplayFrequency >= want_fps;
                            let best_meets = b.dmDisplayFrequency >= want_fps;
                            (cur_meets && !best_meets)
                                || (cur_meets == best_meets
                                    && dm.dmDisplayFrequency > b.dmDisplayFrequency)
                        }
                    };
                    if take {
                        best = Some(dm);
                    }
                }
            }
            let Some(target) = best else {
                warn!("capture-agent: dynamic switch {}x{} not supported by display", want_w, want_h);
                return false;
            };
            let mut flags = 0u32;
            let mut rc = ChangeDisplaySettingsExW(
                std::ptr::null(),
                &target,
                std::ptr::null_mut(),
                flags,
                std::ptr::null_mut(),
            );
            if rc != DISP_CHANGE_SUCCESSFUL {
                flags = CDS_UPDATEREGISTRY;
                rc = ChangeDisplaySettingsExW(
                    std::ptr::null(),
                    &target,
                    std::ptr::null_mut(),
                    flags,
                    std::ptr::null_mut(),
                );
            }
            if rc == DISP_CHANGE_SUCCESSFUL {
                if self.prev_mode.is_none() {
                    self.prev_mode = Some(cur);
                }
                self.used_flags = flags;
                info!(
                    "capture-agent: dynamically switched desktop {}x{} -> {}x{}@{}Hz",
                    cur.dmPelsWidth,
                    cur.dmPelsHeight,
                    target.dmPelsWidth,
                    target.dmPelsHeight,
                    target.dmDisplayFrequency
                );
                std::thread::sleep(Duration::from_millis(180));
                true
            } else {
                warn!("capture-agent: dynamic switch {}x{} rc={rc}", want_w, want_h);
                false
            }
        }
    }
}

#[cfg(windows)]
impl Drop for DisplayModeGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::ChangeDisplaySettingsExW;
        if let Some(prev) = self.prev_mode.take() {
            unsafe {
                let _ = ChangeDisplaySettingsExW(
                    std::ptr::null(),
                    &prev,
                    std::ptr::null_mut(),
                    self.used_flags,
                    std::ptr::null_mut(),
                );
            }
            info!(
                "capture-agent: restored desktop mode {}x{}@{}Hz",
                prev.dmPelsWidth, prev.dmPelsHeight, prev.dmDisplayFrequency
            );
        }
    }
}

#[cfg(not(windows))]
struct DisplayModeGuard;
#[cfg(not(windows))]
impl DisplayModeGuard {
    fn apply(_want_w: u32, _want_h: u32, _want_fps: u32) -> Self {
        Self
    }

    fn switch_to(&mut self, _want_w: u32, _want_h: u32, _want_fps: u32) -> bool {
        false
    }
}
/// QSV 2K60 ABR top. 10M looked blocky on dense text/3D motion; 18M+ pushed the
/// encoder into 7-14ms frames and dropped hfps. 14M is the measured middle ground.
const QSV_ABR_CAP_KBPS: u32 = 14_000;

fn clamp_abr_target_kbps(requested: u32, abr_only: bool, backend: EncoderBackend) -> u32 {
    let requested = requested.clamp(800, 60_000);
    if abr_only && backend == EncoderBackend::QuickSync {
        requested.min(QSV_ABR_CAP_KBPS)
    } else {
        requested
    }
}

/// Caps effective capture pacing when user requests >60fps over a bandwidth-constrained link so
/// every single frame retains enough bits-per-pixel to stay sharp without heavy quantization noise.
/// In explicit "流畅模式" (`quality_mode == 1`) or when bandwidth is ample, returns full `target_fps`.
fn clarity_paced_fps(
    target_fps: u32,
    target_kbps: u32,
    width: u32,
    height: u32,
    codec: VideoCodec,
    quality_mode: u8,
) -> u32 {
    let target_fps = target_fps.clamp(15, 144);
    if target_fps <= 60 || quality_mode == 1 {
        return target_fps;
    }
    let pixels = (width.max(640) as f64) * (height.max(360) as f64);
    let min_kbpf = match codec {
        VideoCodec::Hevc | VideoCodec::Av1 => (pixels * 0.018 / 1000.0).max(24.0),
        VideoCodec::H264 => (pixels * 0.025 / 1000.0).max(32.0),
        _ => return target_fps,
    };
    let max_crisp = ((target_kbps as f64) / min_kbpf).floor() as u32;
    max_crisp.clamp(45, target_fps)
}

/// Compensates NVENC/AMF/QSV CBR under-spend on variable-frame-rate desktops.
/// Hardware MF CBR computes per-frame budget as `MeanBitRate / MF_MT_FRAME_RATE`: when configured
/// at 144fps while the desktop or clarity pacer produces 60fps, uncompensated CBR wastes 58% of
/// available bandwidth and spikes QP into heavy grain/noise. Scaling `MeanBitRate` by
/// `configured_fps / actual_fps_ema` (with fast-attack decay on bursts) restores full sharpness
/// while keeping actual wire output pinned cleanly to `target_kbps`.
fn vfr_compensated_bitrate_bps(
    target_kbps: u32,
    configured_fps: u32,
    actual_fps_ema: f32,
    network_gated: bool,
) -> u32 {
    let base_bps = (target_kbps as u64).saturating_mul(1000);
    // Never inflate encoder bitrate when network credit pacing is active or ABR has pulled bitrate
    // below 4 Mbps (otherwise slow cross-region relays trigger a 2.5x frame-size explosion!).
    if network_gated || target_kbps < 4_000 {
        return (base_bps as u32).clamp(800_000, 60_000_000);
    }
    let cfg_fps = configured_fps.clamp(15, 144) as f64;
    let eff_actual = (actual_fps_ema as f64).clamp(38.0, cfg_fps.max(38.0));
    let ratio = (cfg_fps / eff_actual).clamp(1.0, 2.5);
    (((target_kbps as f64) * 1000.0 * ratio).round() as u32).clamp(800_000, 60_000_000)
}

/// Runs inside the active interactive user desktop session (Session 1+).
/// Connects back to Session-0 `UULiteService` over loopback TCP, runs ONE
/// persistent `DesktopStreamPipeline` on a dedicated thread, executes `SendInput`
/// in the interactive session, and syncs Session-1 clipboard bidirectionally.
pub async fn run_capture_agent(
    port: u16,
    token: String,
    want_width: u32,
    want_height: u32,
    fps: u32,
    kbps: u32,
    probe_wan: bool,
    prefer_codec: VideoCodec,
    view_only: bool,
    client_name: String,
) -> Result<()> {
    let _timer_guard = TimerPeriodGuard::new();
    input::set_per_monitor_dpi_aware();
    display::keep_display_awake();
    // Auto-recover ONLY if Windows currently has 0 attached desktop outputs (true headless state).
    // Never touches resolution or display topology when a monitor is already lit (game-safe!).
    if display::list_displays().is_empty() {
        let _ = display::recover_headless_display();
    }
    let display_guard = Arc::new(Mutex::new(DisplayModeGuard::apply(
        want_width,
        want_height,
        fps,
    )));
    let privacy_guard: Arc<Mutex<Option<PrivacyScreenGuard>>> = Arc::new(Mutex::new(None));
    let privacy_active = Arc::new(AtomicBool::new(false));
    let pending_params: Arc<Mutex<Option<(u32, u32, u32, u32, u8)>>> = Arc::new(Mutex::new(None));
    let pending_monitor: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    let pending_force_gdi: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
    let pending_codec: Arc<Mutex<Option<VideoCodec>>> = Arc::new(Mutex::new(None));
    let active_mon_rect: Arc<Mutex<(i32, i32, u32, u32)>> =
        Arc::new(Mutex::new((0, 0, 1920, 1080)));
    let audio_enabled = Arc::new(AtomicBool::new(true));
    let audio_bytes_sec = Arc::new(AtomicU64::new(0));
    let stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let _ = stream.set_nodelay(true);
    let (mut rd, mut wr) = stream.into_split();

    write_frame(
        &mut wr,
        &ControlMsg::Hello {
            room_token: token,
            client_id: "capture-agent".into(),
            client_name: "capture-agent".into(),
            view_only,
            takeover: false,
            want_width: 0,
            want_height: 0,
            want_fps: fps,
            want_kbps: kbps,
            prefer_codec: VideoCodec::H264,
        },
    )
    .await?;

    let force_idr = Arc::new(AtomicBool::new(false));
    let force_idr_in = force_idr.clone();
    // Source-side network credit gate (`seq < permit_seq`): updated live by host from viewer FrameAcks
    // so capture_agent NEVER encodes ahead of the network or fills loopback TCP buffers (0 slow-motion!).
    let permit_seq = Arc::new(AtomicU64::new(6));
    let permit_in = permit_seq.clone();
    let permit_bg = permit_seq.clone();
    let last_clip_hash = Arc::new(AtomicU64::new(0));
    let last_clip_in = last_clip_hash.clone();
    let last_img_clip_hash = Arc::new(AtomicU64::new(0));
    let last_img_clip_in = last_img_clip_hash.clone();
    let last_file_clip_hash = Arc::new(AtomicU64::new(0));
    let last_file_clip_in = last_file_clip_hash.clone();
    // Sequence + timestamp echo guard breaks lossy JPEG & CF_HDROP clipboard ping-pong loops.
    let remote_clip_seq = Arc::new(AtomicU32::new(0));
    let remote_clip_seq_in = remote_clip_seq.clone();
    let remote_clip_ms = Arc::new(AtomicU64::new(0));
    let remote_clip_ms_in = remote_clip_ms.clone();

    // Strictly decouple video (capacity 1 = ZERO stale-frame queue!) from control & audio
    // so video never builds a 24-frame backlog and never blocks cursor/telemetry/audio.
    let (out_tx, mut out_rx) = mpsc::channel::<AgentMsg>(32);
    let (video_out_tx, mut video_out_rx) = mpsc::channel::<VideoFrame>(1);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_on_eof = stop_flag.clone();
    // Always display a modern topmost Session-1 floating status card (live-updated for single/multi
    // watchers & controller, excluded from capture) so the local user always knows who is connected
    // and can cleanly terminate all sessions with one click.
    let init_watchers = if view_only {
        vec![client_name.clone()]
    } else {
        Vec::new()
    };
    let init_ctrl = if view_only {
        None
    } else {
        Some(client_name.as_str())
    };
    let ann_overlay = Arc::new(HostAnnotationOverlay::new((0, 0, 1920, 1080)));
    let host_banner = Arc::new(HostControlBanner::spawn(
        init_ctrl,
        &init_watchers,
        stop_flag.clone(),
        ann_overlay.clone(),
    ));
    let host_banner_in = host_banner.clone();
    // Gate audio/cursor/clipboard threads so `AgentMsg::Ready` is ALWAYS the first frame sent to host.
    let ready_sent = Arc::new(AtomicBool::new(false));

    // Dedicated Session-1 OS thread for SendInput, gamepad, clipboard writes, privacy screen & system actions:
    // attaches to the active input desktop once and re-attaches only on SendInput failure
    // (avoids 125+ OpenInputDesktop/SetThreadDesktop syscalls/sec & keeps Tokio non-blocking).
    let (inj_tx, inj_rx) = std::sync::mpsc::channel::<ControlMsg>();
    let inj_privacy = privacy_guard.clone();
    let inj_privacy_active = privacy_active.clone();
    let inj_out_tx = out_tx.clone();
    let inj_mon_rect = active_mon_rect.clone();
    let mut prepared_drop = None;
    let (drop_tx, drop_rx) = std::sync::mpsc::sync_channel::<(crate::drop_target::Target, String)>(16);
    let drop_seq = remote_clip_seq_in.clone();
    let drop_ms = remote_clip_ms_in.clone();
    std::thread::spawn(move || {
        attach_input_desktop();
        while let Ok((target, path)) = drop_rx.recv() {
            if target.deliver(std::path::Path::new(&path)) {
                drop_seq.store(clipboard::sequence(), Ordering::Release);
                drop_ms.store(now_us() / 1000, Ordering::Release);
            }
        }
    });
    // Serialize clipboard decode off the input thread. A burst of screenshots
    // must not create an unbounded number of full-sized bitmap allocations.
    let (image_tx, image_rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, Option<usize>)>(2);
    let remote_clip_seq_in_image = remote_clip_seq_in.clone();
    let remote_clip_ms_in_image = remote_clip_ms_in.clone();
    std::thread::spawn(move || {
        attach_input_desktop();
        while let Ok((jpeg, focus)) = image_rx.recv() {
            let written = match focus {
                Some(hwnd) => crate::drop_target::paste_image(&jpeg, hwnd),
                None => clipboard::write_image_jpeg(&jpeg).is_ok(),
            };
            if written {
                last_img_clip_in.store(clipboard::bytes_hash(&jpeg), Ordering::Release);
                remote_clip_seq_in_image.store(clipboard::sequence(), Ordering::Release);
                remote_clip_ms_in_image.store(now_us() / 1000, Ordering::Release);
            } else {
                warn!("capture-agent: clipboard image write failed");
            }
        }
    });
    let ann_inj = ann_overlay.clone();
    let ann_cap = ann_overlay.clone();
    let banner_inj = Arc::downgrade(&host_banner);
    let banner_cap = banner_inj.clone();
    let inj_thread = std::thread::spawn(move || {
        attach_input_desktop();
        let mut click_count: u64 = 0;
        let mut key_count: u64 = 0;
        let mut gamepad_host = VirtualGamepadHost::new();
        let mut buffered: Option<ControlMsg> = None;
        loop {
            let first = if let Some(m) = buffered.take() {
                m
            } else {
                match inj_rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                }
            };
            // Coalesce consecutive queued MouseMove / MouseRelative events so bursts never rubber-band.
            let msg = match first {
                ControlMsg::MouseMove { mut x, mut y } => {
                    while let Ok(peek) = inj_rx.try_recv() {
                        match peek {
                            ControlMsg::MouseMove { x: nx, y: ny } => {
                                x = nx;
                                y = ny;
                            }
                            other => {
                                buffered = Some(other);
                                break;
                            }
                        }
                    }
                    ControlMsg::MouseMove { x, y }
                }
                ControlMsg::MouseRelative { mut dx, mut dy } => {
                    while let Ok(peek) = inj_rx.try_recv() {
                        match peek {
                            ControlMsg::MouseRelative { dx: ndx, dy: ndy } => {
                                dx = dx.saturating_add(ndx);
                                dy = dy.saturating_add(ndy);
                            }
                            other => {
                                buffered = Some(other);
                                break;
                            }
                        }
                    }
                    ControlMsg::MouseRelative { dx, dy }
                }
                other => other,
            };
            match msg {
                ControlMsg::SetPrivacyScreen { enabled } => {
                    if enabled {
                        let mut slot = inj_privacy.lock().unwrap();
                        if slot.is_some() {
                            inj_privacy_active.store(true, Ordering::Release);
                            let _ = inj_out_tx.try_send(AgentMsg::Control(
                                ControlMsg::PrivacyScreenState {
                                    enabled: true,
                                    error: None,
                                },
                            ));
                        } else {
                            match PrivacyScreenGuard::enable() {
                                Ok(g) => {
                                    *slot = Some(g);
                                    inj_privacy_active.store(true, Ordering::Release);
                                    let _ = inj_out_tx.try_send(AgentMsg::Control(
                                        ControlMsg::PrivacyScreenState {
                                            enabled: true,
                                            error: None,
                                        },
                                    ));
                                }
                                Err(e) => {
                                    warn!("capture-agent: privacy screen failed: {e}");
                                    inj_privacy_active.store(false, Ordering::Release);
                                    let _ = inj_out_tx.try_send(AgentMsg::Control(
                                        ControlMsg::PrivacyScreenState {
                                            enabled: false,
                                            error: Some(e.to_string()),
                                        },
                                    ));
                                }
                            }
                        }
                    } else {
                        let _ = inj_privacy.lock().unwrap().take();
                        inj_privacy_active.store(false, Ordering::Release);
                        let _ = inj_out_tx.try_send(AgentMsg::Control(
                            ControlMsg::PrivacyScreenState {
                                enabled: false,
                                error: None,
                            },
                        ));
                    }
                }
                ControlMsg::HostAction { action } if !view_only => match action.as_str() {
                    "lock" => {
                        info!("capture-agent: executing remote LockWorkStation");
                        let _ = lock_workstation();
                    }
                    "wake_display" => {
                        info!("capture-agent: gently waking display");
                        display::wake_display_gentle();
                    }
                    "recover_display" => {
                        info!("capture-agent: running headless display recovery");
                        let _ = display::recover_headless_display();
                        let displays = display::list_displays();
                        let _ = inj_out_tx.try_send(AgentMsg::Control(ControlMsg::DisplayList {
                            displays,
                            active_index: 0,
                        }));
                    }
                    "reboot" | "shutdown" => {
                        info!("capture-agent: executing remote power action={action}");
                        let _ = input::execute_power_action(&action);
                    }
                    _ => {}
                },
                ControlMsg::ClipboardText { text } => {
                    let h = clipboard::text_hash(&text);
                    last_clip_in.store(h, Ordering::Relaxed);
                    match clipboard::write_text(&text) {
                        Ok(()) => {
                            remote_clip_seq_in.store(clipboard::sequence(), Ordering::Release);
                            remote_clip_ms_in.store(now_us() / 1000, Ordering::Release);
                            info!("capture-agent: wrote remote clipboard ({} bytes)", text.len())
                        }
                        Err(e) => warn!("capture-agent: clipboard write failed: {e}"),
                    }
                }
                ControlMsg::PrepareDrop { id, point } if !view_only => {
                    let rect = inj_mon_rect.lock().ok().map(|r| *r);
                    prepared_drop = crate::drop_target::Target::capture(point, rect).map(|t| (id, t));
                }
                ControlMsg::FinishDrop { id, path } if !view_only => {
                    if let Some((expected, target)) = prepared_drop.take() {
                        if id == expected { let _ = drop_tx.try_send((target, path)); }
                    }
                }
                ControlMsg::PasteImage { jpeg } if !view_only => {
                    if image_tx.try_send((jpeg, Some(crate::drop_target::foreground()))).is_err() {
                        warn!("capture-agent: paste queue full");
                    }
                }
                ControlMsg::ClipboardImage { jpeg } => {
                    let _ = image_tx.try_send((jpeg, None));
                }
                ControlMsg::ClipboardFiles { files } => {
                    match clipboard::stage_clipboard_files(&files) {
                        Ok(paths) => {
                            let h = clipboard::file_paths_hash(&paths);
                            last_file_clip_in.store(h, Ordering::Relaxed);
                            match clipboard::write_file_paths(&paths) {
                                Ok(()) => {
                                    remote_clip_seq_in
                                        .store(clipboard::sequence(), Ordering::Release);
                                    remote_clip_ms_in.store(now_us() / 1000, Ordering::Release);
                                    info!(
                                        "capture-agent: staged {} remote clipboard file(s) as CF_HDROP",
                                        paths.len()
                                    );
                                }
                                Err(e) => warn!("capture-agent: CF_HDROP write failed: {e}"),
                            }
                        }
                        Err(e) => warn!("capture-agent: clipboard file staging failed: {e}"),
                    }
                }
                ControlMsg::FilePush { name, data } => {
                    // NEVER block Session-1 mouse/keyboard injection or frame-credit loop on multi-MB disk I/O!
                    std::thread::spawn(move || {
                        if data.is_empty() {
                            if let Some(src_str) = name.strip_prefix("__LOCAL_COPY__:") {
                                let src = std::path::Path::new(src_str);
                                if let Some(saved) = clipboard::copy_file_to_user_desktop(src) {
                                    info!(
                                        "capture-agent: copied uploaded file to user Desktop: {}",
                                        saved.display()
                                    );
                                }
                                return;
                            }
                        }
                        if let Some(saved) = clipboard::save_file_to_user_desktop(&name, &data) {
                            info!(
                                "capture-agent: saved dragged file to user Desktop: {}",
                                saved.display()
                            );
                        }
                    });
                }
                ControlMsg::WatchAnnotation {
                    points,
                    color,
                    width,
                    fade_ms,
                    clear,
                } => {
                    let rect = inj_mon_rect
                        .lock()
                        .map(|r| *r)
                        .unwrap_or((0, 0, 1920, 1080));
                    ann_inj.set_monitor_rect(rect);
                    if clear {
                        ann_inj.clear();
                    } else {
                        ann_inj.push_stroke(points, color, width, fade_ms);
                    }
                    if let Some(banner) = banner_inj.upgrade() {
                        if let Some(banner) = banner.as_ref() {
                            banner.annotations_changed();
                        }
                    }
                }
                ControlMsg::MouseMove { x, y } if !view_only => {
                    let (mx, my, mw, mh) = inj_mon_rect
                        .lock()
                        .map(|r| *r)
                        .unwrap_or((0, 0, 1920, 1080));
                    if !input::inject_mouse_move_in_rect(x, y, mx, my, mw, mh) {
                        attach_input_desktop();
                        let _ = input::inject_mouse_move_in_rect(x, y, mx, my, mw, mh);
                    }
                }
                ControlMsg::MouseRelative { dx, dy } if !view_only => {
                    if !input::inject_mouse_relative(dx, dy) {
                        attach_input_desktop();
                        let _ = input::inject_mouse_relative(dx, dy);
                    }
                }
                ControlMsg::GamepadInput(st) if !view_only => {
                    gamepad_host.update(&st);
                }
                ControlMsg::MouseButton { button, down } if !view_only => {
                    if !input::inject_mouse_button(button, down) {
                        attach_input_desktop();
                        let _ = input::inject_mouse_button(button, down);
                    }
                    click_count += 1;
                    if click_count <= 30 || click_count % 100 == 0 {
                        info!(
                            "capture-agent: injected mouse button={} down={} ev#{}",
                            button, down, click_count
                        );
                    }
                }
                ControlMsg::MouseWheel { dx, dy } if !view_only => {
                    if !input::inject_mouse_wheel(dx, dy) {
                        attach_input_desktop();
                        let _ = input::inject_mouse_wheel(dx, dy);
                    }
                }
                ControlMsg::KeyEvent { vk, scan, down } if !view_only => {
                    if !input::inject_key(vk, scan, down) {
                        attach_input_desktop();
                        let _ = input::inject_key(vk, scan, down);
                    }
                    if down {
                        key_count += 1;
                        if key_count <= 20 || key_count % 50 == 0 {
                            info!(
                                "capture-agent: injected key vk=0x{:x} scan=0x{:x} key#{}",
                                vk, scan, key_count
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    });

    // Async TCP reader forwarding control/input messages to the dedicated Session-1 OS thread.
    let params_in = pending_params.clone();
    let mon_in = pending_monitor.clone();
    let gdi_in = pending_force_gdi.clone();
    let codec_in = pending_codec.clone();
    let audio_en_in = audio_enabled.clone();
    let game_activity = crate::game_budget::Activity::new();
    let game_input = game_activity.clone();
    let input_task = tokio::spawn(async move {
        while let Ok(msg) = read_frame::<_, ControlMsg>(&mut rd).await {
            game_input.input(&msg);
            match msg {
                ControlMsg::FrameAck { seq } => {
                    permit_in.fetch_max(seq, Ordering::Release);
                }
                ControlMsg::RequestKeyframe => {
                    force_idr_in.store(true, Ordering::Release);
                }
                ControlMsg::SetStreamParams {
                    width,
                    height,
                    fps,
                    kbps,
                    quality_mode,
                } => {
                    let abr_only = width == u32::MAX && height == u32::MAX && fps == 0;
                    if let Ok(mut p) = params_in.lock() {
                        *p = Some((width, height, fps, kbps, quality_mode));
                    }
                    if !abr_only {
                        force_idr_in.store(true, Ordering::Release);
                    }
                }
                ControlMsg::SelectMonitor { index } => {
                    if let Ok(mut m) = mon_in.lock() {
                        *m = Some(index);
                    }
                    force_idr_in.store(true, Ordering::Release);
                }
                ControlMsg::SetCaptureCompat { force_gdi } => {
                    if let Ok(mut g) = gdi_in.lock() {
                        *g = Some(force_gdi);
                    }
                    force_idr_in.store(true, Ordering::Release);
                }
                ControlMsg::SetPreferCodec { codec } => {
                    if let Ok(mut c) = codec_in.lock() {
                        *c = Some(codec);
                    }
                    force_idr_in.store(true, Ordering::Release);
                }
                ControlMsg::SetAudio { enabled } => {
                    audio_en_in.store(enabled, Ordering::Relaxed);
                }
                ControlMsg::HostBannerStatus {
                    controller,
                    watchers,
                } => {
                    if let Some(ref b) = *host_banner_in {
                        b.update(controller.as_deref(), &watchers);
                    }
                }
                ControlMsg::Reject { .. } => break,
                other => {
                    if inj_tx.send(other).is_err() {
                        break;
                    }
                }
            }
        }
        stop_on_eof.store(true, Ordering::Relaxed);
    });

    // Session-1 WASAPI loopback stereo audio thread (0 KB/s when silent, never stalls video).
    let audio_out_tx = out_tx.clone();
    let audio_bytes_tx = audio_bytes_sec.clone();
    let ready_aud = ready_sent.clone();
    let audio_thread = audio::spawn_wasapi_loopback(
        audio_enabled.clone(),
        stop_flag.clone(),
        move |pkt| {
            if !ready_aud.load(Ordering::Acquire) {
                return;
            }
            audio_bytes_tx.fetch_add(pkt.len() as u64, Ordering::Relaxed);
            let _ = audio_out_tx.try_send(AgentMsg::AudioDatagram(pkt));
        },
    );

    // Session-1 remote cursor shape & 60Hz position watcher (emits on move/shape change + 500ms
    // heartbeat when visible so view-only mode always displays the crisp remote pointer/crosshair).
    let cur_tx = out_tx.clone();
    let cur_stop = stop_flag.clone();
    let cur_mon_rect = active_mon_rect.clone();
    let ready_cur = ready_sent.clone();
    let cursor_thread = std::thread::spawn(move || {
        attach_input_desktop();
        let mut last_shape = u8::MAX;
        let mut last_vis = false;
        let mut last_qx: i32 = i32::MIN;
        let mut last_qy: i32 = i32::MIN;
        let mut last_pos_sent = Instant::now() - Duration::from_secs(1);
        while !cur_stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(16));
            if !ready_cur.load(Ordering::Acquire) {
                continue;
            }
            let (s, sx, sy) = cursor::current_cursor_state();
            let (mx, my, mw, mh) = cur_mon_rect
                .lock()
                .map(|r| *r)
                .unwrap_or((0, 0, 1920, 1080));
            let mw_f = mw.max(1) as f32;
            let mh_f = mh.max(1) as f32;
            let in_mon = sx >= mx && sy >= my && sx < mx + mw as i32 && sy < my + mh as i32;
            let vis = s != uu_proto::CURSOR_HIDDEN && in_mon;
            let nx = ((sx - mx) as f32 / mw_f).clamp(0.0, 1.0);
            let ny = ((sy - my) as f32 / mh_f).clamp(0.0, 1.0);
            let qx = sx - mx;
            let qy = sy - my;
            let moved = vis != last_vis || (vis && (qx != last_qx || qy != last_qy));
            let hb = vis && last_pos_sent.elapsed() >= Duration::from_millis(500);
            if moved || hb {
                last_vis = vis;
                last_qx = qx;
                last_qy = qy;
                last_pos_sent = Instant::now();
                let mut dg = Vec::with_capacity(12);
                dg.push(b'U');
                dg.push(b'C');
                dg.push((if vis { 0x80 } else { 0 }) | (s & 0x7F));
                dg.push(0);
                dg.extend_from_slice(&nx.to_le_bytes());
                dg.extend_from_slice(&ny.to_le_bytes());
                let _ = cur_tx.try_send(AgentMsg::AudioDatagram(dg));
            }
            if s != last_shape {
                last_shape = s;
                let _ = cur_tx.try_send(AgentMsg::Control(ControlMsg::CursorShape { shape: s }));
            }
        }
    });

    // Session-1 clipboard watcher (text + image CF_DIB, 300ms poll, sequence + hash echo suppression).
    let clip_tx = out_tx.clone();
    let clip_stop = stop_flag.clone();
    let clip_hash = last_clip_hash.clone();
    let img_clip_hash = last_img_clip_hash.clone();
    let file_clip_hash = last_file_clip_hash.clone();
    let clip_rseq = remote_clip_seq.clone();
    let clip_rms = remote_clip_ms.clone();
    let ready_clip = ready_sent.clone();
    let clip_thread = std::thread::spawn(move || {
        attach_input_desktop();
        let mut last_seq = clipboard::sequence();
        if let Some(init_files) = clipboard::read_file_paths() {
            file_clip_hash.store(clipboard::file_paths_hash(&init_files), Ordering::Relaxed);
        } else if let Some(init_txt) = clipboard::read_text() {
            clip_hash.store(clipboard::text_hash(&init_txt), Ordering::Relaxed);
        } else if let Some(init_img) = clipboard::read_image_jpeg() {
            img_clip_hash.store(clipboard::bytes_hash(&init_img), Ordering::Relaxed);
        }
        while !clip_stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(300));
            if !ready_clip.load(Ordering::Acquire) {
                continue;
            }
            let seq = clipboard::sequence();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;
            // Suppress echo of clipboard changes written by remote peer (critical for lossy JPEG & CF_HDROP!).
            let now_ms = now_us() / 1000;
            if (seq != 0 && seq == clip_rseq.load(Ordering::Acquire))
                || now_ms.saturating_sub(clip_rms.load(Ordering::Acquire)) < 1_200
            {
                continue;
            }
            if let Some(paths) = clipboard::read_file_paths() {
                let h = clipboard::file_paths_hash(&paths);
                if file_clip_hash.swap(h, Ordering::Relaxed) != h {
                    if let Some(files) =
                        clipboard::collect_clipboard_files(&paths, clipboard::MAX_CLIP_FILES_BYTES)
                    {
                        info!(
                            "capture-agent: sending {} local clipboard file(s)",
                            files.len()
                        );
                        if clip_tx
                            .blocking_send(AgentMsg::Control(ControlMsg::ClipboardFiles { files }))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                continue;
            }
            if let Some(text) = clipboard::read_text().filter(|_| !clipboard::has_bitmap()) {
                if !text.is_empty() {
                    let h = clipboard::text_hash(&text);
                    if clip_hash.swap(h, Ordering::Relaxed) != h {
                        info!("capture-agent: sending local clipboard ({} bytes)", text.len());
                        if clip_tx
                            .blocking_send(AgentMsg::Control(ControlMsg::ClipboardText { text }))
                            .is_err()
                        {
                            break;
                        }
                    }
                    continue;
                }
            }
            if let Some(jpeg) = clipboard::read_image_jpeg() {
                let h = clipboard::bytes_hash(&jpeg);
                if img_clip_hash.swap(h, Ordering::Relaxed) != h {
                    info!(
                        "capture-agent: sending local clipboard image ({} bytes)",
                        jpeg.len()
                    );
                    if clip_tx
                        .blocking_send(AgentMsg::Control(ControlMsg::ClipboardImage { jpeg }))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    // Persistent capture + encode thread.
    let stop_bg = stop_flag.clone();
    let frame_tx = out_tx.clone();
    let vid_tx = video_out_tx.clone();
    let force_idr_bg = force_idr.clone();
    let params_bg = pending_params.clone();
    let mon_bg = pending_monitor.clone();
    let gdi_bg = pending_force_gdi.clone();
    let codec_bg = pending_codec.clone();
    let mon_rect_bg = active_mon_rect.clone();
    let audio_bytes_bg = audio_bytes_sec.clone();
    let display_bg = display_guard.clone();
    let privacy_bg = privacy_guard.clone();
    let privacy_active_bg = privacy_active.clone();
    let ready_cap = ready_sent.clone();
    let cap_thread = std::thread::spawn(move || {
        attach_input_desktop();
        let mut target_kbps = kbps.clamp(800, 60_000);
        let init_bitrate_bps = target_kbps.saturating_mul(1000);
        let mut cur_codec_pref = prefer_codec;
        let mut pipe = match DesktopStreamPipeline::new_with_opts(
            cur_codec_pref,
            fps,
            init_bitrate_bps,
            0,
            false,
        ) {
            Ok(p) => p,
            Err(e) => {
                warn!("capture-agent pipeline init failed: {e}");
                return;
            }
        };
        if let Ok(mut r) = mon_rect_bg.lock() {
            *r = pipe.monitor_rect();
            ann_cap.set_monitor_rect(*r);
        }
        let (init_w, init_h) = pipe.dimensions();
        let mut last_enc_dims = (init_w, init_h);
        let mut eff_fps = if pipe.backend() == EncoderBackend::MfSoftwareH264 {
            fps.clamp(15, 60)
        } else {
            fps.clamp(15, 144)
        };
        target_kbps = uu_net::video_rate::startup_kbps(
            target_kbps, eff_fps, probe_wan,
            matches!(pipe.backend(), EncoderBackend::Nvenc | EncoderBackend::Amf),
        );
        let mut cur_quality_mode: u8 = 0;
        let mut paced_fps = clarity_paced_fps(
            eff_fps,
            target_kbps,
            init_w,
            init_h,
            pipe.codec(),
            cur_quality_mode,
        );
        let mut vfr_fps_ema: f32 = paced_fps as f32;
        let mut vfr_frames: u32 = 0;
        let mut vfr_gate_waits: u32 = 0;
        let mut vfr_win = Instant::now();
        let mut applied_enc_bps: u32 =
            vfr_compensated_bitrate_bps(target_kbps, eff_fps, vfr_fps_ema, false);
        if applied_enc_bps != init_bitrate_bps {
            pipe.set_bitrate(applied_enc_bps);
        }
        info!(
            "capture-agent pipeline active: {}x{} codec={:?} backend={:?} zero_copy_gpu={} eff_fps={} paced_fps={} kbps={}",
            init_w,
            init_h,
            pipe.codec(),
            pipe.backend(),
            pipe.is_zero_copy_gpu(),
            eff_fps,
            paced_fps,
            applied_enc_bps / 1000
        );

        // Immediately notify host with real desktop geometry & active encoder backend.
        if frame_tx
            .blocking_send(AgentMsg::Ready {
                width: init_w,
                height: init_h,
                fps: eff_fps,
                codec: pipe.codec(),
                backend: pipe.backend(),
            })
            .is_err()
        {
            return;
        }
        // Release audio/cursor/clipboard threads now that `AgentMsg::Ready` is enqueued first.
        ready_cap.store(true, Ordering::Release);
        // Push full display list right away so viewer can render multi-monitor tabs.
        let _ = frame_tx.try_send(AgentMsg::Control(ControlMsg::DisplayList {
            displays: display::list_displays(),
            active_index: pipe.monitor_index(),
        }));

        let mut seq: u64 = 0;
        let mut stat_frames: u64 = 0;
        let mut stat_bytes: u64 = 0;
        let mut stat_work_us: u64 = 0;
        let mut stat_acq_us: u64 = 0;
        let mut stat_copy_us: u64 = 0;
        let mut stat_map_us: u64 = 0;
        let mut stat_enc_us: u64 = 0;
        let mut stat_dirty_rects: u64 = 0;
        let mut stat_move_rects: u64 = 0;
        let mut stat_full_copies: u64 = 0;
        let mut stat_win = Instant::now();

        // 1Hz rolling telemetry window for the viewer's Pro performance HUD.
        let mut tel_frames: u64 = 0;
        let mut tel_bytes: u64 = 0;
        let mut tel_acq_us: u64 = 0;
        let mut tel_copy_us: u64 = 0;
        let mut tel_map_us: u64 = 0;
        let mut tel_enc_us: u64 = 0;
        let mut tel_dirty_rects: u64 = 0;
        let mut tel_last_q: u8 = 0;
        let mut tel_last_c444: bool = false;
        let mut tel_last_macro: u16 = 0;
        let mut tel_win = Instant::now();

        let mut governor = crate::game_budget::Governor::new(game_activity);
        let mut last_wake_keep = Instant::now();
        let mut last_sent_at = Instant::now();
        let mut gate_waits: u64 = 0;
        let mut consecutive_cap_errs: u32 = 0;

        while !stop_bg.load(Ordering::Relaxed) {
            if last_wake_keep.elapsed() >= Duration::from_secs(30) {
                display::keep_display_awake();
                last_wake_keep = Instant::now();
            }
            // Live monitor switch.
            if let Some(mon_idx) = mon_bg.lock().ok().and_then(|mut g| g.take()) {
                if let Err(e) = pipe.set_monitor(mon_idx) {
                    warn!("capture-agent: monitor switch {mon_idx} failed: {e}");
                } else {
                    pipe.set_quality_mode(cur_quality_mode);
                    let (mw, mh) = pipe.dimensions();
                    last_enc_dims = (mw, mh);
                    paced_fps = clarity_paced_fps(
                        eff_fps,
                        target_kbps,
                        mw,
                        mh,
                        pipe.codec(),
                        cur_quality_mode,
                    );
                    applied_enc_bps = vfr_compensated_bitrate_bps(
                        target_kbps,
                        eff_fps,
                        vfr_fps_ema,
                        vfr_gate_waits >= 6 || governor.effective(paced_fps) < paced_fps,
                    );
                    pipe.set_bitrate(applied_enc_bps);
                    let rect = pipe.monitor_rect();
                    if let Ok(mut r) = mon_rect_bg.lock() {
                        *r = rect;
                    }
                    ann_cap.set_monitor_rect(rect);
                    ann_cap.clear();
                    if let Some(banner) = banner_cap.upgrade() {
                        if let Some(banner) = banner.as_ref() {
                            banner.annotations_changed();
                        }
                    }
                    pipe.force_keyframe();
                    // Gently nudge DWM so a completely static secondary monitor delivers frame 0 right away.
                    display::wake_display_gentle();
                    info!(
                        "capture-agent: switched monitor -> idx={} rect={:?} codec={:?}/{:?} zero_copy={}",
                        pipe.monitor_index(),
                        rect,
                        pipe.codec(),
                        pipe.backend(),
                        pipe.is_zero_copy_gpu()
                    );
                    let _ = frame_tx.try_send(AgentMsg::Control(ControlMsg::DisplayList {
                        displays: display::list_displays(),
                        active_index: pipe.monitor_index(),
                    }));
                }
            }
            // Live anti-black-screen GDI compatibility toggle.
            if let Some(fgdi) = gdi_bg.lock().ok().and_then(|mut g| g.take()) {
                if let Err(e) = pipe.set_force_gdi(fgdi) {
                    warn!("capture-agent: set_force_gdi({fgdi}) failed: {e}");
                } else {
                    pipe.set_quality_mode(cur_quality_mode);
                    pipe.force_keyframe();
                }
            }
            // Live codec preference switch (Auto/H.265/H.264/TileJpeg).
            // Uses `pipe.set_codec` which drops the existing DXGI OutputDuplication + HW MFT BEFORE
            // opening the new pipeline (avoiding E_ACCESSDENIED -> CPU TileJpeg fallback!).
            if let Some(new_c) = codec_bg.lock().ok().and_then(|mut g| g.take()) {
                cur_codec_pref = new_c;
                match pipe.set_codec(cur_codec_pref) {
                    Ok(()) => {
                        pipe.set_quality_mode(cur_quality_mode);
                        paced_fps = clarity_paced_fps(
                            eff_fps,
                            target_kbps,
                            last_enc_dims.0,
                            last_enc_dims.1,
                            pipe.codec(),
                            cur_quality_mode,
                        );
                        vfr_fps_ema = vfr_fps_ema.min(paced_fps as f32);
                        applied_enc_bps = if pipe.backend() == EncoderBackend::QuickSync {
                            target_kbps.saturating_mul(1000)
                        } else {
                            vfr_compensated_bitrate_bps(
                                target_kbps,
                                eff_fps,
                                vfr_fps_ema,
                                vfr_gate_waits >= 6 || governor.effective(paced_fps) < paced_fps,
                            )
                        };
                        pipe.set_bitrate(applied_enc_bps);
                        pipe.force_keyframe();
                        if let Ok(mut r) = mon_rect_bg.lock() {
                            *r = pipe.monitor_rect();
                        }
                        info!(
                            "capture-agent: switched codec pref {:?} -> active {:?}/{:?} zero_copy={}",
                            cur_codec_pref,
                            pipe.codec(),
                            pipe.backend(),
                            pipe.is_zero_copy_gpu()
                        );
                    }
                    Err(e) => warn!("capture-agent: codec switch {:?} failed: {e}", new_c),
                }
            }
            // Apply any live resolution / fps / quality / bitrate switch requested by the controller or ABR.
            let pending = params_bg.lock().ok().and_then(|mut g| g.take());
            if let Some((pw, ph, pfps, pkbps, pqmode)) = pending {
                let abr_only = pw == u32::MAX && ph == u32::MAX && pfps == 0;
                if pfps > 0 {
                    eff_fps = if pipe.backend() == EncoderBackend::MfSoftwareH264 {
                        pfps.clamp(15, 60)
                    } else {
                        pfps.clamp(15, 144)
                    };
                    if eff_fps != pipe.fps() {
                        // Rebuild hardware MFT with the exact new FPS so NVENC CBR timestamps
                        // match wall-clock rate (prevents 144/60 = 2.4x bitrate explosion!).
                        if let Err(e) = pipe.set_fps(eff_fps) {
                            warn!("capture-agent: pipe.set_fps({eff_fps}) failed: {e}");
                        } else {
                            pipe.set_quality_mode(cur_quality_mode);
                            if let Ok(mut r) = mon_rect_bg.lock() {
                                *r = pipe.monitor_rect();
                            }
                            info!("capture-agent: reconfigured encoder MFT to {eff_fps}fps");
                        }
                    }
                }
                if pkbps > 0 {
                    target_kbps = clamp_abr_target_kbps(pkbps, abr_only, pipe.backend());
                }
                if pqmode != u8::MAX {
                    cur_quality_mode = pqmode.min(4);
                    pipe.set_quality_mode(cur_quality_mode);
                }
                paced_fps = clarity_paced_fps(
                    eff_fps,
                    target_kbps,
                    last_enc_dims.0,
                    last_enc_dims.1,
                    pipe.codec(),
                    cur_quality_mode,
                );
                vfr_fps_ema = vfr_fps_ema.min(paced_fps as f32);
                let desired_enc_bps = if pipe.backend() == EncoderBackend::QuickSync {
                    // Intel QuickSync MFT ignores runtime ICodecAPI changes and requires full
                    // pipeline teardown/rebuild to change bitrate: NEVER feed transient 120ms
                    // VFR multipliers into QuickSync or brief FPS dips trigger 1.5s rebuild hitches!
                    target_kbps.saturating_mul(1000)
                } else {
                    vfr_compensated_bitrate_bps(
                        target_kbps,
                        eff_fps,
                        vfr_fps_ema,
                        vfr_gate_waits >= 6 || governor.effective(paced_fps) < paced_fps,
                    )
                };
                if desired_enc_bps != applied_enc_bps || pkbps > 0 || pfps > 0 {
                    if !abr_only && pkbps > 0 {
                        pipe.set_bitrate_explicit(desired_enc_bps);
                    } else {
                        pipe.set_bitrate(desired_enc_bps);
                    }
                    applied_enc_bps = desired_enc_bps;
                }
                if !abr_only {
                    let switched = if pw == u32::MAX && ph == u32::MAX {
                        false
                    } else {
                        display_bg
                            .lock()
                            .map(|mut dg| dg.switch_to(pw, ph, eff_fps))
                            .unwrap_or(false)
                    };
                    if switched {
                        if let Ok(mut r) = mon_rect_bg.lock() {
                            *r = pipe.monitor_rect();
                        }
                        if let Ok(slot) = privacy_bg.lock() {
                            if let Some(ref pg) = *slot {
                                pg.refresh_bounds();
                            }
                        }
                    }
                    pipe.force_keyframe();
                    info!(
                        "capture-agent: applied live params req={}x{} fps={} kbps={} quality_mode={}",
                        pw, ph, eff_fps, target_kbps, cur_quality_mode
                    );
                }
            }

            // Emit 1Hz host pipeline telemetry even when the desktop is idle.
            let tel_el = tel_win.elapsed();
            if tel_el >= Duration::from_secs(1) {
                let secs = tel_el.as_secs_f32().max(0.001);
                let denom = tel_frames.max(1) as f32;
                let ab = audio_bytes_bg.swap(0, Ordering::Relaxed);
                let audio_kbps = (((ab as f64) * 8.0) / (secs as f64 * 1000.0)).round() as u16;
                let tel = HostTelemetry {
                    acq_ms: if tel_frames > 0 { (tel_acq_us as f32 / denom) / 1000.0 } else { 0.0 },
                    copy_ms: if tel_frames > 0 { (tel_copy_us as f32 / denom) / 1000.0 } else { 0.0 },
                    map_ms: if tel_frames > 0 { (tel_map_us as f32 / denom) / 1000.0 } else { 0.0 },
                    enc_ms: if tel_frames > 0 { (tel_enc_us as f32 / denom) / 1000.0 } else { 0.0 },
                    avg_frame_bytes: if tel_frames > 0 { (tel_bytes / tel_frames) as u32 } else { 0 },
                    capture_fps: tel_frames as f32 / secs,
                    dirty_rects: if tel_frames > 0 { tel_dirty_rects as f32 / denom } else { 0.0 },
                    macro_rects: tel_last_macro,
                    jpeg_q: tel_last_q,
                    chroma_444: tel_last_c444,
                    zero_copy_gpu: pipe.is_zero_copy_gpu(),
                    is_dxgi: pipe.is_dxgi(),
                    privacy_active: privacy_active_bg.load(Ordering::Acquire),
                    quality_mode: cur_quality_mode,
                    target_fps: governor.effective(eff_fps),
                    target_kbps,
                    audio_kbps,
                    black_screen_guard: pipe.black_screen_guard(),
                    active_monitor: pipe.monitor_index() as u8,
                };
                let _ = frame_tx.try_send(AgentMsg::Control(ControlMsg::HostTelemetry(tel)));
                tel_frames = 0;
                tel_bytes = 0;
                tel_acq_us = 0;
                tel_copy_us = 0;
                tel_map_us = 0;
                tel_enc_us = 0;
                tel_dirty_rects = 0;
                tel_win = Instant::now();
            }

            // Rolling 120ms VFR bitrate compensation (fast-attack on motion bursts, slow-decay on idle)
            // so 60Hz desktops / clarity-paced high-FPS sessions inside a 144fps MFT never starve per-frame bits.
            // Skip on Intel QuickSync because QSV ignores runtime SetValue and VFR boosts must never trigger rebuilds.
            let vfr_el = vfr_win.elapsed();
            if vfr_el >= Duration::from_millis(120) {
                let inst_fps = (vfr_frames as f32) / vfr_el.as_secs_f32().max(0.05);
                if inst_fps > vfr_fps_ema {
                    vfr_fps_ema = (vfr_fps_ema * 0.25 + inst_fps * 0.75).min(eff_fps as f32);
                } else {
                    vfr_fps_ema = (vfr_fps_ema * 0.78 + inst_fps * 0.22).max(20.0);
                }
                if pipe.backend() != EncoderBackend::QuickSync {
                    let net_gated = vfr_gate_waits >= 6 || governor.effective(paced_fps) < paced_fps;
                    let desired_enc_bps =
                        vfr_compensated_bitrate_bps(target_kbps, eff_fps, vfr_fps_ema, net_gated);
                    if desired_enc_bps.abs_diff(applied_enc_bps)
                        >= (applied_enc_bps / 16).max(200_000)
                    {
                        pipe.set_bitrate(desired_enc_bps);
                        applied_enc_bps = desired_enc_bps;
                    }
                }
                vfr_frames = 0;
                vfr_gate_waits = 0;
                vfr_win = Instant::now();
            }

            // Source-side credit pacing: never capture/encode ahead of the viewer FrameAck window.
            // While gated, WDDM/DXGI coalesces intermediate frames at 0 cost so the next capture is
            // ALWAYS the freshest right-now frame (eliminates loopback TCP backlog & slow-motion!).
            let cur_permit = permit_bg.load(Ordering::Acquire);
            if seq >= cur_permit && last_sent_at.elapsed() < Duration::from_millis(350) {
                gate_waits = gate_waits.saturating_add(1);
                vfr_gate_waits = vfr_gate_waits.saturating_add(1);
                std::thread::sleep(Duration::from_millis(1));
                continue;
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
                    consecutive_cap_errs = 0;
                    let drained_queued = enc.acq_us == 0 && enc.enc_us == 0;
                    if (enc.width, enc.height) != last_enc_dims && enc.width > 0 && enc.height > 0 {
                        last_enc_dims = (enc.width, enc.height);
                        if let Ok(mut r) = mon_rect_bg.lock() {
                            *r = pipe.monitor_rect();
                        }
                        let _ = frame_tx.try_send(AgentMsg::Control(ControlMsg::DisplayList {
                            displays: display::list_displays(),
                            active_index: pipe.monitor_index(),
                        }));
                    }
                    seq += 1;
                    vfr_frames = vfr_frames.saturating_add(1);
                    stat_frames += 1;
                    stat_bytes += enc.data.len() as u64;
                    stat_work_us += t0.elapsed().as_micros() as u64;
                    stat_acq_us += enc.acq_us;
                    stat_copy_us += enc.copy_us;
                    stat_map_us += enc.map_us;
                    stat_enc_us += enc.enc_us;
                    stat_dirty_rects += enc.dirty_rects as u64;
                    stat_move_rects += enc.move_rects as u64;
                    if enc.full_copy {
                        stat_full_copies += 1;
                    }
                    tel_frames += 1;
                    tel_bytes += enc.data.len() as u64;
                    tel_acq_us += enc.acq_us;
                    tel_copy_us += enc.copy_us;
                    tel_map_us += enc.map_us;
                    tel_enc_us += enc.enc_us;
                    tel_dirty_rects += enc.dirty_rects as u64;
                    tel_last_q = enc.jpeg_q;
                    tel_last_c444 = enc.chroma_444;
                    tel_last_macro = enc.macro_rects;
                    if stat_win.elapsed() >= Duration::from_secs(5) {
                        let denom = stat_frames.max(1) as f64;
                        let avg_b = stat_bytes / stat_frames.max(1);
                        let avg_ms = (stat_work_us as f64 / denom) / 1000.0;
                        let acq_ms = (stat_acq_us as f64 / denom) / 1000.0;
                        let copy_ms = (stat_copy_us as f64 / denom) / 1000.0;
                        let map_ms = (stat_map_us as f64 / denom) / 1000.0;
                        let enc_ms = (stat_enc_us as f64 / denom) / 1000.0;
                        info!(
                            "capture-agent stats: seq={} permit={} gate_ms={} {}x{} fps~{:.1} avg_work={:.1}ms acq_ms={:.2} copy_ms={:.2} map_ms={:.2} enc_ms={:.2} dirty={:.1} move={:.1} full={} avg_frame={}B",
                            seq,
                            permit_bg.load(Ordering::Relaxed),
                            gate_waits,
                            enc.width,
                            enc.height,
                            stat_frames as f64 / stat_win.elapsed().as_secs_f64(),
                            avg_ms,
                            acq_ms,
                            copy_ms,
                            map_ms,
                            enc_ms,
                            stat_dirty_rects as f64 / denom,
                            stat_move_rects as f64 / denom,
                            stat_full_copies,
                            avg_b
                        );
                        gate_waits = 0;
                        stat_frames = 0;
                        stat_bytes = 0;
                        stat_work_us = 0;
                        stat_acq_us = 0;
                        stat_copy_us = 0;
                        stat_map_us = 0;
                        stat_enc_us = 0;
                        stat_dirty_rects = 0;
                        stat_move_rects = 0;
                        stat_full_copies = 0;
                        stat_win = Instant::now();
                    }
                    let pkt = VideoFrame {
                        seq,
                        ts_us: now_us(),
                        width: enc.width,
                        height: enc.height,
                        codec: enc.codec,
                        keyframe: enc.keyframe,
                        data: enc.data,
                    };
                    if vid_tx.blocking_send(pkt).is_err() {
                        break;
                    }
                    last_sent_at = Instant::now();
                    // Never sleep a full frame interval after draining an already-encoded queued FIFO packet.
                    if drained_queued {
                        continue;
                    }
                }
                Err(e) => {
                    consecutive_cap_errs = consecutive_cap_errs.saturating_add(1);
                    warn!("capture-agent frame error (#{consecutive_cap_errs}): {e}");
                    if consecutive_cap_errs >= 3 {
                        consecutive_cap_errs = 0;
                        warn!("capture-agent: rebuilding GPU capture/encode pipeline after repeated errors");
                        match pipe.rebuild() {
                            Ok(()) => {
                                pipe.set_quality_mode(cur_quality_mode);
                                pipe.force_keyframe();
                                if let Ok(mut r) = mon_rect_bg.lock() {
                                    *r = pipe.monitor_rect();
                                }
                                info!(
                                    "capture-agent: pipeline rebuilt cleanly (codec={:?} backend={:?} zero_copy={})",
                                    pipe.codec(),
                                    pipe.backend(),
                                    pipe.is_zero_copy_gpu()
                                );
                            }
                            Err(re) => {
                                warn!("capture-agent: pipeline rebuild failed: {re}");
                                std::thread::sleep(Duration::from_millis(250));
                            }
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(60));
                    }
                }
            }
            governor.pace(t0, paced_fps);
        }
    });

    drop(out_tx);
    drop(video_out_tx);
    loop {
        if input_task.is_finished() || stop_flag.load(Ordering::Relaxed) {
            break;
        }
        let msg = tokio::select! {
            biased;
            c = out_rx.recv() => match c {
                Some(m) => m,
                None => break,
            },
            v = video_out_rx.recv() => match v {
                Some(vf) => AgentMsg::Video(vf),
                None => break,
            },
            _ = tokio::time::sleep(Duration::from_millis(100)) => continue,
        };
        if write_frame(&mut wr, &msg).await.is_err() {
            break;
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    input_task.abort();
    let _ = input_task.await;
    drop(host_banner);
    drop(out_rx);
    drop(video_out_rx);
    let _ = cap_thread.join();
    let _ = inj_thread.join();
    let _ = audio_thread.join();
    let _ = cursor_thread.join();
    // Guarantee privacy shield is always torn down on disconnect/exit.
    if let Ok(mut slot) = privacy_guard.lock() {
        let _ = slot.take();
    }
    let _ = clip_thread.join();
    Ok(())
}

/// Waits up to `grace_ms` for a capture-agent process to exit cleanly (allowing
/// `DisplayModeGuard::drop` to restore desktop resolution), then force-terminates it.
pub fn wait_or_terminate_agent_pid(pid: u32, grace_ms: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE,
        };
        const WAIT_OBJECT_0: u32 = 0;
        let h = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            if grace_ms == 0 || WaitForSingleObject(h, grace_ms) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(h, 0);
            }
            CloseHandle(h);
        } else {
            terminate_agent_pid(pid);
        }
    }
}

/// Terminates a previously spawned capture-agent process cleanly by PID.
pub fn terminate_agent_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            let _ = TerminateProcess(h, 0);
            CloseHandle(h);
        }
    }
}

pub fn codec_cli_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Hevc => "hevc",
        VideoCodec::TileJpeg => "tile",
        _ => "h264",
    }
}

pub fn parse_codec_cli(s: &str) -> VideoCodec {
    match s.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "h.265" => VideoCodec::Hevc,
        "tile" | "tilejpeg" => VideoCodec::TileJpeg,
        _ => VideoCodec::H264,
    }
}

/// Spawns `uulite.exe --capture-agent ...` inside the active interactive user
/// desktop session (`winsta0\default`) from Session 0, returning the spawned PID.
#[allow(clippy::too_many_arguments)]
pub fn spawn_in_user_session(
    port: u16,
    token: &str,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    probe_wan: bool,
    prefer_codec: VideoCodec,
    view_only: bool,
    client_name: &str,
) -> Result<u32> {
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let safe_client: String = client_name
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\0' | '\\'))
        .take(48)
        .collect();
    let codec_arg = codec_cli_name(prefer_codec);
    #[cfg(windows)]
    {
        win_spawn(
            &exe,
            port,
            token,
            width,
            height,
            fps,
            kbps,
            probe_wan,
            codec_arg,
            view_only,
            &safe_client,
        )
    }
    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new(&exe);
        cmd.args([
            "--capture-agent",
            "--port",
            &port.to_string(),
            "--secret",
            token,
            "--width",
            &width.to_string(),
            "--height",
            &height.to_string(),
            "--fps",
            &fps.to_string(),
            "--kbps",
            &kbps.to_string(),
            "--codec",
            codec_arg,
            "--client-name",
            &safe_client,
        ]);
        if probe_wan {
            cmd.arg("--probe-wan");
        }
        if view_only {
            cmd.arg("--view-only");
        }
        let child = cmd.spawn()?;
        Ok(child.id())
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn win_spawn(
    bin: &str,
    port: u16,
    token: &str,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    probe_wan: bool,
    codec_arg: &str,
    view_only: bool,
    client_name: &str,
) -> Result<u32> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, DuplicateTokenEx, GetTokenInformation, LookupPrivilegeValueW,
        SecurityImpersonation, SetTokenInformation, TokenLinkedToken, TokenPrimary,
        TokenSessionId, TokenUIAccess, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_ALL_ACCESS, TOKEN_LINKED_TOKEN, TOKEN_PRIVILEGES,
        TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSActive, WTSDisconnected, WTSEnumerateSessionsW, WTSFreeMemory,
        WTSGetActiveConsoleSessionId, WTSQueryUserToken, WTS_CURRENT_SERVER_HANDLE,
        WTS_SESSION_INFOW,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, CREATE_NO_WINDOW,
        CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    unsafe fn enable_privileges() {
        let mut proc_tok: HANDLE = ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut proc_tok,
        ) == 0
        {
            warn!("win_spawn: OpenProcessToken failed (err={})", GetLastError());
            return;
        }
        for name in [
            "SeAssignPrimaryTokenPrivilege",
            "SeIncreaseQuotaPrivilege",
            "SeTcbPrivilege",
        ] {
            let wide = to_wide(name);
            let mut luid: LUID = std::mem::zeroed();
            if LookupPrivilegeValueW(ptr::null(), wide.as_ptr(), &mut luid) != 0 {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                AdjustTokenPrivileges(proc_tok, 0, &tp, 0, ptr::null_mut(), ptr::null_mut());
                let err = GetLastError();
                if err != 0 {
                    warn!("win_spawn: AdjustTokenPrivileges({name}) err={err}");
                }
            }
        }
        CloseHandle(proc_tok);
    }

    unsafe fn pick_interactive_session() -> Option<u32> {
        let mut sessions_ptr: *mut WTS_SESSION_INFOW = ptr::null_mut();
        let mut count: u32 = 0;
        let mut active_id: Option<u32> = None;
        let mut disconnected_id: Option<u32> = None;

        if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions_ptr, &mut count) != 0
            && !sessions_ptr.is_null()
        {
            let slice = std::slice::from_raw_parts(sessions_ptr, count as usize);
            for s in slice {
                if s.SessionId == 0 {
                    continue;
                }
                if s.State == WTSActive && active_id.is_none() {
                    active_id = Some(s.SessionId);
                } else if s.State == WTSDisconnected && disconnected_id.is_none() {
                    disconnected_id = Some(s.SessionId);
                }
            }
            WTSFreeMemory(sessions_ptr as *mut _);
        }

        if let Some(id) = active_id {
            return Some(id);
        }
        let console = WTSGetActiveConsoleSessionId();
        if console != 0 && console != 0xFFFF_FFFF {
            return Some(console);
        }
        disconnected_id
    }

    let t0 = Instant::now();
    unsafe {
        enable_privileges();
        info!("win_spawn: privileges enabled ({}ms)", t0.elapsed().as_millis());

        let Some(session_id) = pick_interactive_session() else {
            bail!("no interactive non-zero WTS session found");
        };
        info!(
            "win_spawn: selected session_id={} ({}ms)",
            session_id,
            t0.elapsed().as_millis()
        );

        // Acquire interactive user token; elevate via TokenLinkedToken (full High-Integrity Admin
        // token when logged-in user is in Administrators) + TokenUIAccess=1 so SendInput bypasses
        // Windows UIPI and works inside elevated Admin games (Endfield, Genshin, WuWa, WeGame,
        // Task Manager, installers). Fall back cleanly to LocalSystem + TokenSessionId on Lock Screen.
        let mut env_source_token: HANDLE = ptr::null_mut();
        let mut primary_token: HANDLE = ptr::null_mut();
        let mut token_tier = "user_medium";
        let mut user_token: HANDLE = ptr::null_mut();
        if WTSQueryUserToken(session_id, &mut user_token) != 0 && !user_token.is_null() {
            let mut linked: TOKEN_LINKED_TOKEN = std::mem::zeroed();
            let mut ret_len: u32 = 0;
            let src_tok = if GetTokenInformation(
                user_token,
                TokenLinkedToken,
                (&mut linked as *mut TOKEN_LINKED_TOKEN) as *mut core::ffi::c_void,
                std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32,
                &mut ret_len,
            ) != 0
                && !linked.LinkedToken.is_null()
            {
                token_tier = "user_linked_admin";
                linked.LinkedToken
            } else {
                user_token
            };
            let dup_ok = DuplicateTokenEx(
                src_tok,
                TOKEN_ALL_ACCESS,
                ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut primary_token,
            );
            let dup_err = GetLastError();
            if !linked.LinkedToken.is_null() {
                CloseHandle(linked.LinkedToken);
            }
            if dup_ok == 0 || primary_token.is_null() {
                CloseHandle(user_token);
                bail!(
                    "DuplicateTokenEx failed (err={}, {}ms)",
                    dup_err,
                    t0.elapsed().as_millis()
                );
            }
            env_source_token = user_token;
        } else {
            let wts_err = GetLastError();
            let mut svc_tok: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut svc_tok) == 0
                || svc_tok.is_null()
            {
                bail!(
                    "WTSQueryUserToken(session={session_id}) failed (err={wts_err}) and OpenProcessToken failed (err={})",
                    GetLastError()
                );
            }
            let dup_ok = DuplicateTokenEx(
                svc_tok,
                TOKEN_ALL_ACCESS,
                ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut primary_token,
            );
            CloseHandle(svc_tok);
            if dup_ok == 0 || primary_token.is_null() {
                bail!("DuplicateTokenEx(SYSTEM) failed (err={})", GetLastError());
            }
            let mut sid = session_id;
            if SetTokenInformation(
                primary_token,
                TokenSessionId,
                (&mut sid as *mut u32) as *const core::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            ) == 0
            {
                let err = GetLastError();
                CloseHandle(primary_token);
                bail!("SetTokenInformation(TokenSessionId={session_id}) failed (err={err})");
            }
            token_tier = "system_session";
        }

        // Request UIAccess=1 (permitted via LocalSystem SeTcbPrivilege) so SendInput can reach
        // elevated & UIAccess windows seamlessly; auto-retries with UIAccess=0 if policy rejects it.
        let mut ui_access_val: u32 = 1;
        let ui_access_set = SetTokenInformation(
            primary_token,
            TokenUIAccess,
            (&mut ui_access_val as *mut u32) as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        ) != 0;

        let mut env_block: *mut core::ffi::c_void = ptr::null_mut();
        let has_env = !env_source_token.is_null()
            && CreateEnvironmentBlock(&mut env_block, env_source_token, 0) != 0;
        if !env_source_token.is_null() {
            CloseHandle(env_source_token);
        }

        let mut desktop = to_wide(r"winsta0\default");
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let probe_flag = if probe_wan { " --probe-wan" } else { "" };
        let vo_flag = if view_only { " --view-only" } else { "" };
        let cn_flag = if client_name.is_empty() {
            String::new()
        } else {
            format!(" --client-name \"{client_name}\"")
        };
        let cmdline = format!(
            "\"{bin}\" --capture-agent --port {port} --secret \"{token}\" --width {width} --height {height} --fps {fps} --kbps {kbps} --codec {codec_arg}{probe_flag}{vo_flag}{cn_flag}"
        );
        let mut cmd_wide = to_wide(&cmdline);

        let flags = CREATE_NO_WINDOW | if has_env { CREATE_UNICODE_ENVIRONMENT } else { 0 };
        let mut ok = CreateProcessAsUserW(
            primary_token,
            ptr::null(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            flags,
            if has_env { env_block } else { ptr::null_mut() },
            ptr::null(),
            &si,
            &mut pi,
        );
        let mut final_ui_access = ui_access_set;
        if ok == 0 && ui_access_set {
            let first_err = GetLastError();
            warn!("win_spawn: CreateProcessAsUserW with UIAccess=1 failed (err={first_err}), retrying with UIAccess=0");
            let mut zero: u32 = 0;
            let _ = SetTokenInformation(
                primary_token,
                TokenUIAccess,
                (&mut zero as *mut u32) as *const core::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            );
            final_ui_access = false;
            cmd_wide = to_wide(&cmdline);
            ok = CreateProcessAsUserW(
                primary_token,
                ptr::null(),
                cmd_wide.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags,
                if has_env { env_block } else { ptr::null_mut() },
                ptr::null(),
                &si,
                &mut pi,
            );
        }

        let err = GetLastError();
        if has_env && !env_block.is_null() {
            DestroyEnvironmentBlock(env_block);
        }
        CloseHandle(primary_token);

        if ok == 0 {
            bail!(
                "CreateProcessAsUserW failed (tier={token_tier}, ui_access={final_ui_access}, err={}, {}ms)",
                err,
                t0.elapsed().as_millis()
            );
        }
        let pid = pi.dwProcessId;
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        info!(
            "spawned capture-agent (pid={pid}, tier={token_tier}, ui_access={final_ui_access}) in user session {session_id} -> 127.0.0.1:{port} ({}ms)",
            t0.elapsed().as_millis()
        );
        Ok(pid)
    }
}

/// Runs `uulite.exe --snapshot-wallpaper` inside the active Session-1 interactive desktop
/// so `PrintWindow(PW_RENDERFULLCONTENT)` captures crisp full-res Wallpaper Engine frames
/// even when `UULiteService` itself runs in Session 0!
#[cfg(windows)]
fn snapshot_wallpaper_in_user_session(wait_ms: u64) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
        TOKEN_ALL_ACCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
        WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject,
        CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let bin = exe.to_string_lossy().into_owned();
    unsafe {
        let mut session_id = WTSGetActiveConsoleSessionId();
        if session_id == 0 || session_id == 0xFFFF_FFFF {
            let mut ptr_s: *mut WTS_SESSION_INFOW = ptr::null_mut();
            let mut count: u32 = 0;
            if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut ptr_s, &mut count) != 0
                && !ptr_s.is_null()
            {
                let slice = std::slice::from_raw_parts(ptr_s, count as usize);
                for s in slice {
                    if s.SessionId != 0 && s.State == WTSActive {
                        session_id = s.SessionId;
                        break;
                    }
                }
                WTSFreeMemory(ptr_s as *mut core::ffi::c_void);
            }
        }
        if session_id == 0 || session_id == 0xFFFF_FFFF {
            return false;
        }
        let mut svc_tok: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut svc_tok) == 0
            || svc_tok.is_null()
        {
            return false;
        }
        let mut primary_token: HANDLE = ptr::null_mut();
        let dup_ok = DuplicateTokenEx(
            svc_tok,
            TOKEN_ALL_ACCESS,
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        );
        CloseHandle(svc_tok);
        if dup_ok == 0 || primary_token.is_null() {
            return false;
        }
        let mut sid = session_id;
        if SetTokenInformation(
            primary_token,
            TokenSessionId,
            (&mut sid as *mut u32) as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        ) == 0
        {
            CloseHandle(primary_token);
            return false;
        }

        let mut desktop = to_wide(r"winsta0\default");
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let cmdline = format!("\"{bin}\" --snapshot-wallpaper");
        let mut cmd_wide = to_wide(&cmdline);
        let ok = CreateProcessAsUserW(
            primary_token,
            ptr::null(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NO_WINDOW,
            ptr::null_mut(),
            ptr::null(),
            &si,
            &mut pi,
        );
        CloseHandle(primary_token);
        if ok == 0 {
            return false;
        }
        let _ = WaitForSingleObject(pi.hProcess, wait_ms.min(5000) as u32);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        true
    }
}

pub fn run_wallpaper_snapshot_in_user_session(wait_ms: u64) -> bool {
    #[cfg(windows)]
    {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let Ok(_g) = LOCK.lock() else {
            return false;
        };
        // Multiple address probes can race. Recheck under the lock before spawning.
        if uu_media::wallpaper::read_cached_wallpaper_jpeg(
            &uu_media::wallpaper::default_wallpaper_cache_path(),
            std::time::Duration::from_secs(5),
        ).is_some() {
            return true;
        }
        snapshot_wallpaper_in_user_session(wait_ms)
    }
    #[cfg(not(windows))]
    {
        let _ = wait_ms;
        false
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
    fn test_144fps_clarity_pacing_and_vfr_compensation() {
        // 1. 2560x1440 HEVC @ 144fps: ample 12 Mbps -> full 144fps; constrained 5 Mbps -> crisp ~75fps instead of noisy 144fps!
        assert_eq!(
            clarity_paced_fps(144, 12_000, 2560, 1440, VideoCodec::Hevc, 0),
            144
        );
        let constrained = clarity_paced_fps(144, 5_000, 2560, 1440, VideoCodec::Hevc, 0);
        assert!((65..=85).contains(&constrained), "got {constrained}");
        // Explicit "流畅模式" (quality_mode=1) always honors raw 144fps.
        assert_eq!(
            clarity_paced_fps(144, 5_000, 2560, 1440, VideoCodec::Hevc, 1),
            144
        );
        // 1080p HEVC @ 6 Mbps easily sustains full 144fps cleanly.
        assert_eq!(
            clarity_paced_fps(144, 6_000, 1920, 1080, VideoCodec::Hevc, 0),
            144
        );

        // 2. VFR compensation: 60Hz desktop inside 144fps MFT @ 6 Mbps gets 2.4x encoder MeanBitRate
        // so NVENC allocates 6M/60 = 100 kbits/frame instead of starving to 6M/144 = 41.6 kbits/frame!
        assert_eq!(vfr_compensated_bitrate_bps(6_000, 144, 60.0, false), 14_400_000);
        // At true 144fps, ratio is 1.0 (zero overshoot).
        assert_eq!(vfr_compensated_bitrate_bps(12_000, 144, 144.0, false), 12_000_000);
        // On static desktop (5fps), capped safely at 2.5x so sudden motion never bursts.
        assert_eq!(vfr_compensated_bitrate_bps(6_000, 144, 5.0, false), 15_000_000);
        // When network-gated (relay/WAN congestion) or low bitrate (<4M), NEVER inflate!
        assert_eq!(vfr_compensated_bitrate_bps(6_000, 144, 10.0, true), 6_000_000);
        assert_eq!(vfr_compensated_bitrate_bps(2_400, 144, 10.0, false), 2_400_000);
    }

    #[test]
    fn test_qsv_abr_cap_is_14m_and_keeps_explicit_override() {
        assert_eq!(
            clamp_abr_target_kbps(20_000, true, EncoderBackend::QuickSync),
            QSV_ABR_CAP_KBPS
        );
        assert_eq!(
            clamp_abr_target_kbps(20_000, false, EncoderBackend::QuickSync),
            20_000
        );
        assert_eq!(
            clamp_abr_target_kbps(20_000, true, EncoderBackend::Nvenc),
            20_000
        );
    }

}
