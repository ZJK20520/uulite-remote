//! Android JNI QUIC remote-desktop controller core for UU Lite (`libuulite_android.so`).
//!
//! Reuses `uu-proto` and `uu-net` directly so the Android phone app speaks the exact same
//! zero-HoL QUIC (`uulite-v3`) protocol as the Windows desktop client:
//!   - Auto LAN UDP beacon discovery (`48202`) + Center Server `/api/register` peer roster
//!   - 1-click `uulite://` share URI & config import parser
//!   - Direct LAN / Direct IPv6 / Tailscale / Custom IP:Port QUIC connections
//!   - Zero-copy H.264 / H.265 (HEVC) Annex-B bitstream delivery to Android hardware `MediaCodec`
//!   - Stereo 48 kHz IMA-ADPCM (`UA`) datagram decoding to Android `AudioTrack`
//!   - Zero-HoL `UM`/`UR` mouse datagrams, reliable clicks/keys/combos, multi-monitor switch,
//!     single-controller lock (`CONTROLLER_BUSY` -> Watch Mode fallback), and Watch Mode pen sync.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use jni::objects::{GlobalRef, JClass, JFloatArray, JObject, JString, JValue};
use jni::sys::{jboolean, jbyteArray, jfloat, jint, jlong, jstring};
use jni::{JNIEnv, JavaVM};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use uu_proto::{
    overlay_quic_port, read_frame, room_beacon_tag, write_frame, ControlMsg, HostInfo, Peer,
    RegisterReq, RegisterResp, VideoCodec, VideoFrame, LAN_DISCOVERY_PORT,
};

const AUDIO_MAGIC: [u8; 2] = [b'U', b'A'];
const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408,
    449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
    2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630,
    9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];

