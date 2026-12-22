use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, RwLock};
use tracing::{error, info, warn};
use uu_proto::{
    connect_code, normalize_code, overlay_quic_port, Device, DisplayInfo, GenericResp, Peer,
    RegisterReq, RegisterResp,
};

use crate::et::EtManager;
use crate::host::{run_host, update_cached_displays, ActiveSessionInfo, HostConfig};
use crate::lan::LanDiscovery;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: String,
    #[serde(default = "default_room")]
    pub room: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default = "default_quic_port")]
    pub quic_port: u16,
    #[serde(default = "default_http_addr")]
    pub http_addr: String,
    #[serde(default = "default_shared_dir")]
    pub shared_dir: String,
    #[serde(default)]
    pub access_pin: String,
    #[serde(default = "default_controllable")]
    pub controllable: bool,
    /// When `false` (safe default), closing/quitting UU Lite stops accepting incoming remote control.
    /// Enable `true` for unattended servers / boot-to-login control without the GUI running.
    #[serde(default)]
    pub allow_bg_control: bool,
}

fn default_room() -> String {
    "local".into()
}

fn default_controllable() -> bool {
    true
}

fn default_quic_port() -> u16 {
    48200
}
fn default_http_addr() -> String {
    "127.0.0.1:8790".into()
}
fn default_shared_dir() -> String {
    if cfg!(windows) {
        r"C:\ProgramData\UULite\Download".into()
    } else {
        "./shared".into()
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let clean = raw.trim_start_matches('\u{feff}');
        let mut cfg: AppConfig = serde_json::from_str(clean).context("parse config.json")?;
        if cfg.room.trim().is_empty() {
            cfg.room = default_room();
        }
        if cfg.hostname.is_empty() {
            cfg.hostname = std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "uulite-pc".into());
        }
        if cfg.quic_port == 0 {
            cfg.quic_port = default_quic_port();
        }
        if cfg.http_addr.trim().is_empty() {
            cfg.http_addr = default_http_addr();
        }
        if cfg.shared_dir.trim().is_empty() {
            cfg.shared_dir = default_shared_dir();
        }
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::create_dir_all(&self.shared_dir);
        let serialized = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serialized.as_bytes())
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).or_else(|_| {
            std::fs::copy(&tmp, path)?;
            let _ = std::fs::remove_file(&tmp);
            Ok::<_, std::io::Error>(())
        })?;
        Ok(())
    }

    /// Migrates & normalizes an existing config.json in place (strips UTF-8 BOM,
    /// fills missing v3 fields such as `quic_port` and `shared_dir`, writes atomically
    /// as UTF-8 without BOM).
    pub fn normalize_file(path: &Path) -> Result<Self> {
        let cfg = Self::load(path)?;
        cfg.save_atomic(path)?;
        Ok(cfg)
    }
}

/// Polls the local daemon `/health` TCP listener until ready (or timeout).
pub fn wait_service_ready(http_addr: &str, timeout: Duration) -> bool {
    let addr: SocketAddr = http_addr
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 8790)));
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

pub fn default_config_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\UULite\config.json")
    } else {
        PathBuf::from("config.json")
    }
}

pub(crate) fn hwid() -> String {
    let guid = read_machine_guid().unwrap_or_default();
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".into());
    let mut h = Sha256::new();
    h.update(format!("{guid}|{host}").as_bytes());
    hex::encode(&h.finalize()[..16])
}

#[cfg(windows)]
fn read_machine_guid() -> Option<String> {
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY};
    use winreg::RegKey;
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let key = hklm
        .open_subkey_with_flags(
            r"SOFTWARE\Microsoft\Cryptography",
            KEY_READ | KEY_WOW64_64KEY,
        )
        .ok()?;
    key.get_value::<String, _>("MachineGuid").ok()
}

#[cfg(not(windows))]
fn read_machine_guid() -> Option<String> {
    std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|s| s.trim().to_string())
}

struct DaemonState {
    cfg: RwLock<AppConfig>,
    cfg_path: PathBuf,
    http: reqwest::Client,
    et: Arc<EtManager>,
    lan: Arc<LanDiscovery>,
    self_dev: RwLock<Device>,
    peers: RwLock<Vec<Peer>>,
    physical_nic: String,
    mac_addr: String,
    encoders: Vec<String>,
    host_secret: Arc<RwLock<String>>,
    host_name: Arc<RwLock<String>>,
    access_pin: Arc<RwLock<String>>,
    controllable: Arc<AtomicBool>,
    allow_bg_control: Arc<AtomicBool>,
    ui_last_seen_ms: Arc<AtomicU64>,
    disconnect_tx: watch::Sender<u64>,
    active_client: Arc<RwLock<Option<String>>>,
    active_sessions: Arc<RwLock<ActiveSessionInfo>>,
    config_ver_tx: watch::Sender<u64>,
    center_connected: AtomicBool,
    center_error: RwLock<String>,
}

type Shared = Arc<DaemonState>;

impl DaemonState {
    /// Returns `true` when this PC should advertise itself as online to peers (signaling & LAN):
    /// either unattended background control is enabled, OR a live user-session UU Lite app
    /// (main window, tray icon, or viewer window) is currently running.
    fn is_signaling_active(&self) -> bool {
        if self.allow_bg_control.load(Ordering::Acquire) {
            return true;
        }
        let last_ui = self.ui_last_seen_ms.load(Ordering::Acquire);
        if last_ui > 0 && epoch_ms_now().saturating_sub(last_ui) <= 25_000 {
            return true;
        }
        crate::host::has_live_user_uulite_process()
    }

    fn bump_signaling_wake(&self) {
        let next = self.config_ver_tx.borrow().wrapping_add(1);
        let _ = self.config_ver_tx.send(next);
    }
}

fn make_offline_self(cfg: &AppConfig, physical_nic: &str) -> Device {
    let offline_id = {
        let mut h = Sha256::new();
        h.update(format!("lan-local|{}|{}", cfg.room, hwid()).as_bytes());
        hex::encode(&h.finalize()[..6])
    };
    let lan_addr = if !physical_nic.is_empty()
        && physical_nic != "0.0.0.0"
        && physical_nic != "127.0.0.1"
    {
        format!("{physical_nic}:{}", cfg.quic_port)
    } else {
        String::new()
    };
    Device {
        id: offline_id.clone(),
        code: connect_code(&offline_id),
        name: cfg.hostname.clone(),
        lan_addr,
        online: true,
        ..Default::default()
    }
}

