use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tracing::info;
use uu_proto::{connect_code, normalize_code, Device, GenericResp, Peer, RegisterReq, RegisterResp};

const SESSION_TTL: Duration = Duration::from_secs(90);
const STALE_EVICT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_DEBUG_HEADER_BYTES: usize = 64 * 1024;
const MAX_DEBUG_FILES: usize = 16;
const MAX_DEBUG_FILE_BYTES: u64 = 12 * 1024 * 1024;
const MAX_DEBUG_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DEBUG_BUNDLES_KEPT: usize = 100;

#[derive(Parser, Debug)]
#[command(
    name = "uu-relay-server",
    about = "UU Lite v3 native signaling & EasyTier coordination server"
)]
struct Args {
    /// Listen address (or env UU_ADDR)
    #[arg(long)]
    addr: Option<String>,
    /// Room ID (or env UU_ROOM, default: 100001)
    #[arg(long)]
    room: Option<String>,
    /// Shared room secret (or env UU_SECRET; required)
    #[arg(long)]
    secret: Option<String>,
    /// Optional device ID salt (or env UU_ID_SALT)
    #[arg(long)]
    idsalt: Option<String>,
    /// EasyTier peer URI advertised to clients, e.g. tcp://1.2.3.4:11010 (or env UU_ET_PEER)
    #[arg(long)]
    et_peer: Option<String>,
    /// EasyTier network name (or env UU_ET_NETWORK, defaults to room)
    #[arg(long)]
    et_network: Option<String>,
    /// EasyTier network secret (or env UU_ET_SECRET, defaults to room secret)
    #[arg(long)]
    et_secret: Option<String>,
    /// /24 prefix for EasyTier virtual IPs (or env UU_VPN_PREFIX, default: 10.144.30)
    #[arg(long)]
    vpn_prefix: Option<String>,
    /// Enable authenticated POST /api/debug-logs for test builds (or env UU_ALLOW_DEBUG_LOGS=1)
    #[arg(long)]
    allow_debug_logs: bool,
    /// Directory to store uploaded debug logs (or env UU_DEBUG_LOGS_DIR, default: ./debug-logs)
    #[arg(long)]
    debug_logs_dir: Option<String>,
    // Accept obsolete flags from existing service units without enabling a data relay.
    #[arg(long, hide = true)]
    relay_addr: Option<String>,
    #[arg(long, hide = true)]
    allow_relay: Option<bool>,
}

fn resolve_opt(cli: Option<String>, env_key: &str, default: &str) -> String {
    cli.filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var(env_key).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| default.to_string())
}

struct DeviceEntry {
    dev: Device,
    dev_sec: String,
    controller_only: bool,
    last_ping: Instant,
}

struct ServerState {
    room: String,
    secret: String,
    id_salt: String,
    et_peer: String,
    et_network: String,
    et_secret: String,
    vpn_prefix: String,
    debug_logs_dir: Option<PathBuf>,
    by_id: HashMap<String, DeviceEntry>,
}

impl ServerState {
    fn stable_id(&self, hwid: &str) -> String {
        let mut h = Sha256::new();
        h.update(format!("{}|{}|{}", self.id_salt, self.room, hwid).as_bytes());
        hex::encode(&h.finalize()[..6])
    }

    /// Deterministically assigns a unique overlay IPv4 (`<vpn_prefix>.2`..`.253`)
    /// when EasyTier coordination (`et_peer`) is enabled.
    fn alloc_virtual_ip(&self, id: &str) -> String {
        if self.et_peer.trim().is_empty() || self.vpn_prefix.trim().is_empty() {
            return String::new();
        }
        if let Some(existing) = self.by_id.get(id) {
            if !existing.dev.virtual_ip.is_empty() {
                return existing.dev.virtual_ip.clone();
            }
        }
        let used: HashSet<&str> = self
            .by_id
            .values()
            .filter(|e| !e.dev.virtual_ip.is_empty())
            .map(|e| e.dev.virtual_ip.as_str())
            .collect();

        let mut h = Sha256::new();
        h.update(format!("vip|{}|{}", self.room, id).as_bytes());
        let digest = h.finalize();
        // Host octet range: 2..=253 (reserves .0, .1 gateway, .254 relay node, .255 broadcast).
        let start = 2u16 + (u16::from_be_bytes([digest[0], digest[1]]) % 252);
        let prefix = self.vpn_prefix.trim().trim_end_matches('.');
        for step in 0..252u16 {
            let octet = 2 + ((start - 2 + step) % 252);
            let candidate = format!("{prefix}.{octet}");
            if !used.contains(candidate.as_str()) {
                return candidate;
            }
        }
        String::new()
    }

