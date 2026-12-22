pub mod fec;
pub mod routed;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Limit for legacy, single-message file transfer only.
pub const MAX_FILE_TRANSFER_BYTES: u64 = 24 * 1024 * 1024;
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CLIP_BYTES: usize = 8 * 1024 * 1024;
pub const LAN_DISCOVERY_PORT: u16 = 48202;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    /// Fast dirty-tile SIMD JPEG (low-latency desktop streaming, 100x smaller than raw).
    TileJpeg,
    /// Fast LZ4-compressed BGRA fallback.
    Lz4Bgra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderBackend {
    Nvenc,
    Amf,
    QuickSync,
    MfSoftwareH264,
    Lz4Fallback,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "virtual")]
    pub virtual_ip: String,
    /// QUIC endpoint (overlay loopback `127.0.0.1:<30000+N>` or direct `ip:port`).
    #[serde(default)]
    pub quic_addr: String,
    /// Direct physical LAN QUIC endpoint (`192.168.x.x:48200`) when discovered on the same LAN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lan_addr: String,
    /// Direct global unicast IPv6 QUIC endpoint (`[2408:...]:48200`) for cross-ISP & Android 5G P2P.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ipv6_addr: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub last_seen: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub secret: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Peer {
    pub id: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "virtual")]
    pub virtual_ip: String,
    #[serde(default)]
    pub quic_addr: String,
    /// Direct physical LAN QUIC endpoint (`192.168.x.x:48200`) when discovered on the same LAN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lan_addr: String,
    /// Direct global unicast IPv6 QUIC endpoint (`[2408:...]:48200`) for cross-ISP & Android 5G P2P.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ipv6_addr: String,
    #[serde(default)]
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterReq {
    pub room: String,
    pub secret: String,
    pub hwid: String,
    pub hostname: String,
    #[serde(default)]
    pub local_quic_port: u16,
    #[serde(default)]
    pub lan_ip: String,
    #[serde(default)]
    pub ipv6_addr: String,
    /// When `true` (or `local_quic_port == 0`), this device is a controller-only client (e.g. Android
    /// phone): it still receives an EasyTier virtual IP to connect out, but is NOT advertised in
    /// other peers' controllable PC lists.
    #[serde(default)]
    pub controller_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResp {
    #[serde(default)]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, rename = "self")]
    pub self_device: Device,
    #[serde(default)]
    pub peers: Vec<Peer>,
    #[serde(default)]
    pub relay_addr: String,
    #[serde(default)]
    pub et_server: String,
    #[serde(default)]
    pub et_network: String,
    #[serde(default)]
    pub et_secret: String,
    /// Legacy wire field. Missing policy never opts a client into relay.
    #[serde(default)]
    pub allow_relay: bool,
}

impl Default for RegisterResp {
    fn default() -> Self {
        Self {
            ok: false,
            error: String::new(),
            self_device: Device::default(),
            peers: Vec::new(),
            relay_addr: String::new(),
            et_server: String::new(),
            et_network: String::new(),
            et_secret: String::new(),
            allow_relay: false,
        }
    }
}

/// Derives the local loopback UDP port (`30000 + last_octet`) where EasyTier
/// `--no-tun` forwards a peer's QUIC port 48200.
pub fn overlay_quic_port(virtual_ip: &str) -> Option<u16> {
    let last = virtual_ip.trim().split('.').nth(3)?.parse::<u16>().ok()?;
    if last == 0 || last > 254 {
        return None;
    }
    Some(30000 + last)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GenericResp {
    #[serde(default)]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<Peer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kicks: Vec<String>,
}

/// Control messages exchanged over the reliable bidirectional QUIC control stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMsg {
    /// Controller -> Host: authenticate with room token and request a stream session.
    Hello {
        room_token: String,
        client_id: String,
        client_name: String,
        view_only: bool,
        takeover: bool,
        want_width: u32,
        want_height: u32,
        want_fps: u32,
        want_kbps: u32,
        prefer_codec: VideoCodec,
    },
    /// Host -> Controller: session accepted with negotiated encoder & display geometry.
    Welcome {
        host_name: String,
        width: u32,
        height: u32,
        fps: u32,
        codec: VideoCodec,
        backend: EncoderBackend,
    },
    /// Host -> Controller: session rejected or terminated.
    Reject { reason: String },
    /// Controller -> Host: request an immediate IDR keyframe.
    RequestKeyframe,
    /// Controller -> Host: mouse move (normalized 0.0..=1.0).
    MouseMove { x: f32, y: f32 },
    /// Controller -> Host: mouse button (0=left, 1=right, 2=middle).
    MouseButton { button: u8, down: bool },
    /// Controller -> Host: mouse wheel delta.
    MouseWheel { dx: i16, dy: i16 },
    /// Controller -> Host: keyboard event (Windows VK + scan code).
    KeyEvent { vk: u16, scan: u16, down: bool },
    /// Bidirectional UTF-8 clipboard sync (<= 100 MB).
    ClipboardText { text: String },
    /// Controller -> Host: browse sandboxed shared directory.
    FileListReq { rel_path: String },
    FileListResp { entries: Vec<FileEntry>, error: Option<String> },
    /// Controller -> Host: pull a file inside shared root.
    FilePullReq { rel_path: String },
    FileData { name: String, data: Vec<u8>, error: Option<String> },
    /// Controller -> Host: push a file into host shared root.
    FilePush { name: String, data: Vec<u8> },
    FilePushAck { ok: bool, error: Option<String> },
    /// Controller -> Host: acknowledges receipt of video frame `seq` for zero-bufferbloat pacing.
    FrameAck { seq: u64 },
    /// Keepalive RTT probe.
    Ping { ts_us: u64 },
    Pong { ts_us: u64 },
    /// Lightweight 1-RTT remote desktop wallpaper thumbnail request (does not interrupt active sessions).
    WallpaperReq { room_token: String },
    WallpaperResp { jpeg: Vec<u8> },
    /// Controller -> Host: dynamically switch resolution / fps / bitrate / quality preset without reconnecting.
    /// `quality_mode`: 0=auto, 1=smooth, 2=balanced, 3=ultra, 4=truecolor (4:4:4).
    SetStreamParams {
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        quality_mode: u8,
    },
    /// Controller -> Host: toggle physical privacy screen (black shield excluded from capture).
    SetPrivacyScreen { enabled: bool },
    /// Host -> Controller: confirms privacy screen state or reports why it couldn't enable.
    PrivacyScreenState { enabled: bool, error: Option<String> },
    /// Controller -> Host: execute remote desktop action ("lock", "sleep", etc.).
    HostAction { action: String },
    /// Host -> Controller: 1Hz real-time capture/encode pipeline telemetry for the Pro HUD.
    HostTelemetry(HostTelemetry),
    /// Lightweight 1-RTT hardware/display spec query (does not interrupt active sessions).
    HostInfoReq { room_token: String },
    HostInfoResp(HostInfo),
    /// Host -> Controller: list of active displays and currently captured index.
    DisplayList {
        displays: Vec<DisplayInfo>,
        active_index: u32,
    },
    /// Controller -> Host: switch active captured monitor (0-based index in DisplayList).
    SelectMonitor { index: u32 },
    /// Controller -> Host: toggle WASAPI loopback system audio streaming.
    SetAudio { enabled: bool },
    /// Controller -> Host: relative mouse delta (FPS / 3D game lock mode).
    MouseRelative { dx: i32, dy: i32 },
    /// Host -> Controller: remote system cursor shape ID (`CURSOR_*` constants).
    CursorShape { shape: u8 },
    /// Bidirectional clipboard image sync (JPEG-encoded DIB, <= MAX_CLIP_BYTES).
    ClipboardImage { jpeg: Vec<u8> },
    /// Controller -> Host: XInput controller state for virtual ViGEmBus gamepad.
    GamepadInput(GamepadState),
    /// Controller -> Host: toggle anti-black-screen GDI compatibility capture mode.
    SetCaptureCompat { force_gdi: bool },
    /// Controller -> Host: switch preferred encoder codec mid-session.
    SetPreferCodec { codec: VideoCodec },
    /// Controller -> Host: optional secondary access PIN when host enables PIN protection.
    AccessAuth { pin: String },
    /// Controller <-> Host: request in-place upgrade from view-only to exclusive control
    /// (or release control back to view-only) without disconnecting the media stream.
    SetControlMode { want_control: bool },
    /// Host -> Controller: confirms live input-control ownership; if denied, names the active holder.
    ControlModeResult {
        controlling: bool,
        holder: Option<String>,
    },
    /// Controller -> Host (sent over EasyTier fallback before direct IPv6 dial): asks host's
    /// QUIC port (48200) to send outbound UDP punch packets toward `peer_addr` to open IPv6 SPI firewalls.
    PunchReq {
        room_token: String,
        peer_addr: String,
    },
    /// Host -> Controller: acknowledges UDP punch packets were dispatched from host QUIC port.
    PunchResp { ok: bool },
    /// Watch-mode live annotation stroke/clear mirrored onto the remote host screen (read-only visual overlay).
    WatchAnnotation {
        /// Normalized `(0.0..=1.0, 0.0..=1.0)` polyline points (clamped to <= 512 points).
        points: Vec<(f32, f32)>,
        /// ARGB color (`0xAARRGGBB`).
        color: u32,
        /// Logical stroke width in pixels (`1..=24`).
        width: u8,
        /// Auto-fade duration in ms (`0` = persistent until cleared).
        fade_ms: u32,
        /// When `true`, clears all active strokes on host screen.
        clear: bool,
    },
    /// Optional 2nd frame appended right after `HostInfoResp` on `HostInfoReq` streams so v3.8+
    /// clients receive rich CPU/GPU/RAM/Motherboard specs in the same 1-RTT probe while remaining
    /// 100% bincode wire-compatible with v3.7.x PC & Android peers.
    HostHardwareExtra(HostHardwareExtra),
    /// Internal host -> Session-1 capture_agent live session summary so the desktop floating
    /// banner updates immediately whenever controllers or multiple watchers join/leave/switch.
    HostBannerStatus {
        controller: Option<String>,
        watchers: Vec<String>,
    },
    /// Bidirectional Explorer `CF_HDROP` clipboard file sync (Ctrl+C -> Ctrl+V across local/remote).
    /// Only transmitted after peers mutually negotiate `CAP_PROBE_V2` (`b"UFC2"`), preserving
    /// 100% bincode compatibility with older hosts/viewers.
    ClipboardFiles {
        files: Vec<(String, Vec<u8>)>,
    },
    /// Only on negotiated UFX2 bulk streams. Paste after writing the image.
    PasteImage { jpeg: Vec<u8> },
    /// Local service -> interactive agent only. Never forwarded from a network frame.
    PrepareDrop { id: u64, point: [f32; 2] },
    FinishDrop { id: u64, path: String },
    /// Optional pre-Hello echo test for a warm direct route. Appended for bincode compatibility.
    PathProbe,
    /// Optional prefix on the Hello stream. Only acted on after normal authorization.
    VirtualDisplayRequest,
    /// Local capture agent startup, after verifying its one-time token.
    PrepareCapture { virtual_display: bool },
}

/// Cursor shape IDs synced from Host to Viewer.
pub const CURSOR_ARROW: u8 = 0;
pub const CURSOR_IBEAM: u8 = 1;
pub const CURSOR_WAIT: u8 = 2;
pub const CURSOR_CROSS: u8 = 3;
pub const CURSOR_HAND: u8 = 4;
pub const CURSOR_SIZENWSE: u8 = 5;
pub const CURSOR_SIZENESW: u8 = 6;
pub const CURSOR_SIZEWE: u8 = 7;
pub const CURSOR_SIZENS: u8 = 8;
pub const CURSOR_SIZEALL: u8 = 9;
pub const CURSOR_NO: u8 = 10;
pub const CURSOR_APPSTARTING: u8 = 11;
pub const CURSOR_HIDDEN: u8 = 255;

/// Descriptor for one attached desktop display on the host.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    pub adapter: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub is_virtual: bool,
}