async fn handle_state(State(st): State<Shared>) -> Json<Value> {
    let cfg = st.cfg.read().await.clone();
    let mut self_dev = st.self_dev.read().await.clone();
    self_dev.secret.clear();
    let mut peers = st.peers.read().await.clone();
    st.lan.merge_into(&mut peers);
    let lan_peers = peers.iter().filter(|p| !p.lan_addr.is_empty()).count();
    let et_tunnels = st.et.peer_tunnels_snapshot();
    let peers_json: Vec<Value> = peers
        .iter()
        .map(|p| {
            let mut v = serde_json::to_value(p).unwrap_or(Value::Null);
            if let Some(obj) = v.as_object_mut() {
                if let Some(octet) = p
                    .virtual_ip
                    .rsplit('.')
                    .next()
                    .and_then(|s| s.parse::<u8>().ok())
                {
                    if let Some(ti) = et_tunnels.get(&octet) {
                        obj.insert("tunnel_proto".into(), Value::String(ti.proto.clone()));
                        if ti.latency_ms > 0 {
                            obj.insert("tunnel_rtt_ms".into(), json!(ti.latency_ms));
                        }
                    }
                }
            }
            v
        })
        .collect();
    let pin_enabled = !st.access_pin.read().await.is_empty();
    let controllable = st.controllable.load(Ordering::Acquire);
    let allow_bg_control = st.allow_bg_control.load(Ordering::Acquire);
    let controlled_by = st.active_client.read().await.clone().unwrap_or_default();
    let active_sessions = st.active_sessions.read().await.clone();
    let active_total = active_sessions.watchers.len() + usize::from(active_sessions.controller.is_some());
    let lan_only_mode = cfg.server.trim().is_empty();
    let center_connected = !lan_only_mode && st.center_connected.load(Ordering::Acquire);
    let center_error = if lan_only_mode {
        String::new()
    } else {
        st.center_error.read().await.clone()
    };
    Json(json!({
        "version": crate::APP_VERSION,
        "build": crate::APP_BUILD,
        "self": self_dev,
        "peers": peers_json,
        "physical_nic": st.physical_nic,
        "mac_addr": st.mac_addr,
        "encoders": st.encoders,
        "server": cfg.server,
        "room": cfg.room,
        "hostname": cfg.hostname,
        "secret_set": !cfg.secret.is_empty(),
        "lan_only_mode": lan_only_mode,
        "center_connected": center_connected,
        "center_error": center_error,
        "allow_relay": false,
        "quic_port": cfg.quic_port,
        "et_running": st.et.is_running(),
        "et_restarts": st.et.restarts(),
        "lan_peers": lan_peers,
        "controllable": controllable,
        "allow_bg_control": allow_bg_control,
        "pin_enabled": pin_enabled,
        "controlled_by": controlled_by,
        "active_sessions": {
            "controller": active_sessions.controller,
            "watchers": active_sessions.watchers,
            "total": active_total,
        },
    }))
}

#[derive(Deserialize)]
struct WolReq {
    mac: String,
}

async fn handle_wol(Json(req): Json<WolReq>) -> (StatusCode, Json<Value>) {
    let mac = req.mac.trim().to_string();
    match tokio::task::spawn_blocking(move || uu_net::wol::send_wol(&mac)).await {
        Ok(Ok(())) => (StatusCode::OK, Json(json!({ "ok": true }))),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct SecurityReq {
    controllable: Option<bool>,
    allow_bg_control: Option<bool>,
    access_pin: Option<String>,
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn trigger_host_disconnect(st: &DaemonState) {
    let next = st.disconnect_tx.borrow().wrapping_add(1);
    let _ = st.disconnect_tx.send(next);
}

async fn handle_security(
    State(st): State<Shared>,
    Json(req): Json<SecurityReq>,
) -> (StatusCode, Json<Value>) {
    if let Some(c) = req.controllable {
        st.controllable.store(c, Ordering::Release);
        if !c {
            trigger_host_disconnect(&st);
        }
    }
    if let Some(bg) = req.allow_bg_control {
        let prev = st.allow_bg_control.swap(bg, Ordering::AcqRel);
        if bg != prev {
            st.bump_signaling_wake();
        }
    }
    if let Some(pin) = req.access_pin {
        let clean: String = pin.trim().chars().take(16).collect();
        *st.access_pin.write().await = clean;
    }
    // Persist updated security preferences to config.json cleanly.
    let mut cfg = st.cfg.write().await;
    cfg.controllable = st.controllable.load(Ordering::Acquire);
    cfg.allow_bg_control = st.allow_bg_control.load(Ordering::Acquire);
    cfg.access_pin = st.access_pin.read().await.clone();
    let _ = cfg.save_atomic(&st.cfg_path);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "controllable": cfg.controllable,
            "allow_bg_control": cfg.allow_bg_control,
            "pin_enabled": !cfg.access_pin.is_empty(),
        })),
    )
}

#[derive(Deserialize, Default)]
struct UiHeartbeatReq {
    #[serde(default)]
    displays: Vec<DisplayInfo>,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    refresh_hz: u32,
}

async fn handle_ui_heartbeat(
    State(st): State<Shared>,
    body: Option<Json<UiHeartbeatReq>>,
) -> (StatusCode, Json<Value>) {
    let prev = st.ui_last_seen_ms.swap(epoch_ms_now(), Ordering::AcqRel);
    if prev == 0 {
        st.bump_signaling_wake();
    }
    if let Some(Json(req)) = body {
        if !req.displays.is_empty() || (req.width > 0 && req.height > 0) {
            update_cached_displays(req.displays, req.width, req.height, req.refresh_hz);
        }
    }
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn handle_ui_bye(State(st): State<Shared>) -> (StatusCode, Json<Value>) {
    st.ui_last_seen_ms.store(0, Ordering::Release);
    if !st.allow_bg_control.load(Ordering::Acquire) {
        trigger_host_disconnect(&st);
        st.bump_signaling_wake();
    }
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn handle_disconnect(State(st): State<Shared>) -> (StatusCode, Json<Value>) {
    trigger_host_disconnect(&st);
    (StatusCode::OK, Json(json!({ "ok": true })))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct UpdateConfigReq {
    pub(crate) server: Option<String>,
    pub(crate) room: Option<String>,
    /// `None` preserves the existing room secret; `Some(v)` updates it.
    pub(crate) secret: Option<String>,
    pub(crate) hostname: Option<String>,
    pub(crate) quic_port: Option<u16>,
}

fn b64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        }
    }
    out
}

