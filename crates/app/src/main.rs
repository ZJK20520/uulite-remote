#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture_agent;
mod et;
mod fwsetup;
mod host;
mod game_budget;
mod incoming_diagnostics;
mod lan;
mod link_health;
mod log_bundle;
mod remote_mouse;
mod virtual_screen;
mod service;
mod transfer;
mod drop_target;
mod tray;
mod ui;
mod updater;
mod viewer;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::Parser;
use tokio::sync::watch;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_BUILD: &str = env!("UULITE_BUILD_TAG");

#[derive(Parser, Debug)]
#[command(
    name = "uulite",
    version,
    about = "UU Lite — pure-Rust zero-sidecar single-app remote desktop"
)]
struct Cli {
    /// Run as Windows Service daemon (supports -service and --service)
    #[arg(long)]
    service: Option<String>,

    /// Path to config.json (supports -config and --config)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Run daemon in foreground console mode
    #[arg(long)]
    console: bool,

    /// Run standalone QUIC host without center config
    #[arg(long)]
    host: bool,

    /// Internal Session-1 capture & input agent spawned by UULiteService
    #[arg(long)]
    capture_agent: bool,

    /// Requested width for viewer (0 = game-safe native resolution, never alters host display)
    #[arg(long, default_value_t = 0)]
    width: u32,

    /// Requested height for viewer (0 = game-safe native resolution, never alters host display)
    #[arg(long, default_value_t = 0)]
    height: u32,

    /// Target FPS for --capture-agent / viewer (default 60)
    #[arg(long, default_value_t = 60)]
    fps: u32,

    /// Target bitrate in kbps for --capture-agent / viewer (default 10000)
    #[arg(long, default_value_t = 10000)]
    kbps: u32,

    #[arg(long, hide = true)]
    probe_wan: bool,

    /// GPU Lanczos-2 + AMD CAS sharpness level for viewer (0=Off, 1=Soft, 2=Standard, 3=Strong)
    #[arg(long, default_value_t = 2)]
    sharpness: u8,

    /// Preferred video codec for --capture-agent (h264 | hevc | tile)
    #[arg(long, default_value = "h264")]
    codec: String,

    /// Remote controller name displayed on the host control banner (internal --capture-agent)
    #[arg(long, default_value = "")]
    client_name: String,

    /// Connect as native viewer to <ip:port>
    #[arg(long)]
    connect: Option<SocketAddr>,

    /// Optional fallback <ip:port> (e.g. EasyTier overlay) when LAN direct target is unreachable
    #[arg(long)]
    fallback: Option<SocketAddr>,

    /// Room secret token (or set via UULITE_ROOM_SECRET env var)
    #[arg(long)]
    secret: Option<String>,

    /// QUIC UDP listen port in standalone --host mode
    #[arg(long, default_value_t = 48200)]
    port: u16,

    /// Sandboxed shared folder for file transfers
    #[arg(long)]
    shared_dir: Option<PathBuf>,

    /// View-only mode (disables remote input injection)
    #[arg(long)]
    view_only: bool,

    /// Configure Windows Firewall rules
    #[arg(long)]
    fwsetup: bool,

    /// Remove firewall rules (with --fwsetup)
    #[arg(long)]
    remove: bool,

    /// Install directory (with --fwsetup)
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Probe physical NIC isolation & detected GPU hardware encoders
    #[arg(long)]
    probe: bool,

    /// Normalize/migrate config.json (strip BOM & ensure v3 defaults)
    #[arg(long)]
    init_config: bool,

    /// Enable unattended background control when combined with --init-config (for cloud/headless PCs)
    #[arg(long)]
    allow_bg_control: bool,

    /// Wait up to 6s for local UULiteService HTTP API to become ready
    #[arg(long)]
    wait_service: bool,

    /// Start main client minimized to the system tray (used by Windows autostart)
    #[arg(long)]
    minimized: bool,

    /// Internal Session-1 wallpaper asset preview helper
    #[arg(long)]
    snapshot_wallpaper: bool,
}

fn normalize_args() -> Vec<String> {
    std::env::args()
        .enumerate()
        .map(|(i, a)| {
            if i == 0 {
                return a;
            }
            match a.as_str() {
                "-service" => "--service".into(),
                "-config" => "--config".into(),
                "-console" => "--console".into(),
                "-fwsetup" => "--fwsetup".into(),
                "-remove" => "--remove".into(),
                "-dir" => "--dir".into(),
                "-probe" => "--probe".into(),
                _ if a.starts_with("-service=") => format!("-{a}"),
                _ if a.starts_with("-config=") => format!("-{a}"),
                _ if a.starts_with("-dir=") => format!("-{a}"),
                _ => a,
            }
        })
        .collect()
}

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