    fn peers_for(&self, self_id: &str) -> Vec<Peer> {
        let mut out: Vec<Peer> = self
            .by_id
            .values()
            .filter(|e| e.dev.id != self_id && !e.controller_only)
            .map(|e| Peer {
                id: e.dev.id.clone(),
                code: connect_code(&e.dev.id),
                name: e.dev.name.clone(),
                virtual_ip: e.dev.virtual_ip.clone(),
                quic_addr: e.dev.quic_addr.clone(),
                lan_addr: e.dev.lan_addr.clone(),
                ipv6_addr: e.dev.ipv6_addr.clone(),
                online: e.dev.online,
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    fn authed_id(&self, headers: &HeaderMap) -> Option<String> {
        let id = headers.get("X-Device")?.to_str().ok()?;
        let sec = headers.get("X-Device-Secret")?.to_str().ok()?;
        let entry = self.by_id.get(id)?;
        if entry.dev_sec.as_bytes().ct_eq(sec.as_bytes()).into() {
            Some(id.to_string())
        } else {
            None
        }
    }
}

type Shared = Arc<Mutex<ServerState>>;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn rand_hex(len: usize) -> String {
    let mut b = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

async fn handle_health(State(state): State<Shared>) -> Json<Value> {
    let s = state.lock().await;
    Json(json!({
        "ok": true,
        "service": "uu-relay-server",
        "version": "3.9.2",
        "et_enabled": !s.et_peer.trim().is_empty(),
        "allow_relay": false,
        "debug_logs": s.debug_logs_dir.is_some(),
        "peers": s.by_id.values().filter(|e| !e.controller_only).count(),
        "controllers": s.by_id.values().filter(|e| e.controller_only).count(),
    }))
}

async fn handle_register(
    State(state): State<Shared>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Json(req): Json<RegisterReq>,
) -> (StatusCode, Json<RegisterResp>) {
    let mut s = state.lock().await;
    let room_ok: bool = req.room.as_bytes().ct_eq(s.room.as_bytes()).into();
    let sec_ok: bool = req.secret.as_bytes().ct_eq(s.secret.as_bytes()).into();
    if !room_ok || !sec_ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(RegisterResp {
                error: "room or secret mismatch".into(),
                ..Default::default()
            }),
        );
    }
    if req.hwid.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(RegisterResp {
                error: "missing hwid".into(),
                ..Default::default()
            }),
        );
    }

    let id = s.stable_id(&req.hwid);
    let controller_only = req.controller_only || req.local_quic_port == 0;
    let quic_port = if req.local_quic_port > 0 {
        req.local_quic_port
    } else {
        48200
    };
    let virtual_ip = s.alloc_virtual_ip(&id);
    // When EasyTier overlay is enabled, leave quic_addr empty so clients map
    // the peer's virtual_ip to their local EasyTier UDP forward (127.0.0.1:30000+N)
    // while preferring lan_addr on the same subnet.
    let quic_addr = if controller_only || !virtual_ip.is_empty() {
        String::new()
    } else {
        format!("{}:{}", remote.ip(), quic_port)
    };
    let lan_addr = if !controller_only
        && !req.lan_ip.trim().is_empty()
        && req.lan_ip.trim() != "0.0.0.0"
    {
        format!("{}:{}", req.lan_ip.trim(), quic_port)
    } else {
        String::new()
    };
    let ipv6_addr = if controller_only {
        String::new()
    } else {
        req.ipv6_addr.trim().to_string()
    };

    if !s.by_id.contains_key(&id) {
        s.by_id.insert(
            id.clone(),
            DeviceEntry {
                dev: Device {
                    id: id.clone(),
                    code: connect_code(&id),
                    name: req.hostname.clone(),
                    virtual_ip: virtual_ip.clone(),
                    quic_addr: quic_addr.clone(),
                    lan_addr: lan_addr.clone(),
                    ipv6_addr: ipv6_addr.clone(),
                    online: true,
                    last_seen: now_unix(),
                    secret: String::new(),
                },
                dev_sec: rand_hex(16),
                controller_only,
                last_ping: Instant::now(),
            },
        );
    }