fn b64_decode_any(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' => vals.push(b - b'A'),
            b'a'..=b'z' => vals.push(b - b'a' + 26),
            b'0'..=b'9' => vals.push(b - b'0' + 52),
            b'+' | b'-' => vals.push(62),
            b'/' | b'_' => vals.push(63),
            b'=' | b' ' | b'\r' | b'\n' | b'\t' => {}
            _ => return Err("分享配置码包含无效 Base64 字符".into()),
        }
    }
    if vals.len() % 4 == 1 {
        return Err("分享配置码长度不合法".into());
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    for chunk in vals.chunks(4) {
        let v0 = chunk[0] as u32;
        let v1 = chunk[1] as u32;
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk.len() > 2 {
            let v2 = chunk[2] as u32;
            out.push((((v1 & 0x0F) << 4) | (v2 >> 2)) as u8);
            if chunk.len() > 3 {
                let v3 = chunk[3] as u32;
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    Ok(out)
}

pub(crate) fn encode_share_uri(server: &str, room: &str, secret: &str, quic_port: u16) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("server".into(), Value::String(server.trim().trim_end_matches('/').to_string()));
    obj.insert("room".into(), Value::String(room.trim().to_string()));
    if !secret.trim().is_empty() {
        obj.insert("secret".into(), Value::String(secret.trim().to_string()));
    }
    if quic_port != 0 && quic_port != default_quic_port() {
        obj.insert("quic_port".into(), Value::Number(quic_port.into()));
    }
    let raw = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
    format!("uulite://{}", b64url_encode(raw.as_bytes()))
}

fn normalize_server_url_for_import(s: &str) -> String {
    let trimmed = s.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

fn parse_import_json_value(val: &Value) -> Result<UpdateConfigReq, String> {
    let Some(obj) = val.as_object() else {
        return Err("JSON 配置根节点必须是一个对象 { ... }".into());
    };
    let get_str = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = obj.get(*k).and_then(|x| x.as_str()) {
                return Some(v.to_string());
            }
        }
        None
    };
    let server = get_str(&["server", "UU_SERVER", "url", "center"]).map(|s| normalize_server_url_for_import(&s));
    let room = get_str(&["room", "UU_ROOM"]);
    let secret = get_str(&["secret", "UU_SECRET", "key", "token"]);
    let quic_port = ["quic_port", "UU_QUIC_PORT", "port"]
        .iter()
        .find_map(|k| {
            obj.get(*k).and_then(|v| {
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
            })
        })
        .filter(|&p| p > 0);
    if server.is_none() && room.is_none() && secret.is_none() && quic_port.is_none() {
        return Err("JSON 中未包含可识别的 server / room / secret 字段".into());
    }
    // Intentionally leave `hostname` as None so importing a shared server config preserves each PC's own name.
    Ok(UpdateConfigReq {
        server,
        room,
        secret,
        hostname: None,
        quic_port,
    })
}

/// Parses a one-click server configuration payload from any supported format:
/// 1. `uulite://<base64url-json>` share URI
/// 2. Standard JSON (`config.json` / exported server config, with or without UTF-8 BOM)
/// 3. `.env` / `KEY=VALUE` lines (`UU_SERVER=...`, `UU_ROOM=...`, `UU_SECRET=...`)
/// 4. Bare server address (`http://host:8090` or `host:8090`)
pub(crate) fn parse_import_config(raw: &str) -> Result<UpdateConfigReq, String> {
    let clean = raw.trim_start_matches('\u{feff}').trim();
    if clean.is_empty() {
        return Err("请输入配置内容或选择 config.json 文件".into());
    }
    if let Some(rest) = clean
        .strip_prefix("uulite://")
        .or_else(|| clean.strip_prefix("UULITE://"))
    {
        let payload = rest.trim().trim_end_matches('/');
        let bytes = b64_decode_any(payload)?;
        let text = String::from_utf8(bytes).map_err(|_| "分享配置码不是有效的 UTF-8 文本".to_string())?;
        let val: Value =
            serde_json::from_str(text.trim()).map_err(|e| format!("分享配置码解析失败: {e}"))?;
        return parse_import_json_value(&val);
    }
    if clean.starts_with('{') {
        let val: Value =
            serde_json::from_str(clean).map_err(|e| format!("JSON 格式解析失败: {e}"))?;
        return parse_import_json_value(&val);
    }
    // Parse .env / KEY=VALUE lines
    let mut parsed = UpdateConfigReq::default();
    let mut matched_kv = false;
    for line in clean.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').trim();
            match key.as_str() {
                "UU_SERVER" | "SERVER" | "CENTER" | "URL" => {
                    parsed.server = Some(normalize_server_url_for_import(val));
                    matched_kv = true;
                }
                "UU_ROOM" | "ROOM" => {
                    parsed.room = Some(val.to_string());
                    matched_kv = true;
                }
                "UU_SECRET" | "SECRET" | "ROOM_SECRET" => {
                    parsed.secret = Some(val.to_string());
                    matched_kv = true;
                }
                "UU_QUIC_PORT" | "QUIC_PORT" => {
                    if let Ok(p) = val.parse::<u16>() {
                        if p > 0 {
                            parsed.quic_port = Some(p);
                            matched_kv = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if matched_kv {
        return Ok(parsed);
    }
    // Single-line bare server URL / host:port
    if !clean.contains('\n') && !clean.contains(' ') && (clean.starts_with("http://") || clean.starts_with("https://") || clean.contains(':')) {
        return Ok(UpdateConfigReq {
            server: Some(normalize_server_url_for_import(clean)),
            ..Default::default()
        });
    }
    Err("无法识别该配置格式，请粘贴 uulite:// 分享码、config.json 内容或 KEY=VALUE 配置".into())
}

async fn apply_config_update(st: &Shared, req: UpdateConfigReq) -> (StatusCode, Json<Value>) {
    let mut next = st.cfg.read().await.clone();
    let old_port = next.quic_port;
    let old_server = next.server.clone();
    let old_room = next.room.clone();
    let old_secret = next.secret.clone();

    if let Some(s) = req.server {
        let trimmed = s.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty()
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://")
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "error": "中心服地址须以 http:// 或 https:// 开头（留空表示纯局域网/直连模式）"
                })),
            );
        }
        next.server = trimmed;
    }
    if let Some(r) = req.room {
        let clean: String = r.trim().chars().take(64).collect();
        if clean.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "房间号不能为空" })),
            );
        }
        next.room = clean;
    }
    if let Some(sec) = req.secret {
        let clean: String = sec.trim().chars().take(128).collect();
        next.secret = clean;
    }
    if let Some(hn) = req.hostname {
        let clean: String = hn.trim().chars().take(48).collect();
        if !clean.is_empty() {
            next.hostname = clean;
        }
    }
    if let Some(qp) = req.quic_port {
        if qp < 1024 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "QUIC 端口需在 1024–65535 之间" })),
            );
        }
        next.quic_port = qp;
    }

    if let Err(e) = next.save_atomic(&st.cfg_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("写入配置文件失败: {e}") })),
        );
    }

    let signaling_changed =
        next.server != old_server || next.room != old_room || next.secret != old_secret;
    let restart_needed = next.quic_port != old_port;

    *st.cfg.write().await = next.clone();
    *st.host_secret.write().await = next.secret.clone();
    *st.host_name.write().await = next.hostname.clone();
    if next.room != old_room || next.secret != old_secret {
        st.lan.update_room(&next.room, &next.secret);
    }
    if signaling_changed {
        st.center_connected.store(false, Ordering::Release);
        *st.center_error.write().await = String::new();
        st.peers.write().await.clear();
        *st.self_dev.write().await = make_offline_self(&next, &st.physical_nic);
        let et = st.et.clone();
        let _ = tokio::task::spawn_blocking(move || et.reset()).await;
    } else {
        st.self_dev.write().await.name = next.hostname.clone();
    }

    let next_ver = st.config_ver_tx.borrow().wrapping_add(1);
    let _ = st.config_ver_tx.send(next_ver);
    info!(
        "config hot-reloaded: server={} room={} hostname={} lan_only={} restart_needed={}",
        if next.server.is_empty() { "(lan-only)" } else { &next.server },
        next.room,
        next.hostname,
        next.server.is_empty(),
        restart_needed
    );

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "server": next.server,
            "room": next.room,
            "hostname": next.hostname,
            "quic_port": next.quic_port,
            "secret_set": !next.secret.is_empty(),
            "lan_only_mode": next.server.is_empty(),
            "restart_needed": restart_needed,
        })),
    )
}

async fn handle_update_config(
    State(st): State<Shared>,
    Json(req): Json<UpdateConfigReq>,
) -> (StatusCode, Json<Value>) {
    apply_config_update(&st, req).await
}

#[derive(Deserialize)]
struct ImportConfigReq {
    raw: String,
}

async fn handle_import_config(
    State(st): State<Shared>,
    Json(req): Json<ImportConfigReq>,
) -> (StatusCode, Json<Value>) {
    match parse_import_config(&req.raw) {
        Ok(parsed) => apply_config_update(&st, parsed).await,
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        ),
    }
}

async fn handle_export_config(State(st): State<Shared>) -> (StatusCode, Json<Value>) {
    let cfg = st.cfg.read().await.clone();
    let share_uri = encode_share_uri(&cfg.server, &cfg.room, &cfg.secret, cfg.quic_port);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "share_uri": share_uri,
            "config": {
                "server": cfg.server,
                "room": cfg.room,
                "secret": cfg.secret,
                "quic_port": cfg.quic_port,
            }
        })),
    )
}

#[derive(Deserialize)]
struct TestServerReq {
    server: String,
}