fn open_rotated_log(lp: &Path) -> Option<std::fs::File> {
    if let Some(parent) = lp.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(lp) {
        if meta.len() >= MAX_LOG_BYTES {
            let old = lp.with_extension("log.old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(lp, &old);
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(lp)
        .ok()
}

fn init_logging(cfg_path: &Path) {
    let primary = cfg_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("uulite.log");
    let file = open_rotated_log(&primary).or_else(|| {
        let base = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        open_rotated_log(&base.join("UULite").join("uulite-client.log"))
    });
    if let Some(file) = file {
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
        return;
    }
    let _ = tracing_subscriber::fmt().try_init();
}

fn resolve_secret(cli_secret: Option<String>) -> String {
    cli_secret
        .or_else(|| std::env::var("UULITE_ROOM_SECRET").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "uulite-dev-secret".into())
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse_from(normalize_args());
    let secret = resolve_secret(cli.secret);

    if cli.capture_agent {
        init_logging(&service::default_config_path());
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(capture_agent::run_capture_agent(
            cli.port,
            secret,
            cli.width,
            cli.height,
            cli.fps,
            cli.kbps,
            cli.probe_wan,
            capture_agent::parse_codec_cli(&cli.codec),
            cli.view_only,
            cli.client_name,
        ));
    }

    if cli.snapshot_wallpaper {
        uu_media::input::set_per_monitor_dpi_aware();
        let out = uu_media::wallpaper::default_wallpaper_cache_path();
        let _ = uu_media::wallpaper::write_wallpaper_snapshot(&out, 1920, 1080);
        return Ok(());
    }

    if cli.fwsetup {
        fwsetup::run(cli.remove, cli.dir);
        return Ok(());
    }

    if cli.init_config {
        let cfg_path = cli.config.unwrap_or_else(service::default_config_path);
        if let Ok(mut cfg) = service::AppConfig::normalize_file(&cfg_path) {
            if cli.allow_bg_control && !cfg.allow_bg_control {
                cfg.allow_bg_control = true;
                let _ = cfg.save_atomic(&cfg_path);
            }
        }
        return Ok(());
    }

    if cli.wait_service {
        let cfg_path = cli.config.unwrap_or_else(service::default_config_path);
        let http_addr = service::AppConfig::load(&cfg_path)
            .map(|c| c.http_addr)
            .unwrap_or_else(|_| "127.0.0.1:8790".into());
        let _ = service::wait_service_ready(&http_addr, std::time::Duration::from_secs(6));
        return Ok(());
    }

    if cli.probe {
        let nic_ip = uu_net::nic::pick_physical_ipv4();
        let encoders = uu_media::codec::detect_hw_encoders();
        println!("Physical NIC IPv4 (Tailscale/Clash isolated): {nic_ip}");
        println!("Detected video encoders: {encoders:?}");
        return Ok(());
    }

    if let Some(target) = cli.connect {
        init_logging(&service::default_config_path());
        return viewer::run_viewer(
            target,
            secret,
            viewer::ViewerOpts {
                width: cli.width,
                height: cli.height,
                fps: cli.fps,
                kbps: cli.kbps,
                sharpness: cli.sharpness.min(3),
                view_only: cli.view_only,
                fallback: cli.fallback,
            },
        );
    }

    if cli.service.is_some() || cli.console || cli.config.is_some() {
        let cfg_path = cli.config.unwrap_or_else(service::default_config_path);
        init_logging(&cfg_path);
        if let Some(svc_name) = cli.service {
            return service::run_as_service(svc_name, cfg_path);
        }
        let (tx, rx) = watch::channel(false);
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                let _ = tx.send(true);
            });
            service::run_daemon(cfg_path, rx).await
        });
    }

    if cli.host {
        let _ = tracing_subscriber::fmt().try_init();
        let host_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "uulite-host".into());
        let shared_dir = cli.shared_dir.unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from(r"C:\ProgramData\UULite\Download")
            } else {
                PathBuf::from("./shared")
            }
        });
        let (tx, rx) = watch::channel(false);
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                let _ = tx.send(true);
            });
            host::run_host(
                host::HostConfig::simple(
                    cli.port,
                    secret,
                    host_name,
                    shared_dir,
                    false,
                ),
                rx,
            )
            .await
        });
    }

    // Default (double-clicking uulite.exe): open foolproof Device-Code UI!
    ui::run(cli.minimized)
}