fn decode_adpcm_packet(pkt: &[u8]) -> Option<(u32, Vec<i16>)> {
    if pkt.len() < 14 || pkt[0..2] != AUDIO_MAGIC {
        return None;
    }
    let sample_rate = u16::from_le_bytes([pkt[6], pkt[7]]) as u32;
    if !(8_000..=192_000).contains(&sample_rate) {
        return None;
    }
    let mut pred_l = i16::from_le_bytes([pkt[8], pkt[9]]) as i32;
    let mut pred_r = i16::from_le_bytes([pkt[10], pkt[11]]) as i32;
    let mut idx_l = (pkt[12] as i32).clamp(0, 88);
    let mut idx_r = (pkt[13] as i32).clamp(0, 88);

    #[inline]
    fn step_nibble(pred: &mut i32, index: &mut i32, code: u8) -> i16 {
        let step = IMA_STEP_TABLE[*index as usize];
        let mut vpdiff = step >> 3;
        if (code & 4) != 0 {
            vpdiff += step;
        }
        if (code & 2) != 0 {
            vpdiff += step >> 1;
        }
        if (code & 1) != 0 {
            vpdiff += step >> 2;
        }
        if (code & 8) != 0 {
            *pred -= vpdiff;
        } else {
            *pred += vpdiff;
        }
        *pred = (*pred).clamp(-32768, 32767);
        *index = (*index + IMA_INDEX_TABLE[(code & 15) as usize]).clamp(0, 88);
        *pred as i16
    }

    let body = &pkt[14..];
    let mut pcm = Vec::with_capacity((body.len() + 1) * 2);
    pcm.push(pred_l as i16);
    pcm.push(pred_r as i16);
    for &b in body {
        pcm.push(step_nibble(&mut pred_l, &mut idx_l, b & 0x0F));
        pcm.push(step_nibble(&mut pred_r, &mut idx_r, (b >> 4) & 0x0F));
    }
    Some((sample_rate, pcm))
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

struct SessionHandle {
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    conn: Arc<Mutex<Option<quinn::Connection>>>,
    stop: Arc<AtomicBool>,
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

fn sessions() -> &'static Mutex<HashMap<u64, SessionHandle>> {
    static MAP: OnceLock<Mutex<HashMap<u64, SessionHandle>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

const ROUTE_CACHE_TTL: Duration = Duration::from_secs(600);

fn route_cache() -> &'static Mutex<HashMap<String, (SocketAddr, Instant)>> {
    static MAP: OnceLock<Mutex<HashMap<String, (SocketAddr, Instant)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn route_cache_key(addrs: &[SocketAddr]) -> String {
    if let Some(ov) = addrs.iter().find(|a| a.ip().is_loopback()) {
        return format!("ov:{ov}");
    }
    let mut parts: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
    parts.sort();
    parts.join(",")
}

fn lookup_cached_route(key: &str, addrs: &[SocketAddr]) -> Option<SocketAddr> {
    let map = route_cache().lock().ok()?;
    let (addr, ts) = map.get(key)?;
    if ts.elapsed() <= ROUTE_CACHE_TTL && addrs.contains(addr) {
        Some(*addr)
    } else {
        None
    }
}

fn record_winning_route(key: String, addr: SocketAddr) {
    if let Ok(mut map) = route_cache().lock() {
        if map.len() > 64 {
            map.retain(|_, (_, ts)| ts.elapsed() <= ROUTE_CACHE_TTL);
        }
        map.insert(key, (addr, Instant::now()));
    }
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeClearRouteCache(
    _env: JNIEnv,
    _cls: JClass,
) {
    if let Ok(mut map) = route_cache().lock() {
        map.clear();
    }
}

#[inline]
fn diag_log(_msg: impl AsRef<str>) {}

fn jstr(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s)
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn to_jstring(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(|v| v.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn codec_to_int(c: VideoCodec) -> i32 {
    match c {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::TileJpeg => 2,
        VideoCodec::Av1 => 3,
        VideoCodec::Lz4Bgra => 4,
    }
}

#[derive(Deserialize)]
struct LanBeacon {
    #[serde(default)]
    magic: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    room_tag: String,
    #[serde(default)]
    quic_port: u16,
}

#[derive(Serialize)]
struct DiscoveredPeer {
    id: String,
    code: String,
    name: String,
    lan_addr: String,
    ipv6_addr: String,
    quic_addr: String,
    virtual_ip: String,
    online: bool,
    source: String,
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeDiscoverLan(
    mut env: JNIEnv,
    _cls: JClass,
    room: JString,
    secret: JString,
    timeout_ms: jint,
) -> jstring {
    let room_s = jstr(&mut env, &room);
    let secret_s = jstr(&mut env, &secret);
    let expected_tag = if room_s.trim().is_empty() && secret_s.trim().is_empty() {
        String::new()
    } else {
        room_beacon_tag(
            if room_s.trim().is_empty() {
                "local"
            } else {
                room_s.trim()
            },
            secret_s.trim(),
        )
    };
    let listen_ms = (timeout_ms as u64).clamp(400, 4000);
    let mut found: HashMap<String, DiscoveredPeer> = HashMap::new();

    if let Ok(sock) = UdpSocket::bind(("0.0.0.0", LAN_DISCOVERY_PORT))
        .or_else(|_| UdpSocket::bind(("0.0.0.0", 0)))
    {
        let _ = sock.set_broadcast(true);
        let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));
        let deadline = Instant::now() + Duration::from_millis(listen_ms);
        let mut buf = [0u8; 2048];
        while Instant::now() < deadline {
            if let Ok((n, src)) = sock.recv_from(&mut buf) {
                if let Ok(b) = serde_json::from_slice::<LanBeacon>(&buf[..n]) {
                    if b.magic == "uulite-v3-lan"
                        && b.quic_port > 0
                        && (expected_tag.is_empty()
                            || b.room_tag.is_empty()
                            || b.room_tag == expected_tag)
                    {
                        let addr = format!("{}:{}", src.ip(), b.quic_port);
                        let key = if b.id.is_empty() { addr.clone() } else { b.id.clone() };
                        found.insert(
                            key.clone(),
                            DiscoveredPeer {
                                id: key,
                                code: b.code,
                                name: if b.name.is_empty() {
                                    src.ip().to_string()
                                } else {
                                    b.name
                                },
                                lan_addr: addr.clone(),
                                ipv6_addr: String::new(),
                                quic_addr: addr,
                                virtual_ip: String::new(),
                                online: true,
                                source: "LAN".into(),
                            },
                        );
                    }
                }
            }
        }
    }

    let mut list: Vec<DiscoveredPeer> = found.into_values().collect();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
    to_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeFetchPeers(
    mut env: JNIEnv,
    _cls: JClass,
    server_url: JString,
    room: JString,
    secret: JString,
    device_name: JString,
    device_id: JString,
    check_private: jni::sys::jboolean,
) -> jstring {
    let base = jstr(&mut env, &server_url)
        .trim()
        .trim_end_matches('/')
        .to_string();
    let room_s = jstr(&mut env, &room).trim().to_string();
    let secret_s = jstr(&mut env, &secret).trim().to_string();
    let name_s = jstr(&mut env, &device_name).trim().to_string();
    let dev_id = jstr(&mut env, &device_id).trim().to_string();

    if base.is_empty() {
        return to_jstring(&mut env, r#"{"ok":false,"error":"未配置中心服务器地址","peers":[]}"#);
    }
    let hwid = {
        let mut h = Sha256::new();
        h.update(format!("android|{}|{}", dev_id, name_s).as_bytes());
        hex::encode(&h.finalize()[..16])
    };
    let req = RegisterReq {
        room: if room_s.is_empty() { "local".into() } else { room_s },
        secret: secret_s,
        hwid,
        hostname: if name_s.is_empty() { "Android".into() } else { name_s },
        // Android app is controller-only (not a controllable host): still receives an EasyTier
        // virtual IP to reach PCs, but stays hidden from PCs' controllable device lists.
        local_quic_port: 0,
        lan_ip: String::new(),
        ipv6_addr: String::new(),
        controller_only: true,
    };

    let res = runtime().block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(6))
            .build()?;
        let resp = client.post(format!("{base}/api/register")).json(&req).send().await?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("服务器返回 HTTP {}", status.as_u16());
        }
        let mut body: RegisterResp = resp.json().await?;
        let key = if check_private != 0 && body.ok {
            uu_proto::routed::room_key(&req.room, &req.secret)
        } else {
            None
        };
        uu_proto::routed::verify_addresses(&mut body.peers, key).await;
        Ok::<RegisterResp, anyhow::Error>(body)
    });

    let out = match res {
        Ok(reg) if reg.ok => {
            let peers: Vec<DiscoveredPeer> = reg
                .peers
                .into_iter()
                .filter(|p| !p.quic_addr.ends_with(":0"))
                .map(|p: Peer| {
                    let quic_addr = if !p.quic_addr.is_empty() {
                        p.quic_addr
                    } else if let Some(port) = overlay_quic_port(&p.virtual_ip) {
                        format!("127.0.0.1:{port}")
                    } else {
                        String::new()
                    };
                    DiscoveredPeer {
                        id: p.id,
                        code: p.code,
                        name: p.name,
                        source: if p.lan_addr.is_empty() { "SERVER" } else { "LAN" }.into(),
                        lan_addr: p.lan_addr,
                        ipv6_addr: p.ipv6_addr,
                        quic_addr,
                        virtual_ip: p.virtual_ip,
                        online: p.online,

                    }
                })
                .collect();
            serde_json::json!({
                "ok": true,
                "peers": peers,
                "self_code": reg.self_device.code,
                "self_vip": reg.self_device.virtual_ip,
                "et_server": reg.et_server,
                "et_network": reg.et_network,
                "et_secret": reg.et_secret,
                "relay_addr": "",
                "allow_relay": false,
            })
            .to_string()
        }
        Ok(reg) => serde_json::json!({
            "ok": false,
            "error": if reg.error.is_empty() { "认证失败".into() } else { reg.error },
            "peers": []
        })
        .to_string(),
        Err(e) => serde_json::json!({
            "ok": false,
            "error": format!("连接服务器失败: {e}"),
            "peers": []
        })
        .to_string(),
    };
    to_jstring(&mut env, &out)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedShareConfig {
    ok: bool,
    server: String,
    room: String,
    secret: String,
    quic_port: u16,
    error: String,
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

fn parse_import_json_value(val: &serde_json::Value) -> ParsedShareConfig {
    let mut out = ParsedShareConfig {
        quic_port: 48200,
        ..Default::default()
    };
    let Some(obj) = val.as_object() else {
        out.error = "JSON 根节点不是对象".into();
        return out;
    };
    let get_str = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = obj.get(*k).and_then(|x| x.as_str()) {
                return Some(v.to_string());
            }
        }
        None
    };
    let mut matched = false;
    if let Some(s) = get_str(&["server", "UU_SERVER", "server_url", "url", "center"]) {
        out.server = normalize_server_url_for_import(&s);
        matched = true;
    }
    if let Some(r) = get_str(&["room", "UU_ROOM"]) {
        out.room = r.trim().to_string();
        matched = true;
    }
    if let Some(sec) = get_str(&["secret", "UU_SECRET", "room_secret", "key", "token"]) {
        out.secret = sec.trim().to_string();
        matched = true;
    }
    if let Some(p) = ["quic_port", "UU_QUIC_PORT", "port"].iter().find_map(|k| {
        obj.get(*k).and_then(|v| {
            v.as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
        })
    }) {
        if p > 0 {
            out.quic_port = p;
            matched = true;
        }
    }
    out.ok = matched;
    if !matched {
        out.error = "JSON 中未包含 server / room / secret 字段".into();
    }
    out
}

fn extract_uulite_uri(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("uulite://")?;
    let tail = &text[idx..];
    let end = tail
        .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '>' || c == ')' || c == '】')
        .unwrap_or(tail.len());
    Some(&tail[..end])
}

fn parse_share_config_str(raw: &str) -> ParsedShareConfig {
    let clean = raw
        .trim_start_matches('\u{feff}')
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    let mut out = ParsedShareConfig {
        quic_port: 48200,
        ..Default::default()
    };
    if clean.is_empty() {
        out.error = "请输入配置内容".into();
        return out;
    }

    // 1. uulite:// URI (supports both PC base64url-JSON `uulite://<b64>` and query `uulite://config?...`)
    if let Some(uri) = extract_uulite_uri(clean) {
        let rest = &uri[9..];
        if let Some(qs) = rest
            .strip_prefix("config?")
            .or_else(|| rest.strip_prefix('?'))
        {
            let mut matched = false;
            for kv in qs.split('&') {
                if let Some((k, v)) = kv.split_once('=') {
                    let val = url_decode_simple(v);
                    match k {
                        "server" | "s" => {
                            out.server = normalize_server_url_for_import(&val);
                            matched = true;
                        }
                        "room" | "r" => {
                            out.room = val.trim().to_string();
                            matched = true;
                        }
                        "secret" | "k" => {
                            out.secret = val.trim().to_string();
                            matched = true;
                        }
                        "port" | "p" => {
                            if let Ok(p) = val.parse::<u16>() {
                                if p > 0 {
                                    out.quic_port = p;
                                    matched = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            out.ok = matched;
            return out;
        }
        let payload = rest.trim().trim_end_matches('/');
        match b64_decode_any(payload) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => match serde_json::from_str::<serde_json::Value>(text.trim()) {
                    Ok(val) => return parse_import_json_value(&val),
                    Err(e) => {
                        out.error = format!("分享码 JSON 解析失败: {e}");
                        return out;
                    }
                },
                Err(_) => {
                    out.error = "分享码解码后不是有效 UTF-8".into();
                    return out;
                }
            },
            Err(e) => {
                out.error = e;
                return out;
            }
        }
    }

    // 2. Standard JSON (`config.json` or exported JSON)
    if clean.starts_with('{') {
        return match serde_json::from_str::<serde_json::Value>(clean) {
            Ok(val) => parse_import_json_value(&val),
            Err(e) => {
                out.error = format!("JSON 解析失败: {e}");
                out
            }
        };
    }

    // 3. `.env` / KEY=VALUE lines
    let mut matched_kv = false;
    for line in clean.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'').trim();
            match k.trim().to_ascii_uppercase().as_str() {
                "UU_SERVER" | "SERVER" | "SERVER_URL" | "CENTER" | "URL" => {
                    out.server = normalize_server_url_for_import(val);
                    matched_kv = true;
                }
                "UU_ROOM" | "ROOM" => {
                    out.room = val.to_string();
                    matched_kv = true;
                }
                "UU_SECRET" | "SECRET" | "ROOM_SECRET" => {
                    out.secret = val.to_string();
                    matched_kv = true;
                }
                "UU_QUIC_PORT" | "QUIC_PORT" => {
                    if let Ok(p) = val.parse::<u16>() {
                        if p > 0 {
                            out.quic_port = p;
                            matched_kv = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if matched_kv {
        out.ok = true;
        return out;
    }

    // 4. Bare server URL or host:port
    if !clean.contains('\n')
        && !clean.contains(' ')
        && (clean.starts_with("http://") || clean.starts_with("https://") || clean.contains(':'))
    {
        out.server = normalize_server_url_for_import(clean);
        out.ok = !out.server.is_empty();
        return out;
    }

    out.error = "无法识别该配置，请粘贴 PC 端导出的 uulite:// 分享码、config.json 或 KEY=VALUE".into();
    out
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeParseShareUri(
    mut env: JNIEnv,
    _cls: JClass,
    raw: JString,
) -> jstring {
    let text = jstr(&mut env, &raw);
    let parsed = parse_share_config_str(&text);
    let out = serde_json::json!({
        "ok": parsed.ok,
        "server": parsed.server,
        "room": parsed.room,
        "secret": parsed.secret,
        "quic_port": parsed.quic_port,
        "error": parsed.error,
    })
    .to_string();
    to_jstring(&mut env, &out)
}

fn url_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn call_status(vm: &JavaVM, cb: &GlobalRef, state: &str, detail: &str) {
    if let Ok(mut env) = vm.attach_current_thread() {
        if let (Ok(s1), Ok(s2)) = (env.new_string(state), env.new_string(detail)) {
            let _ = env.call_method(
                cb.as_obj(),
                "onStatus",
                "(Ljava/lang/String;Ljava/lang/String;)V",
                &[JValue::Object(&s1), JValue::Object(&s2)],
            );
            let _ = env.exception_clear();
        }
    }
}

fn call_welcome(
    vm: &JavaVM,
    cb: &GlobalRef,
    host_name: &str,
    w: u32,
    h: u32,
    fps: u32,
    codec: VideoCodec,
    link_mode: &str,
) {
    if let Ok(mut env) = vm.attach_current_thread() {
        if let (Ok(hn), Ok(lm)) = (env.new_string(host_name), env.new_string(link_mode)) {
            let _ = env.call_method(
                cb.as_obj(),
                "onWelcome",
                "(Ljava/lang/String;IIIILjava/lang/String;)V",
                &[
                    JValue::Object(&hn),
                    JValue::Int(w as i32),
                    JValue::Int(h as i32),
                    JValue::Int(fps as i32),
                    JValue::Int(codec_to_int(codec)),
                    JValue::Object(&lm),
                ],
            );
            let _ = env.exception_clear();
        }
    }
}

fn call_displays(vm: &JavaVM, cb: &GlobalRef, json: &str, active: u32) {
    if let Ok(mut env) = vm.attach_current_thread() {
        if let Ok(js) = env.new_string(json) {
            let _ = env.call_method(
                cb.as_obj(),
                "onDisplayList",
                "(Ljava/lang/String;I)V",
                &[JValue::Object(&js), JValue::Int(active as i32)],
            );
            let _ = env.exception_clear();
        }
    }
}

fn call_control_mode(vm: &JavaVM, cb: &GlobalRef, controlling: bool, holder: &str) {
    if let Ok(mut env) = vm.attach_current_thread() {
        if let Ok(hs) = env.new_string(holder) {
            let _ = env.call_method(
                cb.as_obj(),
                "onControlModeResult",
                "(ZLjava/lang/String;)V",
                &[JValue::Bool(if controlling { 1 } else { 0 }), JValue::Object(&hs)],
            );
            let _ = env.exception_clear();
        }
    }
}

fn call_stats(vm: &JavaVM, cb: &GlobalRef, rtt_ms: i32, fps: i32, kbps: i32) {
    if let Ok(mut env) = vm.attach_current_thread() {
        let _ = env.call_method(
            cb.as_obj(),
            "onStats",
            "(III)V",
            &[JValue::Int(rtt_ms), JValue::Int(fps), JValue::Int(kbps)],
        );
        let _ = env.exception_clear();
    }
}

fn call_clipboard(vm: &JavaVM, cb: &GlobalRef, text: &str) {
    if let Ok(mut env) = vm.attach_current_thread() {
        if let Ok(s) = env.new_string(text) {
            let _ = env.call_method(
                cb.as_obj(),
                "onClipboardText",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&s)],
            );
            let _ = env.exception_clear();
        }
    }
}

fn call_privacy(vm: &JavaVM, cb: &GlobalRef, enabled: bool, error: &str) {
    if let Ok(mut env) = vm.attach_current_thread() {
        if let Ok(es) = env.new_string(error) {
            let _ = env.call_method(
                cb.as_obj(),
                "onPrivacyState",
                "(ZLjava/lang/String;)V",
                &[JValue::Bool(if enabled { 1 } else { 0 }), JValue::Object(&es)],
            );
            let _ = env.exception_clear();
        }
    }
}

/// Executes a fast 1-RTT bidirectional IPv6 UDP hole-punch via EasyTier fallback (tight 420ms cap)
/// so both endpoints' routers/carrier firewalls admit direct native IPv6 QUIC packets.
/// Returns `Ok(true)` if host confirmed punch, `Ok(false)` if punch failed/timed out.
async fn send_ipv6_hole_punch_req(
    endpoint: &quinn::Endpoint,
    client_punch_sock: &std::net::UdpSocket,
    local_port: u16,
    target_v6: std::net::SocketAddrV6,
    fallback: SocketAddr,
    room_secret: &str,
) -> bool {
    let Some(my_v6) = uu_net::detect_outbound_global_ipv6(target_v6) else {
        return false;
    };
    let my_public_ep = std::net::SocketAddrV6::new(my_v6, local_port, 0, 0);
    let _ = client_punch_sock.send_to(b"UUPUNCH!", target_v6);

    let dial_fb = uu_net::normalize_connect_addr(endpoint, fallback);
    let punch_res = tokio::time::timeout(Duration::from_millis(420), async {
        let conn = endpoint.connect(dial_fb, "uulite-v3.local")?.await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(
            &mut send,
            &ControlMsg::PunchReq {
                room_token: room_secret.to_string(),
                peer_addr: SocketAddr::V6(my_public_ep).to_string(),
            },
        )
        .await?;
        let resp: ControlMsg = read_frame(&mut recv).await?;
        conn.close(0u32.into(), b"punch_done");
        Ok::<bool, anyhow::Error>(matches!(resp, ControlMsg::PunchResp { ok: true }))
    })
    .await;

    if matches!(punch_res, Ok(Ok(true))) {
        let _ = client_punch_sock.send_to(b"UUPUNCH!", target_v6);
        true
    } else {
        false
    }
}

async fn dial_first_reachable(
    primary_s: &str,
    fallback_s: &str,
    timeout_ms: u64,
) -> Result<(quinn::Endpoint, quinn::Connection, SocketAddr)> {
    dial_first_reachable_with_punch(primary_s, fallback_s, "", timeout_ms).await
}

fn is_lan_v4(addr: SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let o = ip.octets();
            o[0] == 10
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
        }
        _ => false,
    }
}

async fn dial_first_reachable_with_punch(
    primary_s: &str,
    fallback_s: &str,
    room_secret: &str,
    timeout_ms: u64,
) -> Result<(quinn::Endpoint, quinn::Connection, SocketAddr)> {
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for raw in primary_s.split(',').chain(fallback_s.split(',')) {
        if let Ok(a) = raw.trim().parse::<SocketAddr>() {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
    }
    if addrs.is_empty() {
        anyhow::bail!("无可用连接地址（请确认 EasyTier 已启动或电脑处于同局域网）");
    }
    let cache_key = route_cache_key(&addrs);
    let (endpoint, local_ep_addr, punch_sock) = uu_net::create_quic_endpoint_with_punch(0)?;
    let t_dial0 = Instant::now();

    // Immediately prune unreachable global IPv6 (<1ms local routing check) whenever another route exists.
    let v6_cand = addrs.iter().copied().find_map(|a| match a {
        SocketAddr::V6(v6) if uu_net::is_global_unicast_ipv6(*v6.ip()) => Some(v6),
        _ => None,
    });
    let mut has_local_v6 = false;
    if let Some(v6) = v6_cand {
        if uu_net::detect_outbound_global_ipv6(v6).is_some() {
            has_local_v6 = true;
        } else if addrs.len() > 1 {
            addrs.retain(|a| *a != SocketAddr::V6(v6));
        }
    }

    if addrs.len() == 1 {
        let target = addrs[0];
        let dial = uu_net::normalize_connect_addr(&endpoint, target);
        let conn = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            endpoint.connect(dial, "uulite-v3.local")?,
        )
        .await
        .map_err(|_| {
            diag_log(format!("DIAL timeout target={target} ({}ms)", t_dial0.elapsed().as_millis()));
            anyhow::anyhow!("连接失败（{target}: 超时）")
        })??;
        record_winning_route(cache_key, target);
        diag_log(format!("DIAL win target={target} in {}ms", t_dial0.elapsed().as_millis()));
        return Ok((endpoint, conn, target));
    }

    let cached_win = lookup_cached_route(&cache_key, &addrs);
    let fb_cand = addrs.iter().copied().find(|a| a.ip().is_loopback());
    // Run parallel punch ONLY when global IPv6 + EasyTier both exist AND the route cache hasn't
    // already proven EasyTier loopback wins on this network (avoids repeating dead IPv6 delays!).
    let do_parallel_v6_punch = has_local_v6
        && v6_cand.is_some()
        && fb_cand.is_some()
        && !room_secret.is_empty()
        && !matches!(cached_win, Some(w) if w.ip().is_loopback());

    let per_attempt_ms = timeout_ms.max(4200);
    let (tx, mut rx) =
        mpsc::channel::<std::result::Result<(quinn::Connection, SocketAddr), String>>(addrs.len() + 2);
    let mut handles = Vec::with_capacity(addrs.len() + 2);

    if do_parallel_v6_punch {
        let v6 = v6_cand.unwrap();
        let fb = fb_cand.unwrap();
        // 1. Fire initial UDP punch & dial ALL non-loopback candidates (LAN + direct IPv6) at t=0ms!
        let _ = punch_sock.send_to(b"UUPUNCH!", v6);
        for target in addrs.iter().copied().filter(|a| !a.ip().is_loopback()) {
            let ep = endpoint.clone();
            let tx = tx.clone();
            handles.push(tokio::spawn(async move {
                let dial = uu_net::normalize_connect_addr(&ep, target);
                let res = match ep.connect(dial, "uulite-v3.local") {
                    Ok(connecting) => {
                        match tokio::time::timeout(Duration::from_millis(per_attempt_ms), connecting).await {
                            Ok(Ok(conn)) => Ok((conn, target)),
                            Ok(Err(e)) => Err(format!("{target}: {e}")),
                            Err(_) => Err(format!("{target}: 超时")),
                        }
                    }
                    Err(e) => Err(format!("{target}: {e}")),
                };
                let _ = tx.send(res).await;
            }));
        }

        // 2. Concurrently at t=0ms: punch host IPv6 via EasyTier, kick off a post-punch v6 dial,
        //    and after a tight 260ms grace window start dialing EasyTier loopback so fallback wins
        //    in ~400-500ms total instead of waiting 2000ms+!
        let ep_p = endpoint.clone();
        let tx_p = tx.clone();
        let secret_p = room_secret.to_string();
        let local_port = local_ep_addr.port();
        handles.push(tokio::spawn(async move {
            let punched = send_ipv6_hole_punch_req(
                &ep_p,
                &punch_sock,
                local_port,
                v6,
                fb,
                &secret_p,
            )
            .await;
            let mut v6_retry_handle = None;
            if punched {
                let ep_v6 = ep_p.clone();
                let tx_v6 = tx_p.clone();
                let v6_target = SocketAddr::V6(v6);
                v6_retry_handle = Some(tokio::spawn(async move {
                    let dial = uu_net::normalize_connect_addr(&ep_v6, v6_target);
                    if let Ok(connecting) = ep_v6.connect(dial, "uulite-v3.local") {
                        if let Ok(Ok(conn)) =
                            tokio::time::timeout(Duration::from_millis(per_attempt_ms), connecting)
                                .await
                        {
                            let _ = tx_v6.send(Ok((conn, v6_target))).await;
                        }
                    }
                }));
                tokio::time::sleep(Duration::from_millis(260)).await;
            }
            let dial = uu_net::normalize_connect_addr(&ep_p, fb);
            let res = match ep_p.connect(dial, "uulite-v3.local") {
                Ok(connecting) => {
                    match tokio::time::timeout(Duration::from_millis(per_attempt_ms), connecting).await {
                        Ok(Ok(conn)) => Ok((conn, fb)),
                        Ok(Err(e)) => Err(format!("{fb}: {e}")),
                        Err(_) => Err(format!("{fb}: 超时")),
                    }
                }
                Err(e) => Err(format!("{fb}: {e}")),
            };
            if let Some(h) = v6_retry_handle {
                h.abort();
            }
            let _ = tx_p.send(res).await;
        }));
    } else {
        // Fast concurrent Happy-Eyeballs race:
        // - Cached route winner, LAN candidates, and primary start IMMEDIATELY at t=0ms!
        // - Secondary fallbacks start after only 120ms (never blocked 450-1100ms behind a dead LAN IP!).
        for (idx, target) in addrs.iter().copied().enumerate() {
            let ep = endpoint.clone();
            let tx = tx.clone();
            let is_fast = cached_win == Some(target) || is_lan_v4(target) || idx == 0;
            let stagger_ms = if is_fast { 0 } else { 120 };
            handles.push(tokio::spawn(async move {
                if stagger_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
                }
                let dial = uu_net::normalize_connect_addr(&ep, target);
                let res = match ep.connect(dial, "uulite-v3.local") {
                    Ok(connecting) => {
                        match tokio::time::timeout(Duration::from_millis(per_attempt_ms), connecting)
                            .await
                        {
                            Ok(Ok(conn)) => Ok((conn, target)),
                            Ok(Err(e)) => Err(format!("{target}: {e}")),
                            Err(_) => Err(format!("{target}: 超时")),
                        }
                    }
                    Err(e) => Err(format!("{target}: {e}")),
                };
                let _ = tx.send(res).await;
            }));
        }
    }
    drop(tx);

    let mut last_err = String::new();
    while let Some(item) = rx.recv().await {
        match item {
            Ok((conn, target)) => {
                record_winning_route(cache_key, target);
                diag_log(format!("DIAL race win target={target} in {}ms", t_dial0.elapsed().as_millis()));
                for h in handles {
                    h.abort();
                }
                return Ok((endpoint, conn, target));
            }
            Err(e) => {
                diag_log(format!("DIAL candidate fail: {e}"));
                last_err = e;
            }
        }
    }
    anyhow::bail!("连接失败（{last_err}）")
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeFetchWallpaper(
    mut env: JNIEnv,
    _cls: JClass,
    primary_addr: JString,
    fallback_addr: JString,
    room_secret: JString,
) -> jbyteArray {
    let primary_s = jstr(&mut env, &primary_addr);
    let fallback_s = jstr(&mut env, &fallback_addr);
    let secret_s = jstr(&mut env, &room_secret);

    let jpeg_opt: Option<Vec<u8>> = runtime().block_on(async move {
        let (_ep, conn, _) = dial_first_reachable(&primary_s, &fallback_s, 4500).await.ok()?;
        let (mut send, mut recv) =
            tokio::time::timeout(Duration::from_millis(2000), conn.open_bi())
                .await
                .ok()?
                .ok()?;
        write_frame(&mut send, &ControlMsg::WallpaperReq { room_token: secret_s })
            .await
            .ok()?;
        let resp: ControlMsg =
            tokio::time::timeout(Duration::from_millis(6000), read_frame(&mut recv))
                .await
                .ok()?
                .ok()?;
        conn.close(0u32.into(), b"done");
        match resp {
            ControlMsg::WallpaperResp { jpeg }
                if jpeg.len() >= 4 && jpeg[0] == 0xFF && jpeg[1] == 0xD8 =>
            {
                Some(jpeg)
            }
            _ => None,
        }
    });

    match jpeg_opt {
        Some(bytes) => env
            .byte_array_from_slice(&bytes)
            .map(|a| a.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeFetchHostInfo(
    mut env: JNIEnv,
    _cls: JClass,
    primary_addr: JString,
    fallback_addr: JString,
    room_secret: JString,
) -> jstring {
    let primary_s = jstr(&mut env, &primary_addr);
    let fallback_s = jstr(&mut env, &fallback_addr);
    let secret_s = jstr(&mut env, &room_secret);

    let res: Result<(HostInfo, uu_proto::HostHardwareExtra, u64, String)> = runtime().block_on(async move {
        let (_ep, conn, active) = dial_first_reachable(&primary_s, &fallback_s, 2800).await?;
        let (mut send, mut recv) =
            tokio::time::timeout(Duration::from_millis(1500), conn.open_bi()).await??;
        let t0 = Instant::now();
        write_frame(&mut send, &ControlMsg::HostInfoReq { room_token: secret_s }).await?;
        let resp: ControlMsg =
            tokio::time::timeout(Duration::from_millis(2500), read_frame(&mut recv)).await??;
        let rtt_ms = t0.elapsed().as_millis() as u64;
        // Newer hosts append an optional hardware frame. Measure RTT before waiting for it.
        let extra = match tokio::time::timeout(
            Duration::from_millis(350), read_frame::<_, ControlMsg>(&mut recv),
        ).await {
            Ok(Ok(ControlMsg::HostHardwareExtra(extra))) => extra,
            _ => uu_proto::HostHardwareExtra::default(),
        };
        conn.close(0u32.into(), b"done");
        match resp {
            ControlMsg::HostInfoResp(info) => {
                let link = uu_proto::classify_link_addr(&active).to_string();
                Ok((info, extra, rtt_ms, link))
            }
            _ => anyhow::bail!("主机未返回硬件信息"),
        }
    });

    let json = match res {
        Ok((info, extra, rtt_ms, link)) => serde_json::json!({
            "ok": true,
            "rtt_ms": rtt_ms,
            "link": link,
            "info": info,
            "hardware": extra,
        })
        .to_string(),
        Err(e) => serde_json::json!({
            "ok": false,
            "error": e.to_string(),
        })
        .to_string(),
    };
    to_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeRunHostAction(
    mut env: JNIEnv,
    _cls: JClass,
    primary_addr: JString,
    fallback_addr: JString,
    room_secret: JString,
    client_name: JString,
    client_id: JString,
    action: JString,
) -> jstring {
    let primary_s = jstr(&mut env, &primary_addr);
    let fallback_s = jstr(&mut env, &fallback_addr);
    let secret_s = jstr(&mut env, &room_secret);
    let cname = jstr(&mut env, &client_name);
    let cid = jstr(&mut env, &client_id);
    let act = jstr(&mut env, &action);

    let res: Result<()> = runtime().block_on(async move {
        let (_ep, conn, _) = dial_first_reachable(&primary_s, &fallback_s, 3000).await?;
        let (mut send, mut recv) =
            tokio::time::timeout(Duration::from_millis(1500), conn.open_bi()).await??;
        write_frame(
            &mut send,
            &ControlMsg::Hello {
                room_token: secret_s,
                client_id: if cid.is_empty() { "android-action".into() } else { cid },
                client_name: if cname.is_empty() { "Android".into() } else { cname },
                view_only: false,
                takeover: false,
                want_width: 0,
                want_height: 0,
                want_fps: 30,
                want_kbps: 4000,
                prefer_codec: VideoCodec::H264,
            },
        )
        .await?;
        let welcome: ControlMsg =
            tokio::time::timeout(Duration::from_millis(2500), read_frame(&mut recv)).await??;
        match welcome {
            ControlMsg::Welcome { .. } => {
                write_frame(&mut send, &ControlMsg::HostAction { action: act }).await?;
                tokio::time::sleep(Duration::from_millis(180)).await;
                conn.close(0u32.into(), b"action_done");
                Ok(())
            }
            ControlMsg::Reject { reason } => {
                conn.close(0u32.into(), b"rejected");
                anyhow::bail!("{reason}")
            }
            _ => anyhow::bail!("握手失败"),
        }
    });

    let json = match res {
        Ok(()) => r#"{"ok":true}"#.to_string(),
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
    };
    to_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendWol(
    mut env: JNIEnv,
    _cls: JClass,
    mac_addr: JString,
) -> jboolean {
    let mac_s = jstr(&mut env, &mac_addr);
    let parts: Vec<u8> = mac_s
        .split(|c| c == ':' || c == '-' || c == '.')
        .filter_map(|p| u8::from_str_radix(p.trim(), 16).ok())
        .collect();
    if parts.len() != 6 {
        return 0;
    }
    let mut pkt = [0u8; 102];
    for b in &mut pkt[0..6] {
        *b = 0xFF;
    }
    for i in 0..16 {
        pkt[6 + i * 6..12 + i * 6].copy_from_slice(&parts);
    }
    let ok = UdpSocket::bind("0.0.0.0:0")
        .and_then(|sock| {
            sock.set_broadcast(true)?;
            sock.send_to(&pkt, "255.255.255.255:9")?;
            let _ = sock.send_to(&pkt, "255.255.255.255:7");
            Ok(())
        })
        .is_ok();
    if ok { 1 } else { 0 }
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeConnect(
    mut env: JNIEnv,
    _cls: JClass,
    primary_addr: JString,
    fallback_addr: JString,
    room_secret: JString,
    client_name: JString,
    client_id: JString,
    view_only: jboolean,
    fps: jint,
    kbps: jint,
    prefer_hevc: jboolean,
    callback: JObject,
) -> jlong {
    let primary_s = jstr(&mut env, &primary_addr).trim().to_string();
    let fallback_s = jstr(&mut env, &fallback_addr).trim().to_string();
    let secret_s = jstr(&mut env, &room_secret);
    let cname = jstr(&mut env, &client_name);
    let cid = jstr(&mut env, &client_id);
    let want_vo = view_only != 0;
    let want_fps = (fps as u32).clamp(15, 144);
    let want_kbps = (kbps as u32).clamp(2_000, 40_000);
    let want_codec = if prefer_hevc != 0 {
        VideoCodec::Hevc
    } else {
        VideoCodec::H264
    };

    let Ok(vm) = env.get_java_vm() else {
        return 0;
    };
    let Ok(cb_ref) = env.new_global_ref(callback) else {
        return 0;
    };

    let sid = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let conn_slot: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));

    if let Ok(mut map) = sessions().lock() {
        map.insert(
            sid,
            SessionHandle {
                ctrl_tx: ctrl_tx.clone(),
                conn: conn_slot.clone(),
                stop: stop.clone(),
            },
        );
    }

    let vm = Arc::new(vm);
    let cb = Arc::new(cb_ref);

    runtime().spawn(async move {
        let (res, was_rejected) = run_android_session(
            primary_s,
            fallback_s,
            secret_s,
            cname,
            cid,
            want_vo,
            want_fps,
            want_kbps,
            want_codec,
            conn_slot.clone(),
            stop.clone(),
            &mut ctrl_rx,
            &mut ack_rx,
            ctrl_tx,
            ack_tx,
            vm.clone(),
            cb.clone(),
        )
        .await;

        if let Ok(mut g) = conn_slot.lock() {
            if let Some(c) = g.take() {
                c.close(0u32.into(), b"done");
            }
        }
        if let Ok(mut map) = sessions().lock() {
            map.remove(&sid);
        }
        if was_rejected {
            // REJECTED callback was already delivered (e.g. HOST_DISCONNECTED / CONTROLLER_BUSY);
            // do NOT emit ERROR so ViewerActivity does not auto-reconnect.
        } else if stop.load(Ordering::Acquire) {
            call_status(&vm, &cb, "CLOSED", "会话已断开");
        } else {
            match res {
                Ok(()) => call_status(&vm, &cb, "CLOSED", "会话已断开"),
                Err(e) => call_status(&vm, &cb, "ERROR", &e.to_string()),
            }
        }
    });

    sid as jlong
}

#[allow(clippy::too_many_arguments)]
async fn run_android_session(
    primary_s: String,
    fallback_s: String,
    room_secret: String,
    client_name: String,
    client_id: String,
    view_only: bool,
    want_fps: u32,
    want_kbps: u32,
    prefer_codec: VideoCodec,
    conn_slot: Arc<Mutex<Option<quinn::Connection>>>,
    stop: Arc<AtomicBool>,
    ctrl_rx: &mut mpsc::UnboundedReceiver<ControlMsg>,
    ack_rx: &mut mpsc::UnboundedReceiver<ControlMsg>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    ack_tx: mpsc::UnboundedSender<ControlMsg>,
    vm: Arc<JavaVM>,
    cb: Arc<GlobalRef>,
) -> (Result<()>, bool) {
    let rejected_flag = Arc::new(AtomicBool::new(false));
    let res = run_android_session_inner(
        primary_s,
        fallback_s,
        room_secret,
        client_name,
        client_id,
        view_only,
        want_fps,
        want_kbps,
        prefer_codec,
        conn_slot,
        stop,
        rejected_flag.clone(),
        ctrl_rx,
        ack_rx,
        ctrl_tx,
        ack_tx,
        vm,
        cb,
    )
    .await;
    (res, rejected_flag.load(Ordering::Acquire))
}

#[allow(clippy::too_many_arguments)]
async fn run_android_session_inner(
    primary_s: String,
    fallback_s: String,
    room_secret: String,
    client_name: String,
    client_id: String,
    view_only: bool,
    want_fps: u32,
    want_kbps: u32,
    prefer_codec: VideoCodec,
    conn_slot: Arc<Mutex<Option<quinn::Connection>>>,
    stop: Arc<AtomicBool>,
    rejected_flag: Arc<AtomicBool>,
    ctrl_rx: &mut mpsc::UnboundedReceiver<ControlMsg>,
    ack_rx: &mut mpsc::UnboundedReceiver<ControlMsg>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    ack_tx: mpsc::UnboundedSender<ControlMsg>,
    vm: Arc<JavaVM>,
    cb: Arc<GlobalRef>,
) -> Result<()> {
    diag_log(format!(
        "SESSION start primary='{}' fallback='{}' vo={} fps={} kbps={} prefer={:?}",
        primary_s, fallback_s, view_only, want_fps, want_kbps, prefer_codec
    ));
    call_status(&vm, &cb, "CONNECTING", "正在建立加密 QUIC 通道...");
    let (_endpoint, conn, active_target) =
        dial_first_reachable_with_punch(&primary_s, &fallback_s, &room_secret, 7500).await?;

    if let Ok(mut g) = conn_slot.lock() {
        *g = Some(conn.clone());
    }

    let (mut send, mut recv) = conn.open_bi().await?;
    let _ = send.set_priority(10);
    write_frame(
        &mut send,
        &ControlMsg::Hello {
            room_token: room_secret,
            client_id: if client_id.is_empty() {
                "android-uulite".into()
            } else {
                client_id
            },
            client_name: if client_name.is_empty() {
                "Android 手机".into()
            } else {
                client_name
            },
            view_only,
            takeover: false,
            want_width: 0,
            want_height: 0,
            want_fps,
            want_kbps,
            prefer_codec,
        },
    )
    .await?;

    let welcome: ControlMsg = read_frame(&mut recv).await?;
    match welcome {
        ControlMsg::Welcome {
            host_name,
            width,
            height,
            fps,
            codec,
            ..
        } => {
            let link = uu_proto::classify_link_addr(&active_target);
            diag_log(format!(
                "WELCOME host='{}' {}x{}@{} codec={:?} link='{}' target={} remote={}",
                host_name,
                width,
                height,
                fps,
                codec,
                link,
                active_target,
                conn.remote_address()
            ));
            call_welcome(&vm, &cb, &host_name, width, height, fps, codec, link);
        }
        ControlMsg::Reject { reason } => {
            diag_log(format!("HANDSHAKE REJECT: {reason}"));
            rejected_flag.store(true, Ordering::Release);
            conn.close(0u32.into(), b"rejected");
            call_status(&vm, &cb, "REJECTED", &reason);
            return Ok(());
        }
        _ => anyhow::bail!("意外的握手响应"),
    }

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    // Priority control + FrameAck writer
    let mut w_stop = stop_rx.clone();
    let stop_w_flag = stop.clone();
    let writer = tokio::spawn(async move {
        // Move ownership safely via channel forwarding inside loop
        // (handled below in select loop with ctrl_rx / ack_rx)
        let _ = (&mut w_stop, stop_w_flag);
    });
    drop(writer);

    // Advertise RS-FEC video datagram capability (`UFEC`) 4 times over 650ms so even under
    // 20% cross-ISP / 5G loss the host enables adaptive RS-FEC (ignored safely by older hosts).
    {
        let conn_cap = conn.clone();
        let mut cap_stop = stop_rx.clone();
        tokio::spawn(async move {
            for &delay_ms in &[0u64, 150, 200, 300] {
                if delay_ms > 0 {
                    tokio::select! {
                        _ = cap_stop.changed() => { if *cap_stop.borrow() { return; } }
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
                let _ = conn_cap.send_datagram(uu_proto::fec::FEC_CAP_PROBE.to_vec().into());
            }
        });
    }

    // Datagram receiver: routes `UF` RS-FEC video shards to video loop & `UA` IMA-ADPCM to AudioTrack.
    let (fec_dg_tx, mut fec_dg_rx) = mpsc::channel(512);
    let conn_dg = conn.clone();
    let vm_aud = vm.clone();
    let cb_aud = cb.clone();
    let mut aud_stop = stop_rx.clone();
    tokio::spawn(async move {
        let mut last_audio_seq: Option<u32> = None;
        loop {
            tokio::select! {
                _ = aud_stop.changed() => { if *aud_stop.borrow() { break; } }
                dg = conn_dg.read_datagram() => {
                    let Ok(bytes) = dg else { break; };
                    if bytes.len() > uu_proto::fec::FEC_HEADER_LEN
                        && bytes[0..2] == uu_proto::fec::FEC_MAGIC
                    {
                        if let Err(mpsc::error::TrySendError::Closed(_)) = fec_dg_tx.try_send(bytes) {
                            break;
                        }
                        continue;
                    }
                    if bytes.len() >= 14 && bytes[0..2] == AUDIO_MAGIC {
                        let seq = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
                        if let Some(prev) = last_audio_seq {
                            let delta = seq.wrapping_sub(prev) as i32;
                            if delta <= 0 && delta > -10_000 {
                                continue;
                            }
                        }
                        last_audio_seq = Some(seq);
                    }
                    if let Some((sr, pcm)) = decode_adpcm_packet(&bytes) {
                        if let Ok(mut env) = vm_aud.attach_current_thread() {
                            if let Ok(arr) = env.new_short_array(pcm.len() as i32) {
                                if env.set_short_array_region(&arr, 0, &pcm).is_ok() {
                                    let _ = env.call_method(
                                        cb_aud.as_obj(),
                                        "onAudioPcm",
                                        "(I[S)V",
                                        &[JValue::Int(sr as i32), JValue::Object(&arr)],
                                    );
                                    let _ = env.exception_clear();
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    // Periodic Ping probe + stats + cross-region stall watchdog
    let rtt_ms = Arc::new(AtomicU64::new(0));
    let frames_win = Arc::new(AtomicU64::new(0));
    let bytes_win = Arc::new(AtomicU64::new(0));
    let init_ms = now_us() / 1000;
    let last_rx_ms = Arc::new(AtomicU64::new(init_ms));
    let last_video_ms = Arc::new(AtomicU64::new(init_ms));
    let stalled_flag = Arc::new(AtomicBool::new(false));
    {
        let p_tx = ctrl_tx.clone();
        let rtt_s = rtt_ms.clone();
        let fw = frames_win.clone();
        let bw = bytes_win.clone();
        let lrx = last_rx_ms.clone();
        let lvid = last_video_ms.clone();
        let st_flag = stalled_flag.clone();
        let conn_wd = conn.clone();
        let vm_s = vm.clone();
        let cb_s = cb.clone();
        let mut p_stop = stop_rx.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(1));
            let mut idr_probe_sent_ms: u64 = 0;
            let mut idr_retried = false;
            let mut prev_lost: u64 = 0;
            let mut prev_rx_dg: u64 = 0;
            let mut prev_tx_dg: u64 = 0;
            loop {
                tokio::select! {
                    _ = p_stop.changed() => { if *p_stop.borrow() { break; } }
                    _ = iv.tick() => {
                        let now_ms = now_us() / 1000;
                        let _ = p_tx.send(ControlMsg::Ping { ts_us: now_us() });
                        let fps = fw.swap(0, Ordering::Relaxed) as i32;
                        let kbps = ((bw.swap(0, Ordering::Relaxed) * 8) / 1000) as i32;
                        let rtt = rtt_s.load(Ordering::Relaxed) as i32;
                        call_stats(&vm_s, &cb_s, rtt, fps, kbps);

                        let rx_age = now_ms.saturating_sub(lrx.load(Ordering::Relaxed));
                        let vid_age = now_ms.saturating_sub(lvid.load(Ordering::Relaxed));
                        let qs = conn_wd.stats();
                        let lost_d = qs.path.lost_packets.saturating_sub(prev_lost);
                        let rxdg_d = qs.udp_rx.datagrams.saturating_sub(prev_rx_dg);
                        let txdg_d = qs.udp_tx.datagrams.saturating_sub(prev_tx_dg);
                        prev_lost = qs.path.lost_packets;
                        prev_rx_dg = qs.udp_rx.datagrams;
                        prev_tx_dg = qs.udp_tx.datagrams;
                        diag_log(format!(
                            "STAT rtt={}ms qrtt={}ms fps={} kbps={} rx_age={}ms vid_age={}ms cwnd={}KB lost=+{}({}) rx_dg=+{} tx_dg=+{} strm={} dg={}",
                            rtt,
                            qs.path.rtt.as_millis(),
                            fps,
                            kbps,
                            rx_age,
                            vid_age,
                            qs.path.cwnd / 1024,
                            lost_d,
                            qs.path.lost_packets,
                            rxdg_d,
                            txdg_d,
                            qs.frame_rx.stream,
                            qs.frame_rx.datagram
                        ));
                        if rx_age >= 12_000 {
                            // Complete link blackhole (neither Pong nor video arrived for 12s).
                            diag_log(format!("WATCHDOG ABORT rx_age={}ms (complete link stall)", rx_age));
                            st_flag.store(true, Ordering::Release);
                            conn_wd.close(1u32.into(), b"stalled");
                            break;
                        }
                        // Active IDR-probe video-freeze detector:
                        // Cross-region ISP IPv6/UDP QoS often drops large video packets (1100B)
                        // while tiny 40B Ping/Pong packets still succeed. On a static desktop,
                        // an explicit RequestKeyframe produces a fresh IDR within ~200ms,
                        // whereas on a blackholed video stream ZERO frames arrive even after
                        // two explicit IDR probes -> 100% reliable freeze detection!
                        if vid_age >= 4_000 {
                            if idr_probe_sent_ms == 0 {
                                idr_probe_sent_ms = now_ms;
                                idr_retried = false;
                                diag_log(format!("WATCHDOG vid_age={}ms -> IDR probe #1", vid_age));
                                let _ = p_tx.send(ControlMsg::RequestKeyframe);
                            } else {
                                let probe_el = now_ms.saturating_sub(idr_probe_sent_ms);
                                if !idr_retried && probe_el >= 2_500 {
                                    idr_retried = true;
                                    diag_log(format!("WATCHDOG vid_age={}ms -> IDR probe #2", vid_age));
                                    let _ = p_tx.send(ControlMsg::RequestKeyframe);
                                } else if probe_el >= 5_500 {
                                    diag_log(format!("WATCHDOG ABORT vid_age={}ms after 2 IDR probes!", vid_age));
                                    st_flag.store(true, Ordering::Release);
                                    conn_wd.close(1u32.into(), b"video_stalled");
                                    break;
                                }
                            }
                        } else {
                            idr_probe_sent_ms = 0;
                            idr_retried = false;
                        }
                    }
                }
            }
        });
    }

    // Inbound control loop (DisplayList, Pong, ControlModeResult, mid-session Reject)
    {
        let vm_c = vm.clone();
        let cb_c = cb.clone();
        let rtt_c = rtt_ms.clone();
        let lrx_c = last_rx_ms.clone();
        let rej_c = rejected_flag.clone();
        let conn_c = conn.clone();
        let mut c_stop = stop_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = c_stop.changed() => { if *c_stop.borrow() { break; } }
                    msg = read_frame::<_, ControlMsg>(&mut recv) => {
                        let Ok(m) = msg else { break; };
                        lrx_c.store(now_us() / 1000, Ordering::Relaxed);
                        match m {
                            ControlMsg::DisplayList { displays, active_index } => {
                                if let Ok(js) = serde_json::to_string(&displays) {
                                    call_displays(&vm_c, &cb_c, &js, active_index);
                                }
                            }
                            ControlMsg::Pong { ts_us } => {
                                let d = now_us().saturating_sub(ts_us) / 1000;
                                rtt_c.store(d, Ordering::Relaxed);
                            }
                            ControlMsg::ControlModeResult { controlling, holder } => {
                                call_control_mode(&vm_c, &cb_c, controlling, &holder.unwrap_or_default());
                            }
                            ControlMsg::ClipboardText { text } => {
                                call_clipboard(&vm_c, &cb_c, &text);
                            }
                            ControlMsg::PrivacyScreenState { enabled, error } => {
                                call_privacy(&vm_c, &cb_c, enabled, &error.unwrap_or_default());
                            }
                            ControlMsg::Reject { reason } => {
                                rej_c.store(true, Ordering::Release);
                                call_status(&vm_c, &cb_c, "REJECTED", &reason);
                                conn_c.close(0u32.into(), b"host_rejected");
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
    }

    // Accept video unidirectional stream and run video reader concurrently with control writer.
    let mut video_rx = tokio::time::timeout(Duration::from_secs(12), conn.accept_uni())
        .await
        .map_err(|_| anyhow::anyhow!("STALLED:等待视频流超时"))??;
    let post_open_ms = now_us() / 1000;
    last_rx_ms.store(post_open_ms, Ordering::Relaxed);
    last_video_ms.store(post_open_ms, Ordering::Relaxed);
    let vm_v = vm.clone();
    let cb_v = cb.clone();
    let fw_v = frames_win.clone();
    let bw_v = bytes_win.clone();
    let ack_v = ack_tx.clone();
    let ctrl_v = ctrl_tx.clone();
    let rtt_v = rtt_ms.clone();
    let stop_v = stop.clone();
    let lrx_v = last_rx_ms.clone();
    let lvid_v = last_video_ms.clone();
    let vid_task = tokio::spawn(async move {
        // Dedicated cancel-safe reader task for reliable QUIC `video_rx` so `read_frame`
        // is NEVER cancelled mid-packet by `fec_tick` or `fec_dg_rx` inside `tokio::select!`.
        let (rel_video_tx, mut rel_video_rx) = mpsc::channel::<anyhow::Result<VideoFrame>>(32);
        let rel_stop = stop_v.clone();
        tokio::spawn(async move {
            loop {
                match read_frame::<_, VideoFrame>(&mut video_rx).await {
                    Ok(pkt) => {
                        if rel_video_tx.send(Ok(pkt)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = rel_video_tx.send(Err(e)).await;
                        break;
                    }
                }
                if rel_stop.load(Ordering::Relaxed) {
                    break;
                }
            }
        });

        let mut fec = uu_proto::fec::FecReassembler::new();
        let mut fec_tick = tokio::time::interval(Duration::from_millis(15));
        fec_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut fec_dg_open = true;
        loop {
            if stop_v.load(Ordering::Relaxed) {
                break Ok::<(), anyhow::Error>(());
            }
            let cur_rtt = rtt_v.load(Ordering::Relaxed);
            if cur_rtt > 0 {
                fec.set_rtt_hint(cur_rtt);
            }
            let fec_out = tokio::select! {
                rel = rel_video_rx.recv() => {
                    match rel {
                        Some(Ok(p)) => fec.on_reliable_frame(p, Instant::now()),
                        Some(Err(e)) => break Err(e),
                        None => break Err(anyhow::anyhow!("video stream closed")),
                    }
                }
                dg = fec_dg_rx.recv(), if fec_dg_open => {
                    match dg {
                        Some(bytes) => fec.on_fec_datagram(&bytes, Instant::now()),
                        None => {
                            fec_dg_open = false;
                            continue;
                        }
                    }
                }
                _ = fec_tick.tick() => fec.poll_timeouts(Instant::now()),
            };
            if fec_out.request_keyframe {
                let _ = ctrl_v.send(ControlMsg::RequestKeyframe);
            }
            if let Some(skip_ack) = fec_out.ack_seq {
                let _ = ack_v.send(ControlMsg::FrameAck { seq: skip_ack });
            }
            for pkt in fec_out.frames {
                let t_ms = now_us() / 1000;
                lrx_v.store(t_ms, Ordering::Relaxed);
                lvid_v.store(t_ms, Ordering::Relaxed);
                let _ = ack_v.send(ControlMsg::FrameAck { seq: pkt.seq });
                fw_v.fetch_add(1, Ordering::Relaxed);
                bw_v.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);

                if let Ok(mut env) = vm_v.attach_current_thread() {
                    if let Ok(arr) = env.byte_array_from_slice(&pkt.data) {
                        let _ = env.call_method(
                            cb_v.as_obj(),
                            "onVideoFrame",
                            "(IIIZ[B)V",
                            &[
                                JValue::Int(codec_to_int(pkt.codec)),
                                JValue::Int(pkt.width as i32),
                                JValue::Int(pkt.height as i32),
                                JValue::Bool(if pkt.keyframe { 1 } else { 0 }),
                                JValue::Object(&arr),
                            ],
                        );
                        let _ = env.exception_clear();
                    }
                }
            }
        }
    });

    // Main outbound writer loop until stop or video stream ends.
    let mut vid_task = vid_task;
    let res = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        tokio::select! {
            biased;
            v = &mut vid_task => {
                break match v {
                    Ok(inner) => {
                        if stalled_flag.load(Ordering::Acquire) {
                            Err(anyhow::anyhow!("STALLED:跨地区链路无响应，正在自动切换重连"))
                        } else {
                            inner
                        }
                    }
                    Err(e) => Err(anyhow::anyhow!("video task: {e}")),
                };
            }
            ctrl = ctrl_rx.recv() => {
                let Some(msg) = ctrl else { break Ok(()); };
                if write_frame(&mut send, &msg).await.is_err() {
                    break if stalled_flag.load(Ordering::Acquire) {
                        Err(anyhow::anyhow!("STALLED:跨地区链路中断"))
                    } else {
                        Err(anyhow::anyhow!("控制通道已断开"))
                    };
                }
            }
            ack = ack_rx.recv() => {
                let Some(mut msg) = ack else { break Ok(()); };
                if let ControlMsg::FrameAck { mut seq } = msg {
                    while let Ok(ControlMsg::FrameAck { seq: n }) = ack_rx.try_recv() {
                        seq = seq.max(n);
                    }
                    msg = ControlMsg::FrameAck { seq };
                }
                if write_frame(&mut send, &msg).await.is_err() {
                    break if stalled_flag.load(Ordering::Acquire) {
                        Err(anyhow::anyhow!("STALLED:跨地区链路中断"))
                    } else {
                        Err(anyhow::anyhow!("连接已断开"))
                    };
                }
            }
        }
    };

    let _ = stop_tx.send(true);
    vid_task.abort();
    if !rejected_flag.load(Ordering::Acquire) {
        if let Some(quinn::ConnectionError::ApplicationClosed(app)) = conn.close_reason() {
            if app.error_code == 4u32.into() || app.reason.as_ref() == b"host_disconnected" {
                rejected_flag.store(true, Ordering::Release);
                call_status(&vm, &cb, "REJECTED", "HOST_DISCONNECTED|被控端已主动断开远程连接");
                return Ok(());
            }
        }
    }
    res
}

fn with_session<F: FnOnce(&SessionHandle)>(handle: jlong, f: F) {
    if let Ok(map) = sessions().lock() {
        if let Some(s) = map.get(&(handle as u64)) {
            f(s);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendMouseMove(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    nx: jfloat,
    ny: jfloat,
    reliable: jboolean,
) {
    let x = nx.clamp(0.0, 1.0);
    let y = ny.clamp(0.0, 1.0);
    with_session(handle, |s| {
        if reliable == 0 {
            if let Ok(g) = s.conn.try_lock() {
                if let Some(ref conn) = *g {
                    let mut pkt = [0u8; 10];
                    pkt[0] = b'U';
                    pkt[1] = b'M';
                    pkt[2..6].copy_from_slice(&x.to_le_bytes());
                    pkt[6..10].copy_from_slice(&y.to_le_bytes());
                    if conn.send_datagram(pkt.to_vec().into()).is_ok() {
                        return;
                    }
                }
            }
        }
        let _ = s.ctrl_tx.send(ControlMsg::MouseMove { x, y });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendMouseButton(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    button: jint,
    down: jboolean,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::MouseButton {
            button: button.clamp(0, 4) as u8,
            down: down != 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendMouseWheel(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    dx: jint,
    dy: jint,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::MouseWheel {
            dx: dx.clamp(-32768, 32767) as i16,
            dy: dy.clamp(-32768, 32767) as i16,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendKey(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    vk: jint,
    scan: jint,
    down: jboolean,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::KeyEvent {
            vk: vk as u16,
            scan: scan as u16,
            down: down != 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSelectMonitor(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    index: jint,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::SelectMonitor {
            index: index.max(0) as u32,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSetStreamParams(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    fps: jint,
    kbps: jint,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::SetStreamParams {
            width: u32::MAX,
            height: u32::MAX,
            fps: (fps as u32).clamp(15, 144),
            kbps: (kbps as u32).clamp(2_000, 40_000),
            quality_mode: 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSetControlMode(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    want_control: jboolean,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::SetControlMode {
            want_control: want_control != 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeRequestKeyframe(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::RequestKeyframe);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendHostAction(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    action: JString,
) {
    let act = jstr(&mut env, &action);
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::HostAction { action: act });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendWatchAnnotation(
    env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    coords: JFloatArray,
    color: jint,
    width: jint,
    fade_ms: jint,
    clear: jboolean,
) {
    let mut pts = Vec::new();
    if clear == 0 && !coords.is_null() {
        if let Ok(len) = env.get_array_length(&coords) {
            let n = (len.max(0) as usize).min(1024);
            let mut raw = vec![0.0f32; n];
            if env.get_float_array_region(&coords, 0, &mut raw).is_ok() {
                for ch in raw.chunks_exact(2) {
                    pts.push((ch[0].clamp(0.0, 1.0), ch[1].clamp(0.0, 1.0)));
                }
            }
        }
    }
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::WatchAnnotation {
            points: pts,
            color: color as u32,
            width: width.clamp(1, 24) as u8,
            fade_ms: fade_ms.max(0) as u32,
            clear: clear != 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSetPrivacyScreen(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    enabled: jboolean,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::SetPrivacyScreen {
            enabled: enabled != 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSetAudio(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    enabled: jboolean,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::SetAudio {
            enabled: enabled != 0,
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSetPreferCodec(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    prefer_hevc: jboolean,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::SetPreferCodec {
            codec: if prefer_hevc != 0 {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            },
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeSendClipboard(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    text: JString,
) {
    let txt = jstr(&mut env, &text);
    if txt.is_empty() {
        return;
    }
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::ClipboardText { text: txt });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_uulite_remote_NativeBridge_nativeDisconnect(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) {
    with_session(handle, |s| {
        let _ = s.ctrl_tx.send(ControlMsg::Reject {
            reason: "android viewer closed".into(),
        });
        s.stop.store(true, Ordering::Release);
        if let Ok(mut g) = s.conn.lock() {
            if let Some(c) = g.take() {
                c.close(0u32.into(), b"closed");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pc_base64url_share_uri_and_other_formats() {
        // Exact format emitted by Windows PC `service.rs::encode_share_uri`:
        // {"room":"my-room","secret":"s3cr3t","server":"http://example.com:8090"}
        let b64_uri = "uulite://eyJyb29tIjoibXktcm9vbSIsInNlY3JldCI6InMzY3IzdCIsInNlcnZlciI6Imh0dHA6Ly9leGFtcGxlLmNvbTo4MDkwIn0";
        let p = parse_share_config_str(b64_uri);
        assert!(p.ok, "err={}", p.error);
        assert_eq!(p.server, "http://example.com:8090");
        assert_eq!(p.room, "my-room");
        assert_eq!(p.secret, "s3cr3t");

        // Embedded inside a chat message copied from WeChat/QQ
        let chat = "电脑配置分享码：uulite://eyJyb29tIjoiZGV2Iiwic2VydmVyIjoiMS4yLjMuNDo4MDgwIn0 请复制到手机导入";
        let p2 = parse_share_config_str(chat);
        assert!(p2.ok);
        assert_eq!(p2.server, "http://1.2.3.4:8080");
        assert_eq!(p2.room, "dev");

        // JSON with BOM & uppercase aliases
        let json = "\u{feff}{\"UU_SERVER\":\"10.0.0.1:8090/\",\"UU_ROOM\":\"home\",\"UU_SECRET\":\"abc\",\"quic_port\":48205}";
        let p3 = parse_share_config_str(json);
        assert!(p3.ok);
        assert_eq!(p3.server, "http://10.0.0.1:8090");
        assert_eq!(p3.room, "home");
        assert_eq!(p3.secret, "abc");
        assert_eq!(p3.quic_port, 48205);

        // .env KEY=VALUE
        let env_txt = "UU_SERVER=https://relay.demo.net\nUU_ROOM=studio\nUU_SECRET=xyz";
        let p4 = parse_share_config_str(env_txt);
        assert!(p4.ok);
        assert_eq!(p4.server, "https://relay.demo.net");
        assert_eq!(p4.room, "studio");
        assert_eq!(p4.secret, "xyz");

        // Query URI
        let q = "uulite://config?server=http%3A%2F%2F1.2.3.4%3A8080&room=r1&secret=k1";
        let p5 = parse_share_config_str(q);
        assert!(p5.ok);
        assert_eq!(p5.server, "http://1.2.3.4:8080");
        assert_eq!(p5.room, "r1");
        assert_eq!(p5.secret, "k1");

        // Bare host:port
        let p6 = parse_share_config_str("192.168.1.9:8090");
        assert!(p6.ok);
        assert_eq!(p6.server, "http://192.168.1.9:8090");
    }
}