async fn handle_test_server(
    State(st): State<Shared>,
    Json(req): Json<TestServerReq>,
) -> (StatusCode, Json<Value>) {
    let base = req.server.trim().trim_end_matches('/').to_string();
    if base.is_empty() || (!base.starts_with("http://") && !base.starts_with("https://")) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "请输入有效的 http:// 或 https:// 服务器地址" })),
        );
    }
    let t0 = std::time::Instant::now();
    match tokio::time::timeout(
        Duration::from_secs(5),
        st.http.get(format!("{base}/health")).send(),
    )
    .await
    {
        Ok(Ok(resp)) if resp.status().is_success() => {
            let rtt_ms = t0.elapsed().as_millis() as u64;
            let body = resp.text().await.unwrap_or_default();
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "rtt_ms": rtt_ms,
                    "detail": body.chars().take(120).collect::<String>(),
                })),
            )
        }
        Ok(Ok(resp)) => (
            StatusCode::OK,
            Json(json!({
                "ok": false,
                "error": format!("服务器返回 HTTP {}", resp.status().as_u16()),
            })),
        ),
        Ok(Err(e)) => (
            StatusCode::OK,
            Json(json!({ "ok": false, "error": format!("连接失败: {e}") })),
        ),
        Err(_) => (
            StatusCode::OK,
            Json(json!({ "ok": false, "error": "连接超时（5 秒无响应），请检查地址和防火墙" })),
        ),
    }
}

#[derive(Deserialize)]
struct ResolveReq {
    target: String, // peer id, 4-4 device code, or explicit ip:port
}

fn enrich_peers(peers: &mut [Peer]) {
    for p in peers.iter_mut() {
        if p.code.is_empty() && !p.id.is_empty() {
            p.code = connect_code(&p.id);
        }
        if p.quic_addr.is_empty() {
            if let Some(port) = overlay_quic_port(&p.virtual_ip) {
                p.quic_addr = format!("127.0.0.1:{port}");
            }
        }
    }
}

async fn handle_resolve(
    State(st): State<Shared>,
    Json(req): Json<ResolveReq>,
) -> (StatusCode, Json<Value>) {
    let t = req.target.trim();
    if t.parse::<SocketAddr>().is_ok() {
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "quic_addr": t,
            })),
        );
    }

    // Check merged LAN + signaling peer roster first (supports raw ID or normalized 8-hex device code).
    let norm_target = normalize_code(t);
    {
        let mut peers = st.peers.read().await.clone();
        st.lan.merge_into(&mut peers);
        if let Some(p) = peers.iter().find(|p| {
            p.id == t
                || p.code.eq_ignore_ascii_case(t)
                || (norm_target.is_some() && normalize_code(&p.code) == norm_target)
        }) {
            if !p.lan_addr.is_empty() || !p.quic_addr.is_empty() {
                return (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "quic_addr": if !p.quic_addr.is_empty() { &p.quic_addr } else { &p.lan_addr },
                        "lan_addr": p.lan_addr,
                        "name": p.name,
                    })),
                );
            }
        }
    }

    // Fallback: ask relay-server /api/lookup by 4-4 device code (only when center server configured).
    let server_base = st.cfg.read().await.server.trim().trim_end_matches('/').to_string();
    if !server_base.is_empty() {
        let (id, sec) = {
            let s = st.self_dev.read().await;
            (s.id.clone(), s.secret.clone())
        };
        let url = format!("{server_base}/api/lookup");
        if let Ok(resp) = st
            .http
            .post(&url)
            .header("X-Device", &id)
            .header("X-Device-Secret", &sec)
            .json(&json!({ "code": t }))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(mut g) = resp.json::<GenericResp>().await {
                    st.lan.verify_routes(&mut g.peers).await;
                    enrich_peers(&mut g.peers);
                    if let Some(p) = g.peers.first().cloned() {
                        if !p.quic_addr.is_empty() {
                            let et = st.et.clone();
                            let peers_for_et = g.peers;
                            let _ = tokio::task::spawn_blocking(move || {
                                et.apply_peers(&peers_for_et);
                            })
                            .await;
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "ok": true,
                                    "quic_addr": p.quic_addr,
                                    "lan_addr": p.lan_addr,
                                    "name": p.name,
                                })),
                            );
                        }
                    }
                }
            }
        }
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "ok": false, "error": "未找到该设备码对应的在线主机" })),
    )
}