/// Compact XInput-compatible controller snapshot (14 bytes serialized).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GamepadState {
    pub index: u8,
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

/// Real-time 1Hz capture & encode pipeline metrics reported by the host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostTelemetry {
    pub acq_ms: f32,
    pub copy_ms: f32,
    pub map_ms: f32,
    pub enc_ms: f32,
    pub avg_frame_bytes: u32,
    pub capture_fps: f32,
    pub dirty_rects: f32,
    pub macro_rects: u16,
    pub jpeg_q: u8,
    pub chroma_444: bool,
    pub zero_copy_gpu: bool,
    pub is_dxgi: bool,
    pub privacy_active: bool,
    pub quality_mode: u8,
    pub target_fps: u32,
    pub target_kbps: u32,
    pub audio_kbps: u16,
    pub black_screen_guard: bool,
    pub active_monitor: u8,
}

/// Lightweight remote host hardware & display capability summary.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostInfo {
    pub host_name: String,
    pub os_version: String,
    pub cpu_cores: u16,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub encoders: Vec<EncoderBackend>,
    pub capture_mode: String,
    pub quic_port: u16,
    pub active_sessions: u16,
    pub mac_addr: String,
    pub displays: Vec<DisplayInfo>,
    pub has_vdd: bool,
    pub has_audio: bool,
    pub has_vigem: bool,
    pub pin_required: bool,
}