    let self_device = {
        let e = s.by_id.get_mut(&id).unwrap();
        if !req.hostname.is_empty() {
            e.dev.name = req.hostname;
        }
        if e.dev.virtual_ip.is_empty() {
            e.dev.virtual_ip = virtual_ip;
        }
        e.dev.quic_addr = quic_addr;
        e.dev.lan_addr = lan_addr;
        e.dev.ipv6_addr = ipv6_addr;
        e.controller_only = controller_only;
        e.dev.online = true;
        e.last_ping = Instant::now();
        e.dev.last_seen = now_unix();
        let mut d = e.dev.clone();
        d.secret = e.dev_sec.clone();
        d
    };

    let peers = s.peers_for(&id);
    let et_server = s.et_peer.clone();
    let et_network = if et_server.is_empty() {
        String::new()
    } else {
        s.et_network.clone()
    };
    let et_secret = if et_server.is_empty() {
        String::new()
    } else {
        s.et_secret.clone()
    };
    (
        StatusCode::OK,
        Json(RegisterResp {
            ok: true,
            error: String::new(),
            self_device,
            peers,
            relay_addr: String::new(),
            et_server,
            et_network,
            et_secret,
            allow_relay: false,
        }),
    )
}

async fn handle_heartbeat(
    State(state): State<Shared>,
    headers: HeaderMap,
) -> (StatusCode, Json<GenericResp>) {
    let mut s = state.lock().await;
    let Some(id) = s.authed_id(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(GenericResp {
                error: "unauthorized".into(),
                ..Default::default()
            }),
        );
    };
    if let Some(e) = s.by_id.get_mut(&id) {
        e.dev.online = true;
        e.last_ping = Instant::now();
        e.dev.last_seen = now_unix();
    }
    let peers = s.peers_for(&id);
    (
        StatusCode::OK,
        Json(GenericResp {
            ok: true,
            peers,
            ..Default::default()
        }),
    )
}

#[derive(Deserialize)]
struct LookupReq {
    code: String,
}