async fn run_signaling_loop(
    st: Shared,
    mut cfg_ver: watch::Receiver<u64>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        let cfg = st.cfg.read().await.clone();
        let base = cfg.server.trim().trim_end_matches('/').to_string();

        // Pure LAN / direct mode: no center server configured — stay quiet until config changes.
        if base.is_empty() {
            st.center_connected.store(false, Ordering::Release);
            *st.center_error.write().await = String::new();
            tokio::select! {
                _ = shutdown.changed() => { if *shutdown.borrow() { break; } }
                _ = cfg_ver.changed() => {}
            }
            continue;
        }

        // If user fully quit UU Lite and unattended background control is OFF, pause center
        // registration/heartbeats so other PCs accurately see this host as offline instead of
        // showing a misleading green "在线" badge that rejects connections with "未运行 UU Lite".
        if !st.is_signaling_active() {
            st.center_connected.store(false, Ordering::Release);
            *st.center_error.write().await = String::new();
            tokio::select! {
                _ = shutdown.changed() => { if *shutdown.borrow() { break; } }
                _ = cfg_ver.changed() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            continue;
        }

        let ipv6_addr = uu_net::detect_outbound_global_ipv6(std::net::SocketAddrV6::new(
            std::net::Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1),
            53,
            0,
            0,
        ))
        .map(|ip| format!("[{ip}]:{}", cfg.quic_port))
        .unwrap_or_default();
        let req = RegisterReq {
            room: cfg.room.clone(),
            secret: cfg.secret.clone(),
            hwid: hwid(),
            hostname: cfg.hostname.clone(),
            local_quic_port: cfg.quic_port,
            lan_ip: st.physical_nic.clone(),
            ipv6_addr,
            controller_only: false,
        };
        match st
            .http
            .post(format!("{base}/api/register"))
            .json(&req)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(mut reg) = resp.json::<RegisterResp>().await {
                    if reg.ok {
                        st.center_connected.store(true, Ordering::Release);
                        *st.center_error.write().await = String::new();
                        if reg.self_device.code.is_empty() && !reg.self_device.id.is_empty() {
                            reg.self_device.code = connect_code(&reg.self_device.id);
                        }
                        st.lan.verify_routes(&mut reg.peers).await;
                        enrich_peers(&mut reg.peers);
                        info!(
                            "registered with center: code={} vip={} et_server={} direct_only=true",
                            reg.self_device.code, reg.self_device.virtual_ip, reg.et_server
                        );
                        if !reg.self_device.virtual_ip.is_empty() {
                            let et = st.et.clone();
                            let vip = reg.self_device.virtual_ip.clone();
                            let name = reg.self_device.name.clone();
                            let net = reg.et_network.clone();
                            let sec = reg.et_secret.clone();
                            let srv = reg.et_server.clone();
                            let peers_et = reg.peers.clone();
                            if let Ok(Err(e)) = tokio::task::spawn_blocking(move || {
                                et.start(&vip, &name, &net, &sec, &srv, &peers_et)
                            })
                            .await
                            {
                                warn!("easytier start failed: {e}");
                            }
                        }
                        *st.self_dev.write().await = reg.self_device;
                        *st.peers.write().await = reg.peers;

                        // Test-build auto debug log upload to the configured signaling server.
                        // Only uploads when server `/health` advertises `debug_logs: true`.
                        let log_up_busy = Arc::new(AtomicBool::new(false));
                        let log_up_last_size = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        let log_up_next_at = Arc::new(tokio::sync::Mutex::new(None::<std::time::Instant>));
                        let trigger_log_upload = |force: bool| {
                            let st_u = st.clone();
                            let base_u = base.clone();
                            let busy = log_up_busy.clone();
                            let last_sz = log_up_last_size.clone();
                            let next_at = log_up_next_at.clone();
                            tokio::spawn(async move {
                                let now = std::time::Instant::now();
                                if let Some(allowed) = *next_at.lock().await {
                                    if now < allowed {
                                        return;
                                    }
                                }
                                let cur_sz = tokio::task::spawn_blocking(
                                    crate::log_bundle::local_log_size_sum,
                                )
                                .await
                                .unwrap_or(0);
                                if cur_sz == 0 {
                                    return;
                                }
                                if !force && cur_sz.saturating_sub(last_sz.load(Ordering::Relaxed)) < 1024 {
                                    return;
                                }
                                if busy.swap(true, Ordering::AcqRel) {
                                    return;
                                }
                                let (id, sec) = {
                                    let s = st_u.self_dev.read().await;
                                    (s.id.clone(), s.secret.clone())
                                };
                                let res = crate::log_bundle::upload_to_server(
                                    &st_u.http,
                                    &base_u,
                                    &id,
                                    &sec,
                                    "service",
                                )
                                .await;
                                match res {
                                    Ok(Some(_)) => {
                                        let post_sz = tokio::task::spawn_blocking(
                                            crate::log_bundle::local_log_size_sum,
                                        )
                                        .await
                                        .unwrap_or(cur_sz);
                                        last_sz.store(post_sz, Ordering::Relaxed);
                                        *next_at.lock().await = Some(std::time::Instant::now() + Duration::from_secs(120));
                                    }
                                    Ok(None) => {
                                        *next_at.lock().await = Some(std::time::Instant::now() + Duration::from_secs(600));
                                    }
                                    Err(e) => {
                                        warn!("log_bundle: upload error: {e}");
                                        *next_at.lock().await = Some(std::time::Instant::now() + Duration::from_secs(180));
                                    }
                                }
                                busy.store(false, Ordering::Release);
                            });
                        };
                        trigger_log_upload(true);

                        let mut hb = tokio::time::interval(Duration::from_secs(15));
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { return; }
                                }
                                _ = cfg_ver.changed() => {
                                    break;
                                }
                                _ = hb.tick() => {
                                    if !st.is_signaling_active() {
                                        st.center_connected.store(false, Ordering::Release);
                                        break;
                                    }
                                    let (id, sec) = {
                                        let s = st.self_dev.read().await;
                                        (s.id.clone(), s.secret.clone())
                                    };
                                    match st.http
                                        .post(format!("{base}/api/heartbeat"))
                                        .header("X-Device", &id)
                                        .header("X-Device-Secret", &sec)
                                        .json(&json!({}))
                                        .send()
                                        .await
                                    {
                                        Ok(r) if r.status().is_success() => {
                                            st.center_connected.store(true, Ordering::Release);
                                            if let Ok(mut g) = r.json::<GenericResp>().await {
                                                st.lan.verify_routes(&mut g.peers).await;
                                                enrich_peers(&mut g.peers);
                                                let et = st.et.clone();
                                                let peers_et = g.peers.clone();
                                                let _ = tokio::task::spawn_blocking(move || {
                                                    et.apply_peers(&peers_et);
                                                })
                                                .await;
                                                *st.peers.write().await = g.peers;
                                            }
                                            trigger_log_upload(false);
                                        }
                                        Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
                                            st.center_connected.store(false, Ordering::Release);
                                            *st.center_error.write().await = "会话认证过期，正在重新注册".into();
                                            break;
                                        }
                                        Err(e) => {
                                            warn!("heartbeat error: {e}");
                                            st.center_connected.store(false, Ordering::Release);
                                            *st.center_error.write().await = "中心服心跳中断".into();
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    } else {
                        st.center_connected.store(false, Ordering::Release);
                        *st.center_error.write().await = if reg.error.is_empty() {
                            "中心服拒绝注册".into()
                        } else {
                            reg.error
                        };
                    }
                }
            }
            Ok(resp) if resp.status() == reqwest::StatusCode::UNAUTHORIZED => {
                st.center_connected.store(false, Ordering::Release);
                *st.center_error.write().await = "房间号或房间密钥不匹配 (401)".into();
            }
            Ok(resp) => {
                st.center_connected.store(false, Ordering::Release);
                *st.center_error.write().await = format!("中心服返回 HTTP {}", resp.status().as_u16());
            }
            Err(e) => {
                warn!("signaling register error: {e}");
                st.center_connected.store(false, Ordering::Release);
                *st.center_error.write().await = "无法连接中心服（纯局域网直连仍可用）".into();
            }
        }
        tokio::select! {
            _ = shutdown.changed() => { if *shutdown.borrow() { break; } }
            _ = cfg_ver.changed() => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

pub(crate) const DEFAULT_UPDATE_REPO: &str = "ZJK20520/uulite-remote";

pub(crate) fn configured_update_repo() -> String {
    if let Ok(raw) = std::env::var("UULITE_UPDATE_REPO") {
        let trimmed = raw.trim().trim_matches('/');
        let mut parts = trimmed.split('/');
        if let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) {
            let valid = |s: &str| {
                !s.is_empty()
                    && s.len() <= 80
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            };
            if valid(owner) && valid(repo) {
                return format!("{owner}/{repo}");
            }
        }
    }
    DEFAULT_UPDATE_REPO.to_string()
}

fn parse_semver_tuple(raw: &str) -> (u64, u64, u64) {
    let clean = raw
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("");
    let mut parts = clean.split('.');
    let major = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    (major, minor, patch)
}

/// Returns `true` strictly when `latest` is a newer semantic version than `current`.
pub(crate) fn compare_semver(current: &str, latest: &str) -> bool {
    parse_semver_tuple(latest) > parse_semver_tuple(current)
}

/// Strict allowlist for opening external release/download links from the desktop UI.
pub(crate) fn is_allowed_external_url(url: &str) -> bool {
    let u = url.trim();
    if u.is_empty() || u.len() > 512 {
        return false;
    }
    if u.bytes().any(|b| {
        b <= 0x20
            || b >= 0x7f
            || matches!(
                b,
                b'"' | b'\'' | b'`' | b'&' | b'|' | b';' | b'<' | b'>' | b'^' | b'$' | b'\\'
            )
    }) {
        return false;
    }
    let repo = configured_update_repo();
    let repo_prefix = format!("https://github.com/{repo}");
    let matches_repo = u == repo_prefix
        || u.starts_with(&format!("{repo_prefix}/"));
    matches_repo
        || u.starts_with("https://objects.githubusercontent.com/")
        || u.starts_with("https://release-assets.githubusercontent.com/")
}

#[cfg(windows)]
pub(crate) fn read_windows_http_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let settings = hkcu
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = settings.get_value("ProxyEnable").ok()?;
    if enabled == 0 {
        return None;
    }
    let raw: String = settings.get_value("ProxyServer").ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut picked: Option<&str> = None;
    if raw.contains('=') {
        for entry in raw.split(';') {
            let entry = entry.trim();
            if let Some(rest) = entry.strip_prefix("https=") {
                picked = Some(rest.trim());
                break;
            }
            if let Some(rest) = entry.strip_prefix("http=") {
                if picked.is_none() {
                    picked = Some(rest.trim());
                }
            }
        }
    } else {
        picked = Some(raw);
    }
    let host = picked?.trim();
    if host.is_empty() || host.starts_with("socks") {
        return None;
    }
    if host.starts_with("http://") || host.starts_with("https://") {
        Some(host.to_string())
    } else {
        Some(format!("http://{host}"))
    }
}