/// Extended remote PC hardware specifications (sent as optional 2nd frame on `HostInfoReq`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostHardwareExtra {
    #[serde(default)]
    pub cpu_model: String,
    #[serde(default)]
    pub gpu_names: Vec<String>,
    #[serde(default)]
    pub total_ram_mb: u64,
    #[serde(default)]
    pub motherboard: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TileRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub jpeg: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TileFrame {
    pub tiles: Vec<TileRect>,
}

/// Messages sent from Session-1 capture-agent back to Session-0 host over loopback TCP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentMsg {
    Ready {
        width: u32,
        height: u32,
        fps: u32,
        codec: VideoCodec,
        backend: EncoderBackend,
    },
    Video(VideoFrame),
    Control(ControlMsg),
    /// Encoded low-latency audio datagram packet (forwarded directly over QUIC datagram).
    AudioDatagram(Vec<u8>),
}

/// Encoded video frame sent over unidirectional QUIC media stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoFrame {
    pub seq: u64,
    pub ts_us: u64,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Length-prefixed binary frame writer (single atomic write: 4-byte big-endian length + bincode payload).
/// Avoids splitting every mouse/key/ack/video frame into two separate TCP/QUIC write syscalls.
pub async fn write_frame<W, T>(w: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload_len = bincode::serialized_size(msg)? as usize;
    if payload_len > MAX_FRAME_BYTES {
        bail!("frame too large: {} bytes", payload_len);
    }
    let mut buf = Vec::with_capacity(4 + payload_len);
    buf.extend_from_slice(&(payload_len as u32).to_be_bytes());
    bincode::serialize_into(&mut buf, msg)?;
    w.write_all(&buf).await?;
    Ok(())
}