async fn handle_lookup(
    State(state): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<LookupReq>,
) -> (StatusCode, Json<GenericResp>) {
    let s = state.lock().await;
    if s.authed_id(&headers).is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(GenericResp {
                error: "unauthorized".into(),
                ..Default::default()
            }),
        );
    }
    let Some(want) = normalize_code(&req.code) else {
        return (
            StatusCode::NOT_FOUND,
            Json(GenericResp {
                error: "no device with that code".into(),
                ..Default::default()
            }),
        );
    };
    for e in s.by_id.values() {
        if e.controller_only {
            continue;
        }
        if normalize_code(&connect_code(&e.dev.id)).as_deref() == Some(want.as_str()) {
            return (
                StatusCode::OK,
                Json(GenericResp {
                    ok: true,
                    peers: vec![Peer {
                        id: e.dev.id.clone(),
                        code: connect_code(&e.dev.id),
                        name: e.dev.name.clone(),
                        virtual_ip: e.dev.virtual_ip.clone(),
                        quic_addr: e.dev.quic_addr.clone(),
                        lan_addr: e.dev.lan_addr.clone(),
                        ipv6_addr: e.dev.ipv6_addr.clone(),
                        online: e.dev.online,
                    }],
                    ..Default::default()
                }),
            );
        }
    }
    (
        StatusCode::NOT_FOUND,
        Json(GenericResp {
            error: "no device with that code".into(),
            ..Default::default()
        }),
    )
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let args = Args::parse();

    let addr_str = resolve_opt(args.addr, "UU_ADDR", "0.0.0.0:8090");
    let room = resolve_opt(args.room, "UU_ROOM", "100001");
    let secret = resolve_opt(args.secret, "UU_SECRET", "");
    if secret.is_empty() {
        eprintln!("ERROR: room secret is required (pass --secret <SECRET> or set env UU_SECRET)");
        std::process::exit(2);
    }
    let id_salt = resolve_opt(args.idsalt, "UU_ID_SALT", "");
    let et_peer = resolve_opt(args.et_peer, "UU_ET_PEER", "");
    let et_network = resolve_opt(args.et_network, "UU_ET_NETWORK", &room);
    let et_secret = resolve_opt(args.et_secret, "UU_ET_SECRET", &secret);
    let vpn_prefix = resolve_opt(args.vpn_prefix, "UU_VPN_PREFIX", "10.144.30");
    if args.allow_relay == Some(true) || args.relay_addr.is_some()
        || std::env::var_os("UU_RELAY_ADDR").is_some()
        || std::env::var("UU_ALLOW_RELAY").is_ok_and(|v| !matches!(v.as_str(), "false" | "0"))
    {
        tracing::warn!("legacy relay settings ignored, only direct peer sessions are supported");
    }

    let allow_debug_logs = args.allow_debug_logs
        || std::env::var("UU_ALLOW_DEBUG_LOGS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let debug_logs_dir = allow_debug_logs.then(|| {
        PathBuf::from(resolve_opt(args.debug_logs_dir, "UU_DEBUG_LOGS_DIR", "./debug-logs"))
    });
    if let Some(ref dir) = debug_logs_dir {
        tracing::warn!(
            "TEST FEATURE ENABLED: POST /api/debug-logs accepts raw unredacted client logs -> {}",
            dir.display()
        );
    }

    let state = Arc::new(Mutex::new(ServerState {
        room: room.clone(),
        secret,
        id_salt,
        et_peer: et_peer.clone(),
        et_network,
        et_secret,
        vpn_prefix: vpn_prefix.clone(),
        debug_logs_dir,
        by_id: HashMap::new(),
    }));

    let reaper = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(20));
        loop {
            tick.tick().await;
            let mut s = reaper.lock().await;
            s.by_id.retain(|_, e| e.last_ping.elapsed() <= STALE_EVICT_TTL);
            for e in s.by_id.values_mut() {
                if e.last_ping.elapsed() > SESSION_TTL {
                    e.dev.online = false;
                }
            }
        }
    });

    let app = Router::new()
        .route("/api/register", post(handle_register))
        .route("/api/heartbeat", post(handle_heartbeat))
        .route("/api/lookup", post(handle_lookup))
        .route(
            "/api/debug-logs",
            post(handle_debug_logs).layer(DefaultBodyLimit::max(
                (MAX_DEBUG_TOTAL_BYTES as usize) + MAX_DEBUG_HEADER_BYTES + 1024,
            )),
        )
        .route("/health", get(handle_health))
        .with_state(state);

    let bind_addr: SocketAddr = addr_str.parse().expect("invalid --addr / UU_ADDR");
    info!(
        "uu-relay-server v3.9 listening on {} room={} et_peer={} vpn_prefix={} direct_only=true",
        bind_addr,
        room,
        if et_peer.is_empty() { "(disabled)" } else { &et_peer },
        vpn_prefix
    );
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .expect("bind failed");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("serve failed");
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
struct DebugLogFileMeta {
    name: String,
    #[serde(default)]
    source_hint: String,
    #[serde(default)]
    original_bytes: u64,
    sent_bytes: u64,
    #[serde(default)]
    truncated: bool,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
struct DebugLogHeader {
    #[serde(default)]
    role: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    build: String,
    #[serde(default)]
    host_name: String,
    #[serde(default)]
    utc: String,
    #[serde(default)]
    os: String,
    files: Vec<DebugLogFileMeta>,
}

fn sanitize_path_part(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn valid_log_leaf(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '<', '>', '?', '*', '"', '|'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn utc_compact_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

fn prune_old_debug_bundles(root: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let p = e.path();
            if p.is_dir() {
                let name = e.file_name().to_string_lossy().into_owned();
                Some((name, p))
            } else {
                None
            }
        })
        .collect();
    if dirs.len() <= MAX_DEBUG_BUNDLES_KEPT {
        return;
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    let drop_n = dirs.len() - MAX_DEBUG_BUNDLES_KEPT;
    for (_, p) in dirs.into_iter().take(drop_n) {
        let _ = std::fs::remove_dir_all(p);
    }
}

async fn handle_debug_logs(
    State(state): State<Shared>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let (base_dir, dev_id) = {
        let s = state.lock().await;
        let Some(ref dir) = s.debug_logs_dir else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "ok": false, "error": "debug log upload disabled" })),
            );
        };
        let Some(id) = s.authed_id(&headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "ok": false, "error": "unauthorized" })),
            );
        };
        (dir.clone(), id)
    };

    if body.len() < 4 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "payload too short" })),
        );
    }
    let header_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
    if header_len == 0 || header_len > MAX_DEBUG_HEADER_BYTES || body.len() < 4 + header_len {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid header length" })),
        );
    }
    let Ok(header) = serde_json::from_slice::<DebugLogHeader>(&body[4..4 + header_len]) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid header json" })),
        );
    };
    if header.files.len() > MAX_DEBUG_FILES {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "too many files" })),
        );
    }

    let mut offset = 4 + header_len;
    let mut total_bytes = 0u64;
    let mut files_to_write: Vec<(String, Vec<u8>)> = Vec::with_capacity(header.files.len());
    for f in &header.files {
        if !valid_log_leaf(&f.name) || f.sent_bytes > MAX_DEBUG_FILE_BYTES {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid file entry" })),
            );
        }
        let Some(next_total) = total_bytes.checked_add(f.sent_bytes) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "size overflow" })),
            );
        };
        if next_total > MAX_DEBUG_TOTAL_BYTES {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "bundle exceeds limit" })),
            );
        }
        let size = f.sent_bytes as usize;
        if body.len().saturating_sub(offset) < size {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "truncated payload" })),
            );
        }
        files_to_write.push((f.name.clone(), body[offset..offset + size].to_vec()));
        offset += size;
        total_bytes = next_total;
    }

    let safe_dev = sanitize_path_part(&dev_id, "dev");
    let folder = format!(
        "latest-{}-{}",
        safe_dev,
        sanitize_path_part(&header.host_name, "host")
    );
    let save_dir = base_dir.join(&folder);
    let folder_keep = folder.clone();
    let file_count = files_to_write.len();
    let header_clone = header.clone();
    let write_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(&base_dir)?;
        // Keep only the latest bundle per device_id so repeated uploads never fill disk.
        if let Ok(rd) = std::fs::read_dir(&base_dir) {
            let needle = format!("-{safe_dev}-");
            for entry in rd.filter_map(Result::ok) {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if p.is_dir() && name != folder_keep && name.contains(&needle) {
                    let _ = std::fs::remove_dir_all(p);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&save_dir);
        std::fs::create_dir_all(&save_dir)?;
        for (name, bytes) in files_to_write {
            std::fs::write(save_dir.join(name), &bytes)?;
        }
        let info = serde_json::to_vec_pretty(&json!({
            "device_id": dev_id,
            "received_utc": utc_compact_now(),
            "bundle": header_clone,
        }))
        .unwrap_or_default();
        std::fs::write(save_dir.join("bundle-info.json"), info)?;
        prune_old_debug_bundles(&base_dir);
        Ok(())
    })
    .await;

    match write_res {
        Ok(Ok(())) => {
            info!(
                "debug-logs uploaded -> {} (files={}, bytes={}, host={})",
                folder, file_count, total_bytes, header.host_name
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "saved_dir": folder,
                    "files": file_count,
                    "bytes": total_bytes
                })),
            )
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": "failed to save logs" })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn test_state(et_peer: &str) -> Shared {
        Arc::new(Mutex::new(ServerState {
            room: "100001".into(),
            secret: "top-secret".into(),
            id_salt: "salt".into(),
            et_peer: et_peer.into(),
            et_network: "100001".into(),
            et_secret: "top-secret".into(),
            vpn_prefix: "10.144.30".into(),
            debug_logs_dir: None,
            by_id: HashMap::new(),
        }))
    }

    #[tokio::test]
    async fn test_allow_relay_policy_propagated_in_register_and_health() {
        let st = test_state("tcp://203.0.113.10:11010");
        let Json(health) = handle_health(State(st.clone())).await;
        assert_eq!(health["allow_relay"], json!(false));

        let (code, Json(reg)) = handle_register(
            State(st),
            ConnectInfo("203.0.113.50:51000".parse().unwrap()),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "hw-p2p".into(),
                hostname: "pc-p2p".into(),
                local_quic_port: 48200,
                lan_ip: String::new(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(reg.ok);
        assert!(!reg.allow_relay);
        assert!(reg.relay_addr.is_empty());
    }

    #[tokio::test]
    async fn test_register_heartbeat_and_lookup() {
        let st = test_state("");
        let addr1: SocketAddr = "192.168.1.10:50000".parse().unwrap();
        let (code1, Json(reg1)) = handle_register(
            State(st.clone()),
            ConnectInfo(addr1),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "hw-1".into(),
                hostname: "pc-a".into(),
                local_quic_port: 48200,
                lan_ip: "192.168.10.21".into(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(code1, StatusCode::OK);
        assert!(reg1.ok);
        assert_eq!(reg1.self_device.quic_addr, "192.168.1.10:48200");
        assert_eq!(reg1.self_device.lan_addr, "192.168.10.21:48200");
        assert!(reg1.et_server.is_empty());

        let addr2: SocketAddr = "192.168.1.11:50001".parse().unwrap();
        let (code2, Json(reg2)) = handle_register(
            State(st.clone()),
            ConnectInfo(addr2),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "hw-2".into(),
                hostname: "pc-b".into(),
                local_quic_port: 48200,
                lan_ip: "192.168.10.22".into(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(code2, StatusCode::OK);
        assert_eq!(reg2.peers.len(), 1);
        assert_eq!(reg2.peers[0].name, "pc-a");
        assert_eq!(reg2.peers[0].lan_addr, "192.168.10.21:48200");

        let mut headers = HeaderMap::new();
        headers.insert("X-Device", HeaderValue::from_str(&reg2.self_device.id).unwrap());
        headers.insert(
            "X-Device-Secret",
            HeaderValue::from_str(&reg2.self_device.secret).unwrap(),
        );

        let (hb_code, Json(hb)) = handle_heartbeat(State(st.clone()), headers.clone()).await;
        assert_eq!(hb_code, StatusCode::OK);
        assert!(hb.ok);
        assert_eq!(hb.peers.len(), 1);

        let (lk_code, Json(lk)) = handle_lookup(
            State(st.clone()),
            headers,
            Json(LookupReq {
                code: reg1.self_device.code.to_lowercase().replace('-', ""),
            }),
        )
        .await;
        assert_eq!(lk_code, StatusCode::OK);
        assert_eq!(lk.peers.len(), 1);
        assert_eq!(lk.peers[0].id, reg1.self_device.id);
    }

    #[tokio::test]
    async fn test_easytier_overlay_vip_allocation_and_auth() {
        let st = test_state("tcp://203.0.113.10:11010");
        let addr1: SocketAddr = "203.0.113.50:51000".parse().unwrap();

        // Wrong secret rejected.
        let (bad_code, _) = handle_register(
            State(st.clone()),
            ConnectInfo(addr1),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "wrong".into(),
                hwid: "hw-1".into(),
                hostname: "pc-a".into(),
                local_quic_port: 48200,
                lan_ip: "192.168.1.5".into(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(bad_code, StatusCode::UNAUTHORIZED);

        let (code1, Json(reg1)) = handle_register(
            State(st.clone()),
            ConnectInfo(addr1),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "hw-1".into(),
                hostname: "pc-a".into(),
                local_quic_port: 48200,
                lan_ip: "192.168.1.5".into(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(code1, StatusCode::OK);
        assert_eq!(reg1.et_server, "tcp://203.0.113.10:11010");
        assert_eq!(reg1.et_network, "100001");
        assert!(reg1.self_device.virtual_ip.starts_with("10.144.30."));
        assert!(reg1.self_device.quic_addr.is_empty());

        let (code2, Json(reg2)) = handle_register(
            State(st.clone()),
            ConnectInfo("203.0.113.51:51001".parse().unwrap()),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "hw-2".into(),
                hostname: "pc-b".into(),
                local_quic_port: 48200,
                lan_ip: "192.168.1.6".into(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(code2, StatusCode::OK);
        assert!(reg2.self_device.virtual_ip.starts_with("10.144.30."));
        assert_ne!(reg1.self_device.virtual_ip, reg2.self_device.virtual_ip);
        assert_eq!(reg2.peers[0].virtual_ip, reg1.self_device.virtual_ip);
    }

    #[tokio::test]
    async fn test_controller_only_phone_hidden_from_peers() {
        let st = test_state("tcp://203.0.113.10:11010");
        let (c_pc, Json(reg_pc)) = handle_register(
            State(st.clone()),
            ConnectInfo("203.0.113.50:51000".parse().unwrap()),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "pc-host-1".into(),
                hostname: "DEMO-PC".into(),
                local_quic_port: 48200,
                lan_ip: "192.168.1.10".into(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        assert_eq!(c_pc, StatusCode::OK);

        // Android phone registers with controller_only = true & local_quic_port = 0
        let (c_mob, Json(reg_mob)) = handle_register(
            State(st.clone()),
            ConnectInfo("203.0.113.55:51002".parse().unwrap()),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "android-phone-1".into(),
                hostname: "DEMO-PHONE".into(),
                local_quic_port: 0,
                lan_ip: String::new(),
                ipv6_addr: String::new(),
                controller_only: true,
            }),
        )
        .await;
        assert_eq!(c_mob, StatusCode::OK);
        // Phone still receives a virtual IP so it can join EasyTier P2P and control PCs
        assert!(reg_mob.self_device.virtual_ip.starts_with("10.144.30."));
        assert_eq!(reg_mob.peers.len(), 1);
        assert_eq!(reg_mob.peers[0].name, "DEMO-PC");

        // PC heartbeat must NOT see the Android phone in its controllable peer list!
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Device",
            HeaderValue::from_str(&reg_pc.self_device.id).unwrap(),
        );
        headers.insert(
            "X-Device-Secret",
            HeaderValue::from_str(&reg_pc.self_device.secret).unwrap(),
        );
        let (hb_code, Json(hb)) = handle_heartbeat(State(st.clone()), headers).await;
        assert_eq!(hb_code, StatusCode::OK);
        assert!(hb.peers.is_empty(), "controller-only phone leaked into PC peer list: {:?}", hb.peers);
    }

    #[tokio::test]
    async fn test_debug_log_upload_gated_and_saves_bundle() {
        let st = test_state("");
        let (c_off, _) = handle_debug_logs(State(st.clone()), HeaderMap::new(), Bytes::new()).await;
        assert_eq!(c_off, StatusCode::NOT_FOUND);

        let dir = std::env::temp_dir().join(format!("uulite-relay-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut s = st.lock().await;
            s.debug_logs_dir = Some(dir.clone());
        }
        let (c_unauth, _) =
            handle_debug_logs(State(st.clone()), HeaderMap::new(), Bytes::new()).await;
        assert_eq!(c_unauth, StatusCode::UNAUTHORIZED);

        let (_, Json(reg)) = handle_register(
            State(st.clone()),
            ConnectInfo("127.0.0.1:41000".parse().unwrap()),
            Json(RegisterReq {
                room: "100001".into(),
                secret: "top-secret".into(),
                hwid: "hw-log".into(),
                hostname: "LOG-PC".into(),
                local_quic_port: 48200,
                lan_ip: String::new(),
                ipv6_addr: String::new(),
                controller_only: false,
            }),
        )
        .await;
        let mut headers = HeaderMap::new();
        headers.insert("X-Device", HeaderValue::from_str(&reg.self_device.id).unwrap());
        headers.insert(
            "X-Device-Secret",
            HeaderValue::from_str(&reg.self_device.secret).unwrap(),
        );

        let bad_hdr = serde_json::to_vec(&json!({
            "host_name": "LOG-PC",
            "files": [{ "name": "../evil.log", "sent_bytes": 3 }]
        }))
        .unwrap();
        let mut bad_buf = (bad_hdr.len() as u32).to_le_bytes().to_vec();
        bad_buf.extend_from_slice(&bad_hdr);
        bad_buf.extend_from_slice(b"abc");
        let (c_bad, _) =
            handle_debug_logs(State(st.clone()), headers.clone(), Bytes::from(bad_buf)).await;
        assert_eq!(c_bad, StatusCode::BAD_REQUEST);

        let payload = b"hello full log";
        let hdr = serde_json::to_vec(&json!({
            "role": "service",
            "host_name": "LOG-PC",
            "files": [{ "name": "programdata-uulite.log", "sent_bytes": payload.len() }]
        }))
        .unwrap();
        let mut buf = (hdr.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(&hdr);
        buf.extend_from_slice(payload);
        let (c_ok, Json(resp)) =
            handle_debug_logs(State(st), headers, Bytes::from(buf)).await;
        assert_eq!(c_ok, StatusCode::OK);
        assert_eq!(resp["ok"], json!(true));
        let saved = dir.join(resp["saved_dir"].as_str().unwrap());
        assert_eq!(
            std::fs::read(saved.join("programdata-uulite.log")).unwrap(),
            payload
        );
        assert!(saved.join("bundle-info.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