#[cfg(not(windows))]
pub(crate) fn read_windows_http_proxy() -> Option<String> {
    None
}

pub(crate) async fn fetch_github_release_json(api_url: &str, ua: &str) -> Result<Value, String> {
    let mut clients: Vec<reqwest::Client> = Vec::new();
    if let Some(proxy_url) = read_windows_http_proxy() {
        if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
            if let Ok(c) = reqwest::Client::builder().https_only(true).redirect(reqwest::redirect::Policy::none())
                .proxy(proxy)
                .timeout(Duration::from_secs(6))
                .build()
            {
                clients.push(c);
            }
        }
    }
    if let Ok(c) = reqwest::Client::builder().https_only(true).redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(7))
        .build()
    {
        clients.push(c);
    }
    if let Ok(c) = reqwest::Client::builder().https_only(true).redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(7))
        .build()
    {
        clients.push(c);
    }

    let mut last_err = String::from("无法初始化 HTTP 客户端");
    for client in clients {
        match client
            .get(api_url)
            .header(header::USER_AGENT, ua)
            .header(header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return resp
                        .json::<Value>()
                        .await
                        .map_err(|e| format!("解析发布信息失败: {e}"));
                }
                if status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                {
                    return Err("GitHub API 访问频率受限，请稍后再试或直接打开发布页".into());
                }
                if status == reqwest::StatusCode::NOT_FOUND {
                    return Err("未找到已发布的版本（Release）".into());
                }
                last_err = format!("GitHub 返回 HTTP {}", status.as_u16());
            }
            Err(e) => {
                last_err = format!("网络请求失败（{e}）");
            }
        }
    }
    Err(last_err)
}

fn update_channel_path() -> PathBuf {
    default_config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("UULite")
        })
        .join("update_channel.txt")
}

pub(crate) fn read_update_channel() -> &'static str {
    let primary = std::fs::read_to_string(update_channel_path());
    let raw = primary
        .or_else(|_| {
            let fb = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("UULite")
                .join("update_channel.txt");
            std::fs::read_to_string(fb)
        })
        .unwrap_or_default();
    crate::updater::normalize_channel(&raw)
}

pub(crate) fn write_update_channel(channel: &str) -> &'static str {
    let norm = crate::updater::normalize_channel(channel);
    let p = update_channel_path();
    let wrote = p
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .and_then(|_| std::fs::write(&p, norm))
        .is_ok();
    if !wrote {
        let fb = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("UULite")
            .join("update_channel.txt");
        if let Some(parent) = fb.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&fb, norm);
    }
    norm
}

/// Queries GitHub Releases for the selected channel (`test` pre-release or `main` latest).
pub(crate) async fn query_latest_github_release_for_channel(channel: &str) -> Value {
    let ch = crate::updater::normalize_channel(channel);
    let repo = configured_update_repo();
    let api_url = if ch == "test" {
        format!(
            "https://api.github.com/repos/{repo}/releases/tags/{}",
            crate::updater::TEST_TAG
        )
    } else {
        format!("https://api.github.com/repos/{repo}/releases/latest")
    };
    let fallback_release_url = format!("https://github.com/{repo}/releases");
    let ua = format!("UULite/{}", crate::APP_VERSION);

    let data = match fetch_github_release_json(&api_url, &ua).await {
        Ok(v) => v,
        Err(err) => {
            return json!({
                "ok": false,
                "channel": ch,
                "has_update": false,
                "current_version": crate::APP_VERSION,
                "current_build": crate::APP_BUILD,
                "release_url": fallback_release_url,
                "error": err,
            });
        }
    };

    let tag_name = data
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let latest_version = tag_name.trim_start_matches(['v', 'V']).to_string();
    let raw_html_url = data
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let release_url = if is_allowed_external_url(raw_html_url) {
        raw_html_url.to_string()
    } else {
        fallback_release_url
    };
    let published_at = data
        .get("published_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(10)
        .collect::<String>();
    let raw_body = data
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let notes: String = raw_body.chars().take(600).collect();

    let mut download_url = String::new();
    let mut asset_name = String::new();
    let mut asset_size: u64 = 0;
    let mut android_url = String::new();
    let mut android_name = String::new();

    if let Some(assets) = data.get("assets").and_then(|v| v.as_array()) {
        for a in assets {
            let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dl = a
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let sz = a.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            if !is_allowed_external_url(dl) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if download_url.is_empty() && lower.ends_with(".exe") && lower.contains("setup") {
                download_url = dl.to_string();
                asset_name = name.to_string();
                asset_size = sz;
            } else if android_url.is_empty() && lower.ends_with(".apk") {
                android_url = dl.to_string();
                android_name = name.to_string();
            }
        }
    }

    let remote_build = if ch == "test" {
        crate::updater::parse_build_tag(raw_body).unwrap_or_default()
    } else {
        String::new()
    };
    let has_update = if ch == "test" {
        !remote_build.is_empty() && remote_build.as_str() > crate::APP_BUILD
    } else {
        !latest_version.is_empty() && compare_semver(crate::APP_VERSION, &latest_version)
    };
    let in_app = repo == DEFAULT_UPDATE_REPO
        && if ch == "test" {
            crate::updater::test_available(&data)
        } else {
            crate::updater::available(&data)
        };

    json!({
        "ok": true,
        "channel": ch,
        "has_update": has_update,
        "in_app": in_app,
        "current_version": crate::APP_VERSION,
        "current_build": crate::APP_BUILD,
        "remote_build": remote_build,
        "latest_version": if ch == "test" && !remote_build.is_empty() { remote_build.clone() } else { latest_version },
        "tag_name": tag_name,
        "release_url": release_url,
        "download_url": download_url,
        "asset_name": asset_name,
        "asset_size": asset_size,
        "android_url": android_url,
        "android_name": android_name,
        "published_at": published_at,
        "notes": notes,
    })
}

pub(crate) async fn query_latest_github_release() -> Value {
    query_latest_github_release_for_channel(read_update_channel()).await
}

async fn handle_check_update() -> Json<Value> {
    Json(query_latest_github_release().await)
}

fn is_allowed_cors_origin(origin: &str) -> bool {
    origin.is_empty()
        || origin == "null"
        || origin.starts_with("file://")
        || origin == "http://127.0.0.1"
        || origin.starts_with("http://127.0.0.1:")
        || origin == "http://localhost"
        || origin.starts_with("http://localhost:")
}

async fn cors_for_webview(req: Request<axum::body::Body>, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let allowed = is_allowed_cors_origin(&origin);

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        if allowed {
            let h = resp.headers_mut();
            let val = if origin.is_empty() { "*" } else { &origin };
            if let Ok(hv) = HeaderValue::from_str(val) {
                h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
            }
            h.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, OPTIONS"),
            );
            h.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type"),
            );
        }
        return resp;
    }

    let mut resp = next.run(req).await;
    if allowed && !origin.is_empty() {
        if let Ok(hv) = HeaderValue::from_str(&origin) {
            resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
        }
    }
    resp
}