/// Wire-identical frame writer that smoothly paces large frames (> 5 KB) in `chunk_bytes` (~4 KB)
/// slices over WAN/P2P links so EasyTier's userspace smoltcp forwarder and cross-ISP micro-burst
/// UDP policers never see 40-120 KB single-millisecond packet blasts (eliminates tail-drop HoL freezes!).
/// On LAN (`pacing_bps == 0` or `buf.len() <= 5120`), writes atomically with zero added delay.
pub async fn write_frame_paced<W, T>(
    w: &mut W,
    msg: &T,
    pacing_bps: u64,
    max_spread: std::time::Duration,
) -> Result<usize>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload_len = bincode::serialized_size(msg)? as usize;
    if payload_len > MAX_FRAME_BYTES {
        bail!("frame too large: {} bytes", payload_len);
    }
    let mut buf = Vec::with_capacity(4 + payload_len);
    buf.extend_from_slice(&(payload_len as u32).to_be_bytes());
    bincode::serialize_into(&mut buf, msg)?;
    let total = buf.len();

    const CHUNK_BYTES: usize = 8192;
    if pacing_bps == 0 || total <= CHUNK_BYTES * 2 || max_spread.is_zero() {
        w.write_all(&buf).await?;
        return Ok(total);
    }

    let chunks = (total + CHUNK_BYTES - 1) / CHUNK_BYTES;
    // Target spread based on pacing_bps, strictly bounded by `max_spread` (e.g. 35% of frame interval)
    // so pacing never delays the next frame while preventing 30-100 packet micro-bursts.
    let ideal_us = ((total as u128 * 8 * 1_000_000) / (pacing_bps.max(1) as u128)) as u64;
    let spread_us = ideal_us.min(max_spread.as_micros() as u64);
    // Coalesce wakeups, not bytes. A per-gap minimum would exceed the frame
    // budget on large IDRs, e.g. 63 x 300 us for a 512 KiB frame.
    let batches = pacing_batches(chunks, spread_us);
    let start = tokio::time::Instant::now();

    for idx in 0..batches {
        if idx > 0 {
            let target = start + std::time::Duration::from_micros(spread_us * idx as u64 / (batches - 1) as u64);
            if target > tokio::time::Instant::now() {
                tokio::time::sleep_until(target).await;
            }
        }
        let (lo, hi) = batch_bounds(idx, batches, chunks);
        w.write_all(&buf[lo * CHUNK_BYTES..(hi * CHUNK_BYTES).min(total)]).await?;
    }
    Ok(total)
}

fn pacing_batches(chunks: usize, spread_us: u64) -> usize {
    chunks.min((spread_us / 300 + 1) as usize).max(1)
}

fn batch_bounds(idx: usize, batches: usize, chunks: usize) -> (usize, usize) {
    (chunks * idx / batches, chunks * (idx + 1) / batches)
}

/// Wire-identical length-prefixed frame writer for background bulk transfers (`FilePush`,
/// `ClipboardFiles`, `ClipboardImage`) over a dedicated low-priority QUIC stream.
/// When `max_bytes_per_sec > 0` (WAN/P2P), paces 16 KB slices smoothly so uploading a 15-30 MB
/// file never floods EasyTier's UDP buffer or inflates interactive mouse/video RTT.
pub async fn write_frame_bulk_paced<W, T>(
    w: &mut W,
    msg: &T,
    max_bytes_per_sec: u64,
) -> Result<usize>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload_len = bincode::serialized_size(msg)? as usize;
    if payload_len > MAX_FRAME_BYTES {
        bail!("frame too large: {} bytes", payload_len);
    }
    let mut buf = Vec::with_capacity(4 + payload_len);
    buf.extend_from_slice(&(payload_len as u32).to_be_bytes());
    bincode::serialize_into(&mut buf, msg)?;
    let total = buf.len();

    const CHUNK_BYTES: usize = 16 * 1024;
    if max_bytes_per_sec == 0 || total <= CHUNK_BYTES * 2 {
        w.write_all(&buf).await?;
        return Ok(total);
    }

    let start = tokio::time::Instant::now();
    let mut sent_bytes: u64 = 0;
    for chunk in buf.chunks(CHUNK_BYTES) {
        w.write_all(chunk).await?;
        sent_bytes = sent_bytes.saturating_add(chunk.len() as u64);
        let expected_us = (sent_bytes as u128 * 1_000_000) / (max_bytes_per_sec as u128);
        let target = start + std::time::Duration::from_micros(expected_us as u64);
        let now = tokio::time::Instant::now();
        if target > now {
            tokio::time::sleep_until(target).await;
        }
    }
    Ok(total)
}