pub async fn run_daemon(
    cfg_path: PathBuf,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let cfg = AppConfig::load(&cfg_path)?;
    let http = uu_net::isolated_http_client(10)?;
    let (physical_ip, phys_mac) = uu_net::nic::pick_physical_ipv4_and_mac();
    let physical_nic = physical_ip.to_string();
    let mac_addr = phys_mac.map(uu_net::nic::format_mac).unwrap_or_default();
    let encoders: Vec<String> = uu_media::codec::detect_hw_encoders()
        .into_iter()
        .map(|e| format!("{e:?}"))
        .collect();
    let host_secret = Arc::new(RwLock::new(cfg.secret.clone()));
    let host_name = Arc::new(RwLock::new(cfg.hostname.clone()));
    let access_pin = Arc::new(RwLock::new(cfg.access_pin.clone()));
    let controllable = Arc::new(AtomicBool::new(cfg.controllable));
    let allow_bg_control = Arc::new(AtomicBool::new(cfg.allow_bg_control));
    let ui_last_seen_ms = Arc::new(AtomicU64::new(0));
    let (disconnect_tx, disconnect_rx) = watch::channel(0u64);
    let active_client = Arc::new(RwLock::new(None));
    let active_sessions = Arc::new(RwLock::new(ActiveSessionInfo::default()));
    let (config_ver_tx, config_ver_rx) = watch::channel(0u64);

    let et = Arc::new(EtManager::new(cfg.quic_port));
    et.spawn_watchdog(shutdown.clone());
    let lan = Arc::new(LanDiscovery::new(&cfg.room, &cfg.secret, physical_ip));

    // Seed self_dev with deterministic offline ID/code so LAN discovery works even without internet.
    let init_self = make_offline_self(&cfg, &physical_nic);

    let st = Arc::new(DaemonState {
        cfg: RwLock::new(cfg.clone()),
        cfg_path: cfg_path.clone(),
        http,
        et: et.clone(),
        lan: lan.clone(),
        self_dev: RwLock::new(init_self),
        peers: RwLock::new(Vec::new()),
        physical_nic,
        mac_addr,
        encoders,
        host_secret: host_secret.clone(),
        host_name: host_name.clone(),
        access_pin: access_pin.clone(),
        controllable: controllable.clone(),
        allow_bg_control: allow_bg_control.clone(),
        ui_last_seen_ms: ui_last_seen_ms.clone(),
        disconnect_tx,
        active_client: active_client.clone(),
        active_sessions: active_sessions.clone(),
        config_ver_tx,
        center_connected: AtomicBool::new(false),
        center_error: RwLock::new(String::new()),
    });

    // 0. Zero-config LAN UDP broadcast discovery on physical NIC (works even offline).
    {
        let st_lan = st.clone();
        let fallback_name = cfg.hostname.clone();
        let self_provider = Arc::new(move || {
            if !st_lan.is_signaling_active() {
                return (String::new(), String::new(), fallback_name.clone());
            }
            if let Ok(s) = st_lan.self_dev.try_read() {
                (
                    s.id.clone(),
                    if s.code.is_empty() {
                        connect_code(&s.id)
                    } else {
                        s.code.clone()
                    },
                    if s.name.is_empty() {
                        fallback_name.clone()
                    } else {
                        s.name.clone()
                    },
                )
            } else {
                (String::new(), String::new(), fallback_name.clone())
            }
        });
        lan.spawn(self_provider, cfg.quic_port, shutdown.clone());
    }

    // 1. Signaling registration & heartbeat loop (proxy-free; idles cleanly in LAN-only mode).
    tokio::spawn(run_signaling_loop(
        st.clone(),
        config_ver_rx,
        shutdown.clone(),
    ));

    // 2. Native QUIC host streaming server (physical NIC isolated; live-reloads secret & hostname).
    let host_cfg = HostConfig {
        listen_port: cfg.quic_port,
        room_secret: host_secret,
        host_name,
        shared_dir: PathBuf::from(&cfg.shared_dir),
        service_mode: true,
        access_pin,
        controllable,
        allow_bg_control,
        ui_last_seen_ms,
        disconnect_rx,
        active_client,
        active_sessions,
    };
    let host_shutdown = shutdown.clone();
    let auto_update_st = st.clone();
    let mut auto_update_shutdown = shutdown.clone();
    tokio::spawn(async move {
        if let Err(e) = run_host(host_cfg, host_shutdown).await {
            error!("QUIC host server exited: {e}");
        }
    });

    // Test-branch only: automatically check GitHub `test-latest` pre-release and
    // launch a SHA-256 verified silent overwrite install when the host is idle.
    tokio::spawn(async move {
        let mut first = true;
        loop {
            let wait = if first {
                first = false;
                Duration::from_secs(20)
            } else {
                Duration::from_secs(15 * 60)
            };
            tokio::select! {
                _ = auto_update_shutdown.changed() => {
                    if *auto_update_shutdown.borrow() { return; }
                }
                _ = tokio::time::sleep(wait) => {}
            }
            if read_update_channel() != "test" {
                continue;
            }
            let idle = {
                let s = auto_update_st.active_sessions.read().await;
                s.controller.is_none() && s.watchers.is_empty()
            };
            if !idle {
                continue;
            }
            match crate::updater::check_and_run_silent_test_update().await {
                Ok(Some(build)) => {
                    info!(
                        "auto-update: launched silent overwrite install for test build {} (current={})",
                        build,
                        crate::APP_BUILD
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("auto-update: test check/install failed: {e}");
                }
            }
        }
    });

    // 3. Local control API for the foolproof WebView2 UI on 127.0.0.1:8790.
    let app = Router::new()
        .route("/state", get(handle_state))
        .route("/resolve", post(handle_resolve))
        .route("/wol", post(handle_wol))
        .route("/security", post(handle_security))
        .route("/disconnect", post(handle_disconnect))
        .route("/ui-heartbeat", post(handle_ui_heartbeat))
        .route("/ui-bye", post(handle_ui_bye))
        .route("/config", post(handle_update_config))
        .route("/import-config", post(handle_import_config))
        .route("/export-config", post(handle_export_config))
        .route("/test-server", post(handle_test_server))
        .route("/check-update", get(handle_check_update))
        .route("/health", get(|| async { "ok" }))
        .layer(middleware::from_fn(cors_for_webview))
        .with_state(st);

    let addr: SocketAddr = cfg.http_addr.parse()?;
    info!(
        "uulite v{} (build {}) local API listening on http://{}",
        crate::APP_VERSION,
        crate::APP_BUILD,
        addr
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.changed().await;
        })
        .await?;
    et.stop();
    Ok(())
}

#[cfg(windows)]
mod win_scm {
    use super::*;
    use std::ffi::OsString;
    use std::sync::OnceLock;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    struct Init {
        name: String,
        cfg_path: PathBuf,
    }
    static INIT: OnceLock<Init> = OnceLock::new();
    define_windows_service!(ffi_service_main, service_main);

    pub fn run_as_service(name: String, cfg_path: PathBuf) -> Result<()> {
        let _ = INIT.set(Init {
            name: name.clone(),
            cfg_path,
        });
        service_dispatcher::start(&name, ffi_service_main)?;
        Ok(())
    }