/// Length-prefixed binary frame reader.
pub async fn read_frame<R, T>(r: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let len = r.read_u32().await? as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid frame length: {len}");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(bincode::deserialize(&buf)?)
}

pub fn connect_code(id: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"uulite-v3-code|");
    h.update(id.as_bytes());
    let digest = h.finalize();
    let raw = hex::encode_upper(&digest[..4]);
    format!("{}-{}", &raw[..4], &raw[4..])
}

/// Derives a non-reversible 64-bit room authentication tag for LAN UDP beacons
/// so the room secret is never broadcast in plaintext on the local network.
pub fn room_beacon_tag(room: &str, secret: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"uulite-v3-lan-beacon|");
    h.update(room.as_bytes());
    h.update(b"|");
    h.update(secret.as_bytes());
    hex::encode(&h.finalize()[..8])
}

/// Classifies a target QUIC socket address into a concise human-readable link type.
pub fn classify_link_addr(addr: &std::net::SocketAddr) -> &'static str {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let o = ip.octets();
            if ip.is_loopback() {
                if (30000..=30255).contains(&addr.port()) {
                    "EasyTier P2P"
                } else {
                    "本机回环"
                }
            } else if o[0] == 100 && (o[1] & 0xC0) == 64 {
                "Tailscale 直连"
            } else if o[0] == 192 && o[1] == 168
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
            {
                "局域网直连"
            } else {
                "公网直连"
            }
        }
        std::net::IpAddr::V6(ip) if ip.is_loopback() => "本机回环",
        std::net::IpAddr::V6(_) => "IPv6 直连",
    }
}