    fn service_main(_args: Vec<OsString>) {
        if let Some(init) = INIT.get() {
            let (tx, rx) = watch::channel(false);
            let tx2 = tx.clone();
            let status_handle_slot: Arc<std::sync::Mutex<Option<service_control_handler::ServiceStatusHandle>>> =
                Arc::new(std::sync::Mutex::new(None));
            let slot_cb = status_handle_slot.clone();
            if let Ok(handle) = service_control_handler::register(&init.name, move |ev| match ev {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    if let Ok(g) = slot_cb.lock() {
                        if let Some(h) = g.as_ref() {
                            let _ = h.set_service_status(ServiceStatus {
                                service_type: ServiceType::OWN_PROCESS,
                                current_state: ServiceState::StopPending,
                                controls_accepted: ServiceControlAccept::empty(),
                                exit_code: ServiceExitCode::Win32(0),
                                checkpoint: 0,
                                wait_hint: Duration::from_secs(5),
                                process_id: None,
                            });
                        }
                    }
                    let _ = tx2.send(true);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }) {
                if let Ok(mut g) = status_handle_slot.lock() {
                    *g = Some(handle);
                }
                let set = |state, controls| {
                    let _ = handle.set_service_status(ServiceStatus {
                        service_type: ServiceType::OWN_PROCESS,
                        current_state: state,
                        controls_accepted: controls,
                        exit_code: ServiceExitCode::Win32(0),
                        checkpoint: 0,
                        wait_hint: Duration::from_secs(3),
                        process_id: None,
                    });
                };
                set(ServiceState::StartPending, ServiceControlAccept::empty());
                set(
                    ServiceState::Running,
                    ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                );
                if let Ok(rt) = tokio::runtime::Runtime::new() {
                    let _ = rt.block_on(run_daemon(init.cfg_path.clone(), rx));
                }
                set(ServiceState::Stopped, ServiceControlAccept::empty());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compare_semver, encode_share_uri, enrich_peers, is_allowed_cors_origin,
        is_allowed_external_url, parse_import_config, AppConfig,
    };
    use uu_proto::{connect_code, Peer};

    #[test]
    fn test_app_config_strips_bom_and_normalizes_legacy_v2() {
        let tmp = std::env::temp_dir().join(format!(
            "uulite_cfg_test_{}.json",
            std::process::id()
        ));
        let legacy_bom = "\u{feff}{\"server\":\"http://1.2.3.4:8090\",\"room\":\"100001\",\"secret\":\"abc\",\"hostname\":\"PC1\"}";
        std::fs::write(&tmp, legacy_bom.as_bytes()).unwrap();
        let cfg = AppConfig::normalize_file(&tmp).unwrap();
        assert_eq!(cfg.server, "http://1.2.3.4:8090");
        assert_eq!(cfg.room, "100001");
        assert_eq!(cfg.secret, "abc");
        assert_eq!(cfg.quic_port, 48200);
        assert_eq!(cfg.http_addr, "127.0.0.1:8790");
        let rewritten = std::fs::read(&tmp).unwrap();
        assert!(!rewritten.starts_with(&[0xEF, 0xBB, 0xBF]));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_app_config_allows_empty_server_lan_only_mode() {
        let tmp = std::env::temp_dir().join(format!(
            "uulite_cfg_lan_{}.json",
            std::process::id()
        ));
        std::fs::write(&tmp, br#"{"server":"","room":"","secret":"lan-key"}"#).unwrap();
        let cfg = AppConfig::load(&tmp).unwrap();
        assert!(cfg.server.is_empty());
        assert_eq!(cfg.room, "local");
        assert_eq!(cfg.secret, "lan-key");
        assert_eq!(cfg.quic_port, 48200);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_enrich_peers_populates_code_and_overlay_port() {
        let mut peers = vec![Peer {
            id: "1e3e1002f0ea".into(),
            code: String::new(),
            name: "cloudpc".into(),
            virtual_ip: "10.144.30.3".into(),
            quic_addr: String::new(),
            lan_addr: String::new(),
            ipv6_addr: String::new(),
            online: true,
        }];
        enrich_peers(&mut peers);
        assert_eq!(peers[0].code, connect_code("1e3e1002f0ea"));
        assert_eq!(peers[0].quic_addr, "127.0.0.1:30003");
    }

    #[test]
    fn test_cors_origin_rejects_spoofed_localhost_domain() {
        assert!(is_allowed_cors_origin(""));
        assert!(is_allowed_cors_origin("null"));
        assert!(is_allowed_cors_origin("http://127.0.0.1:8790"));
        assert!(is_allowed_cors_origin("http://localhost:3000"));
        assert!(is_allowed_cors_origin("http://localhost"));
        assert!(!is_allowed_cors_origin("http://localhost.evil.com"));
        assert!(!is_allowed_cors_origin("http://127.0.0.1.evil.com"));
        assert!(!is_allowed_cors_origin("https://example.com"));
    }

    #[test]
    fn test_parse_import_config_all_formats() {
        // 1. uulite:// share URI roundtrip
        let uri = encode_share_uri("http://example.com:8090/", "my-room", "s3cr3t-key", 48200);
        assert!(uri.starts_with("uulite://"));
        let p1 = parse_import_config(&uri).unwrap();
        assert_eq!(p1.server.as_deref(), Some("http://example.com:8090"));
        assert_eq!(p1.room.as_deref(), Some("my-room"));
        assert_eq!(p1.secret.as_deref(), Some("s3cr3t-key"));
        assert_eq!(p1.quic_port, None);
        assert_eq!(p1.hostname, None);

        // 2. Standard config.json (with UTF-8 BOM, preserving local hostname)
        let json_raw = "\u{feff}{\"server\":\"https://relay.demo.org\",\"room\":\"team1\",\"secret\":\"abc123\",\"hostname\":\"OTHER-PC\",\"quic_port\":49100}";
        let p2 = parse_import_config(json_raw).unwrap();
        assert_eq!(p2.server.as_deref(), Some("https://relay.demo.org"));
        assert_eq!(p2.room.as_deref(), Some("team1"));
        assert_eq!(p2.secret.as_deref(), Some("abc123"));
        assert_eq!(p2.quic_port, Some(49100));
        assert_eq!(p2.hostname, None);

        // 3. .env KEY=VALUE format
        let env_raw = "# comment\nUU_SERVER=\"1.2.3.4:8090\"\nUU_ROOM='room9'\nUU_SECRET=xyz987\n";
        let p3 = parse_import_config(env_raw).unwrap();
        assert_eq!(p3.server.as_deref(), Some("http://1.2.3.4:8090"));
        assert_eq!(p3.room.as_deref(), Some("room9"));
        assert_eq!(p3.secret.as_deref(), Some("xyz987"));

        // 4. Bare server host:port
        let p4 = parse_import_config("10.0.0.5:8090").unwrap();
        assert_eq!(p4.server.as_deref(), Some("http://10.0.0.5:8090"));

        // 5. Rejects invalid text
        assert!(parse_import_config("hello world not a config").is_err());
    }

    #[test]
    fn test_compare_semver() {
        assert!(compare_semver("3.9.27", "v3.9.28"));
        assert!(compare_semver("3.9.27-native", "3.10.0"));
        assert!(compare_semver("3.9.27", "4.0.0"));
        assert!(!compare_semver("3.9.28", "v3.9.28"));
        assert!(!compare_semver("3.9.28", "v3.9.27"));
        assert!(!compare_semver("3.10.0", "3.9.99"));
    }

    #[test]
    fn test_is_allowed_external_url() {
        assert!(is_allowed_external_url(
            "https://github.com/ZJK20520/uulite-remote/releases/tag/v3.9.28"
        ));
        assert!(is_allowed_external_url(
            "https://github.com/ZJK20520/uulite-remote/releases/download/v3.9.28/UULite-v3.9.28-Setup.exe"
        ));
        assert!(is_allowed_external_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(!is_allowed_external_url("https://evil.example.com/setup.exe"));
        assert!(!is_allowed_external_url(
            "https://github.com/ZJK20520/uulite-remote-evil/releases"
        ));
        assert!(!is_allowed_external_url(
            "https://github.com/ZJK20520/uulite-remote/releases & calc.exe"
        ));
        assert!(!is_allowed_external_url("file:///C:/Windows/System32/cmd.exe"));
    }
}

#[cfg(not(windows))]
mod win_scm {
    use super::*;
    pub fn run_as_service(_name: String, cfg_path: PathBuf) -> Result<()> {
        let (_tx, rx) = watch::channel(false);
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(run_daemon(cfg_path, rx))
    }
}

pub use win_scm::run_as_service;