pub fn normalize_code(code: &str) -> Option<String> {
    let clean: String = code
        .chars()
        .map(|c| c.to_ascii_uppercase())
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    if clean.len() == 8 {
        Some(clean)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_frame_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let msg = ControlMsg::Ping { ts_us: 123456 };
        write_frame(&mut tx, &msg).await.unwrap();
        let got: ControlMsg = read_frame(&mut rx).await.unwrap();
        match got {
            ControlMsg::Ping { ts_us } => assert_eq!(ts_us, 123456),
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn pacing_preserves_chunks_and_never_exceeds_budget() {
        assert_eq!(pacing_batches(64, 6000), 21);
        for n in [1, 3, 9, 32, 64, 4096] {
            for us in [0, 200, 300, 6000, 6944, 8333, 11111, 16666] {
                let batches = pacing_batches(n, us);
                assert!((batches - 1) as u64 * 300 <= us);
                let mut next = 0;
                for idx in 0..batches {
                    let (lo, hi) = batch_bounds(idx, batches, n);
                    assert_eq!(lo, next);
                    assert!(hi > lo);
                    next = hi;
                }
                assert_eq!(next, n);
            }
        }
    }

    #[test]
    fn old_server_cannot_opt_in_by_omission() {
        assert!(!RegisterResp::default().allow_relay);
    }

    #[tokio::test]
    async fn test_write_frame_paced_wire_compatible_and_bounded() {
        let (mut tx, mut rx) = tokio::io::duplex(65536);
        let vf = VideoFrame {
            seq: 42,
            ts_us: 999_000,
            width: 2560,
            height: 1440,
            codec: VideoCodec::Hevc,
            keyframe: true,
            data: vec![0xAB; 24 * 1024],
        };
        let vf_send = vf.clone();
        let writer = tokio::spawn(async move {
            write_frame_paced(
                &mut tx,
                &vf_send,
                6_000_000,
                std::time::Duration::from_millis(16),
            )
            .await
            .unwrap()
        });
        let got: VideoFrame = read_frame(&mut rx).await.unwrap();
        let n = writer.await.unwrap();
        assert!(n > 24 * 1024);
        assert_eq!(got.seq, 42);
        assert_eq!(got.codec, VideoCodec::Hevc);
        assert_eq!(got.data.len(), 24 * 1024);
    }

    #[tokio::test]
    async fn test_write_frame_bulk_paced_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(256 * 1024);
        let msg = ControlMsg::FilePush {
            name: "sample.bin".into(),
            data: vec![0x5Au8; 64 * 1024],
        };
        let send_msg = msg.clone();
        let writer = tokio::spawn(async move {
            write_frame_bulk_paced(&mut tx, &send_msg, 10_000_000)
                .await
                .unwrap()
        });
        let got: ControlMsg = read_frame(&mut rx).await.unwrap();
        let n = writer.await.unwrap();
        assert!(n > 64 * 1024);
        match got {
            ControlMsg::FilePush { name, data } => {
                assert_eq!(name, "sample.bin");
                assert_eq!(data.len(), 64 * 1024);
                assert!(data.iter().all(|&b| b == 0x5A));
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn test_overlay_quic_port_and_device_codes() {
        assert_eq!(overlay_quic_port("10.144.30.3"), Some(30003));
        assert_eq!(overlay_quic_port("10.144.30.254"), Some(30254));
        assert_eq!(overlay_quic_port("10.144.30.0"), None);
        assert_eq!(overlay_quic_port("10.144.30.255"), None);
        assert_eq!(overlay_quic_port("not-an-ip"), None);

        let code = connect_code("device-alpha-01");
        assert_eq!(code.len(), 9);
        assert_eq!(&code[4..5], "-");
        let norm = normalize_code(&code).unwrap();
        assert_eq!(normalize_code(&code.to_lowercase().replace('-', " ")), Some(norm.clone()));
        assert_eq!(normalize_code(&norm), Some(norm));
        assert_eq!(normalize_code("1234"), None);
    }

    #[tokio::test]
    async fn test_read_frame_rejects_zero_and_oversized() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_u32(0).await.unwrap();
        assert!(read_frame::<_, ControlMsg>(&mut rx).await.is_err());

        let (mut tx2, mut rx2) = tokio::io::duplex(64);
        tx2.write_u32((MAX_FRAME_BYTES as u32) + 1).await.unwrap();
        assert!(read_frame::<_, ControlMsg>(&mut rx2).await.is_err());
    }

    #[tokio::test]
    async fn test_advanced_control_messages_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(16384);
        let samples = vec![
            ControlMsg::SetStreamParams {
                width: 1920,
                height: 1080,
                fps: 60,
                kbps: 16_000,
                quality_mode: 4,
            },
            ControlMsg::SetPrivacyScreen { enabled: true },
            ControlMsg::PrivacyScreenState {
                enabled: true,
                error: None,
            },
            ControlMsg::HostAction {
                action: "lock".into(),
            },
            ControlMsg::HostTelemetry(HostTelemetry {
                acq_ms: 2.1,
                copy_ms: 0.2,
                map_ms: 14.5,
                enc_ms: 5.3,
                avg_frame_bytes: 32_768,
                capture_fps: 24.5,
                dirty_rects: 2.0,
                macro_rects: 6,
                jpeg_q: 76,
                chroma_444: true,
                zero_copy_gpu: false,
                is_dxgi: true,
                privacy_active: true,
                quality_mode: 4,
                target_fps: 60,
                target_kbps: 16_000,
                audio_kbps: 384,
                black_screen_guard: false,
                active_monitor: 0,
            }),
            ControlMsg::HostInfoResp(HostInfo {
                host_name: "demo-pc".into(),
                os_version: "Windows 10/11 x64".into(),
                cpu_cores: 8,
                width: 2560,
                height: 1440,
                refresh_hz: 64,
                encoders: vec![EncoderBackend::Nvenc, EncoderBackend::Lz4Fallback],
                capture_mode: "DXGI Desktop Duplication".into(),
                quic_port: 48200,
                active_sessions: 1,
                mac_addr: "AA:BB:CC:DD:EE:FF".into(),
                displays: vec![DisplayInfo {
                    index: 0,
                    name: r"\\.\DISPLAY1".into(),
                    adapter: "RTX 4070".into(),
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    primary: true,
                    is_virtual: false,
                }],
                has_vdd: true,
                has_audio: true,
                has_vigem: false,
                pin_required: false,
            }),
            ControlMsg::DisplayList {
                displays: vec![DisplayInfo {
                    index: 0,
                    name: r"\\.\DISPLAY1".into(),
                    adapter: "RTX".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    primary: true,
                    is_virtual: false,
                }],
                active_index: 0,
            },
            ControlMsg::SelectMonitor { index: 1 },
            ControlMsg::SetAudio { enabled: true },
            ControlMsg::MouseRelative { dx: -12, dy: 8 },
            ControlMsg::CursorShape { shape: CURSOR_HAND },
            ControlMsg::ClipboardImage {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
            },
            ControlMsg::GamepadInput(GamepadState {
                index: 0,
                buttons: 0x1000,
                lt: 120,
                rt: 255,
                lx: 1000,
                ly: -1000,
                rx: 0,
                ry: 0,
            }),
            ControlMsg::SetCaptureCompat { force_gdi: true },
            ControlMsg::SetPreferCodec {
                codec: VideoCodec::Hevc,
            },
            ControlMsg::AccessAuth {
                pin: "123456".into(),
            },
            ControlMsg::SetControlMode { want_control: true },
            ControlMsg::ControlModeResult {
                controlling: false,
                holder: Some("DEMO-PC".into()),
            },
            ControlMsg::PunchReq {
                room_token: "tok".into(),
                peer_addr: "[2001:db8::1]:54321".into(),
            },
            ControlMsg::PunchResp { ok: true },
        ];
        for s in samples {
            write_frame(&mut tx, &s).await.unwrap();
            let got: ControlMsg = read_frame(&mut rx).await.unwrap();
            assert_eq!(
                std::mem::discriminant(&s),
                std::mem::discriminant(&got)
            );
        }
    }

    #[test]
    fn test_room_beacon_tag_and_classify_link_addr() {
        let t1 = room_beacon_tag("room-a", "secret-1");
        let t2 = room_beacon_tag("room-a", "secret-1");
        let t3 = room_beacon_tag("room-a", "secret-2");
        assert_eq!(t1.len(), 16);
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);

        assert_eq!(
            classify_link_addr(&"127.0.0.1:30003".parse().unwrap()),
            "EasyTier P2P"
        );
        assert_eq!(
            classify_link_addr(&"127.0.0.1:48200".parse().unwrap()),
            "本机回环"
        );
        assert_eq!(
            classify_link_addr(&"192.168.1.88:48200".parse().unwrap()),
            "局域网直连"
        );
        assert_eq!(
            classify_link_addr(&"10.0.0.12:48200".parse().unwrap()),
            "局域网直连"
        );
        assert_eq!(
            classify_link_addr(&"172.16.5.9:48200".parse().unwrap()),
            "局域网直连"
        );
        assert_eq!(
            classify_link_addr(&"100.64.0.10:48200".parse().unwrap()),
            "Tailscale 直连"
        );
        assert_eq!(
            classify_link_addr(&"8.8.8.8:48200".parse().unwrap()),
            "公网直连"
        );
    }
}
