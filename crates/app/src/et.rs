use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use tokio::sync::watch;
use tracing::{info, warn};
use uu_proto::{overlay_quic_port, Peer};

// Prefer a one-hop route, even if a multi-hop route claims a lower latency.
// TCP punching is a second direct transport for peers where UDP fails.
const DIRECT_ONLY_ARGS: &[&str] = &[
    "--p2p-only", "true",
    "--need-p2p", "true",
    "--lazy-p2p", "false",
    // Let Windows route sockets instead of pinning a stale APIPA/virtual NIC.
    "--bind-device", "false",
    "--latency-first", "false",
    "--default-protocol", "udp",
    "--disable-udp-hole-punching", "false",
    "--disable-tcp-hole-punching", "false",
    "--relay-network-whitelist",
];

#[derive(Clone, PartialEq, Eq)]
struct LaunchParams {
    ipv4: String,
    hostname: String,
    network: String,
    secret: String,
    et_server: String,
}

/// Manages the bundled `easytier-core.exe` (`--no-tun --use-smoltcp`) sidecar
/// and forwards each peer's single QUIC UDP port (48200) to `127.0.0.1:(30000+N)`.
pub struct EtManager {
    et_bin: String,
    et_cli: String,
    quic_port: u16,
    rpc_port: u16,
    state: Mutex<EtState>,
}

/// Live EasyTier underlying P2P transport diagnostics for a peer (`udp`, `udp6`, `tcp`, `tcp6`, `relay`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerTunnelInfo {
    pub proto: String,
    pub latency_ms: u32,
}

struct EtState {
    child: Option<Child>,
    params: Option<LaunchParams>,
    peers: Vec<Peer>,
    forwarded: HashSet<String>,
    restarts: u32,
    tunnels: HashMap<u8, PeerTunnelInfo>,
}

impl EtManager {
    pub fn new(quic_port: u16) -> Self {
        Self {
            et_bin: sibling_exe("easytier-core.exe"),
            et_cli: sibling_exe("easytier-cli.exe"),
            quic_port,
            rpc_port: 15889,
            state: Mutex::new(EtState {
                child: None,
                params: None,
                peers: Vec::new(),
                forwarded: HashSet::new(),
                restarts: 0,
                tunnels: HashMap::new(),
            }),
        }
    }

    pub fn is_running(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        match st.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn restarts(&self) -> u32 {
        self.state.lock().unwrap().restarts
    }

    pub fn peer_tunnels_snapshot(&self) -> HashMap<u8, PeerTunnelInfo> {
        self.state.lock().unwrap().tunnels.clone()
    }

    pub fn start(
        &self,
        ipv4: &str,
        hostname: &str,
        network: &str,
        secret: &str,
        et_server: &str,
        peers: &[Peer],
    ) -> Result<()> {
        if ipv4.is_empty() || network.is_empty() {
            return Ok(());
        }
        if !Path::new(&self.et_bin).is_file() {
            bail!("easytier-core.exe not found at {}", self.et_bin);
        }
        let new_params = LaunchParams {
            ipv4: ipv4.to_string(),
            hostname: hostname.to_string(),
            network: network.to_string(),
            secret: secret.to_string(),
            et_server: et_server.to_string(),
        };
        let need_apply_only = {
            let mut st = self.state.lock().unwrap();
            let params_changed = st.params.as_ref() != Some(&new_params);
            st.params = Some(new_params);
            st.peers = peers.to_vec();

            let still_alive = match st.child.as_mut() {
                Some(c) => matches!(c.try_wait(), Ok(None)),
                None => false,
            };
            if still_alive && !params_changed {
                true
            } else {
                if let Some(mut old) = st.child.take() {
                    let _ = old.kill();
                    let _ = old.wait();
                }
                self.spawn_locked(&mut st)?;
                false
            }
        };
        if need_apply_only {
            self.apply_peers(peers);
        }
        Ok(())
    }

    fn spawn_locked(&self, st: &mut EtState) -> Result<()> {
        let Some(ref p) = st.params else {
            return Ok(());
        };
        st.forwarded.clear();
        st.tunnels.clear();

        let mut args = vec![
            "--no-tun".to_string(),
            "--use-smoltcp".to_string(),
            "--multi-thread".to_string(),
            "true".to_string(),
            "--multi-thread-count".to_string(),
            "4".to_string(),
            "--compression".to_string(),
            "none".to_string(),
            "-l".to_string(),
            "udp://0.0.0.0:11010".to_string(),
            "-l".to_string(),
            "udp://[::]:11010".to_string(),
            "-l".to_string(),
            "tcp://0.0.0.0:11010".to_string(),
            "-l".to_string(),
            "tcp://[::]:11010".to_string(),
            "--ipv4".to_string(),
            p.ipv4.clone(),
            "--hostname".to_string(),
            p.hostname.clone(),
            "--network-name".to_string(),
            p.network.clone(),
            "--network-secret".to_string(),
            p.secret.clone(),
            "--rpc-portal".to_string(),
            format!("127.0.0.1:{}", self.rpc_port),
        ];
        args.extend(DIRECT_ONLY_ARGS.iter().map(|arg| arg.to_string()));
        if !p.et_server.is_empty() {
            args.push("--peers".to_string());
            args.push(p.et_server.clone());
        }

        for peer in &st.peers {
            if let Some(local_p) = overlay_quic_port(&peer.virtual_ip) {
                args.push("--port-forward".to_string());
                args.push(format!(
                    "udp://127.0.0.1:{local_p}/{}:{}",
                    peer.virtual_ip, self.quic_port
                ));
                st.forwarded.insert(peer.virtual_ip.clone());
            }
        }

        let mut cmd = Command::new(&self.et_bin);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let child = cmd.spawn()?;
        info!(
            "easytier-core started (pid={}) ipv4={} direct_only=true peers_forwarded={}",
            child.id(),
            p.ipv4,
            st.forwarded.len()
        );
        st.child = Some(child);
        Ok(())
    }

    /// Background supervisor: restarts easytier-core automatically with exponential backoff if it exits.
    pub fn spawn_watchdog(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3));
            let mut backoff_secs: u64 = 3;
            let mut next_retry = Instant::now();
            let mut last_tunnel_poll = Instant::now() - Duration::from_secs(10);
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            me.stop();
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        let mut poll_cli: Option<(String, u16)> = None;
                        {
                            let mut st = me.state.lock().unwrap();
                            if st.params.is_none() {
                                continue;
                            }
                            let exited = match st.child.as_mut() {
                                Some(child) => !matches!(child.try_wait(), Ok(None)),
                                None => true,
                            };
                            if !exited {
                                backoff_secs = 3;
                                if last_tunnel_poll.elapsed() >= Duration::from_secs(5) {
                                    last_tunnel_poll = Instant::now();
                                    poll_cli = Some((me.et_cli.clone(), me.rpc_port));
                                }
                            } else if Instant::now() >= next_retry {
                                st.child = None;
                                st.tunnels.clear();
                                st.restarts += 1;
                                warn!("easytier-core exited, restarting (count={})", st.restarts);
                                match me.spawn_locked(&mut st) {
                                    Ok(()) => {
                                        backoff_secs = (backoff_secs * 2).min(30);
                                        next_retry = Instant::now() + Duration::from_secs(backoff_secs);
                                    }
                                    Err(e) => {
                                        warn!("easytier-core restart failed: {e} (backoff={}s)", backoff_secs);
                                        next_retry = Instant::now() + Duration::from_secs(backoff_secs);
                                        backoff_secs = (backoff_secs * 2).min(30);
                                    }
                                }
                            }
                        }
                        if let Some((cli_path, rpc_port)) = poll_cli {
                            let parsed = tokio::task::spawn_blocking(move || {
                                query_peer_tunnels(&cli_path, rpc_port)
                            })
                            .await
                            .ok()
                            .flatten();
                            if let Some(map) = parsed {
                                if let Ok(mut st) = me.state.lock() {
                                    st.tunnels = map;
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    pub fn apply_peers(&self, peers: &[Peer]) {
        let new_vips: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            st.peers = peers.to_vec();
            if st.child.is_none() {
                return;
            }
            peers
                .iter()
                .filter(|p| !p.virtual_ip.is_empty() && !st.forwarded.contains(&p.virtual_ip))
                .map(|p| p.virtual_ip.clone())
                .collect()
        };

        for vip in new_vips {
            let Some(local_p) = overlay_quic_port(&vip) else {
                continue;
            };
            let mut cmd = Command::new(&self.et_cli);
            cmd.args([
                "--rpc-portal",
                &format!("127.0.0.1:{}", self.rpc_port),
                "port-forward",
                "add",
                "udp",
                &format!("127.0.0.1:{local_p}"),
                &format!("{vip}:{}", self.quic_port),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            if cmd.status().map(|s| s.success()).unwrap_or(false) {
                self.state.lock().unwrap().forwarded.insert(vip.clone());
                info!(
                    "easytier added UDP forward 127.0.0.1:{} -> {}:{}",
                    local_p, vip, self.quic_port
                );
            }
        }
    }

    pub fn stop(&self) {
        let mut st = self.state.lock().unwrap();
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Stops EasyTier and clears launch parameters so the watchdog will not restart it
    /// (used when switching to server-less LAN-only mode or changing relay servers).
    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.params = None;
        st.peers.clear();
        st.forwarded.clear();
        st.tunnels.clear();
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn sibling_exe(name: &str) -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(name);
            if p.exists() {
                return p.to_string_lossy().into_owned();
            }
        }
    }
    if cfg!(windows) {
        if let Ok(pf) = std::env::var("ProgramFiles") {
            return Path::new(&pf)
                .join("UULite")
                .join(name)
                .to_string_lossy()
                .into_owned();
        }
    }
    name.to_string()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DirectCandidates {
    pub v4: Option<std::net::SocketAddr>,
    pub v6: Option<std::net::SocketAddr>,
}

fn conn_lat_us(c: &serde_json::Value) -> u64 {
    c.pointer("/stats/latency_us")
        .and_then(|v| v.as_u64())
        .filter(|&us| us > 0)
        .unwrap_or(u64::MAX)
}

/// Parses `easytier-cli -v peer` JSON output to extract a peer's cleanest direct global unicast
/// IPv6 address (skipping closed tunnels and tunnels with >= 15% loss).
fn parse_peer_direct_ipv6(json_str: &str, overlay_port: u16, quic_port: u16) -> Option<std::net::SocketAddr> {
    if !(30001..=30254).contains(&overlay_port) {
        return None;
    }
    let want_octet = (overlay_port - 30000) as u32;
    let items: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let arr = items.as_array()?;
    for entry in arr {
        let Some(addr_u32) = entry
            .pointer("/route/ipv4_addr/address/addr")
            .and_then(|v| v.as_u64()) else {
            // A coordination-only node can precede the requested peer without an IPv4 address.
            continue;
        };
        if (addr_u32 as u32 & 0xFF) != want_octet {
            continue;
        }
        let Some(conns) = entry.pointer("/peer/conns").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut best: Option<((bool, u8, u64), std::net::SocketAddr)> = None;
        for c in conns {
            if c.get("is_closed").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let loss_rate = c.get("loss_rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if loss_rate >= 0.15 {
                continue;
            }
            let url = c
                .pointer("/tunnel/remote_addr/url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let (is_tcp, rest) = if let Some(r) = url.strip_prefix("udp://[") {
                (0u8, r)
            } else if let Some(r) = url.strip_prefix("tcp://[") {
                (1u8, r)
            } else {
                continue;
            };
            let Some((ip_str, _)) = rest.split_once("]:") else {
                continue;
            };
            let Ok(v6) = ip_str.parse::<std::net::Ipv6Addr>() else {
                continue;
            };
            if !v6.is_loopback() && !v6.is_unspecified() && (v6.segments()[0] & 0xe000) == 0x2000 {
                let score = (loss_rate >= 0.05, is_tcp, conn_lat_us(c));
                let addr = std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                    v6, quic_port, 0, 0,
                ));
                if best.as_ref().map(|b| score < b.0).unwrap_or(true) {
                    best = Some((score, addr));
                }
            }
        }
        if let Some((_, addr)) = best {
            return Some(addr);
        }
    }
    None
}

/// Parses `easytier-cli -v peer` JSON output to extract a peer's cleanest direct IPv4 address
/// (skipping closed tunnels, loopback/unspecified/multicast, and tunnels with >= 15% loss).
fn parse_peer_direct_ipv4(json_str: &str, overlay_port: u16, quic_port: u16) -> Option<std::net::SocketAddr> {
    if !(30001..=30254).contains(&overlay_port) {
        return None;
    }
    let want_octet = (overlay_port - 30000) as u32;
    let items: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let arr = items.as_array()?;
    for entry in arr {
        let Some(addr_u32) = entry
            .pointer("/route/ipv4_addr/address/addr")
            .and_then(|v| v.as_u64()) else {
            continue;
        };
        if (addr_u32 as u32 & 0xFF) != want_octet {
            continue;
        }
        let Some(conns) = entry.pointer("/peer/conns").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut best: Option<((bool, u8, u64), std::net::SocketAddr)> = None;
        for c in conns {
            if c.get("is_closed").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let loss_rate = c.get("loss_rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if loss_rate >= 0.15 {
                continue;
            }
            let url = c
                .pointer("/tunnel/remote_addr/url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let (is_tcp, rest) = if let Some(r) = url.strip_prefix("udp://") {
                (0u8, r)
            } else if let Some(r) = url.strip_prefix("tcp://") {
                (1u8, r)
            } else {
                continue;
            };
            if rest.starts_with('[') {
                continue;
            }
            let Some((ip_str, _)) = rest.rsplit_once(':') else {
                continue;
            };
            let Ok(v4) = ip_str.parse::<std::net::Ipv4Addr>() else {
                continue;
            };
            if !v4.is_loopback() && !v4.is_unspecified() && !v4.is_multicast() {
                let score = (loss_rate >= 0.05, is_tcp, conn_lat_us(c));
                let addr = std::net::SocketAddr::V4(std::net::SocketAddrV4::new(v4, quic_port));
                if best.as_ref().map(|b| score < b.0).unwrap_or(true) {
                    best = Some((score, addr));
                }
            }
        }
        if let Some((_, addr)) = best {
            return Some(addr);
        }
    }
    None
}

/// Queries the local running `easytier-core` RPC (`127.0.0.1:15889`) for the peer's live
/// direct global IPv6 address matching `overlay_port` (`127.0.0.1:300xx`).
#[allow(dead_code)]
pub fn lookup_peer_direct_ipv6(overlay_port: u16, quic_port: u16) -> Option<std::net::SocketAddr> {
    if !(30001..=30254).contains(&overlay_port) {
        return None;
    }
    let cli = sibling_exe("easytier-cli.exe");
    if !Path::new(&cli).is_file() {
        return None;
    }
    let mut cmd = Command::new(cli);
    cmd.args(["-p", "127.0.0.1:15889", "-v", "peer"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_peer_direct_ipv6(&text, overlay_port, quic_port)
}

/// A stalled RPC must not stall a session attempt. The child dies on timeout/cancellation.
pub async fn probe_route_candidates(overlay_port: u16, quic_port: u16) -> (DirectCandidates, Option<PeerTunnelInfo>) {
    let Some(octet) = overlay_port.checked_sub(30000).filter(|v| (1..=254).contains(v)) else {
        return (DirectCandidates::default(), None);
    };
    let mut cmd = tokio::process::Command::new(sibling_exe("easytier-cli.exe"));
    cmd.args(["-p", "127.0.0.1:15889", "-v", "peer"])
        .stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_millis(300), cmd.output()).await else {
        return (DirectCandidates::default(), None);
    };
    if !out.status.success() {
        return (DirectCandidates::default(), None);
    }
    let json = String::from_utf8_lossy(&out.stdout);
    let cands = DirectCandidates {
        v4: parse_peer_direct_ipv4(&json, overlay_port, quic_port),
        v6: parse_peer_direct_ipv6(&json, overlay_port, quic_port),
    };
    (cands, parse_peer_tunnels(&json).remove(&(octet as u8)))
}

/// A stalled RPC must not stall a session attempt. The child dies on timeout/cancellation.
pub async fn probe_route(overlay_port: u16, quic_port: u16) -> (Option<std::net::SocketAddr>, Option<PeerTunnelInfo>) {
    let (cands, tunnel) = probe_route_candidates(overlay_port, quic_port).await;
    (cands.v6.or(cands.v4), tunnel)
}

/// Parses `easytier-cli -v peer` JSON output into a map of peer virtual-IP last octet (`1..=254`)
/// to its active EasyTier underlying transport protocol (`udp6`, `udp`, `quic`, `tcp6`, `tcp`, `relay`)
/// and live tunnel RTT in ms. Prefers UDP/QUIC when multiple active connections exist to the same peer.
pub(crate) fn parse_peer_tunnels(json_str: &str) -> HashMap<u8, PeerTunnelInfo> {
    let mut out = HashMap::new();
    let Ok(items) = serde_json::from_str::<serde_json::Value>(json_str) else {
        return out;
    };
    let Some(arr) = items.as_array() else {
        return out;
    };
    for entry in arr {
        let Some(addr_u32) = entry
            .pointer("/route/ipv4_addr/address/addr")
            .and_then(|v| v.as_u64())
        else {
            continue;
        };
        let octet = (addr_u32 as u32 & 0xFF) as u8;
        if octet == 0 || octet == 255 {
            continue;
        }
        let cost = entry
            .pointer("/route/cost")
            .and_then(|v| v.as_u64())
            .unwrap_or(1);
        let route_lat = entry
            .pointer("/route/path_latency")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32;

        // Rank: lower is better. Treat IPv4 UDP and IPv6 UDP equally and prefer the path
        // with lower measured packet loss (and lower RTT on ties) instead of hard-locking udp6.
        let mut best: Option<((bool, u8, u32), String, u32)> = None;
        if let Some(conns) = entry.pointer("/peer/conns").and_then(|v| v.as_array()) {
            for c in conns {
                if c.get("is_closed").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let ttype = c
                    .pointer("/tunnel/tunnel_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let url = c
                    .pointer("/tunnel/remote_addr/url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let is_v6 = url.contains("://[");
                let loss_bad = c
                    .get("loss_rate")
                    .and_then(|v| v.as_f64())
                    .is_some_and(|r| r >= 0.10);
                let (rank, label) = match (ttype.as_str(), is_v6) {
                    ("udp", false) => (0u8, "udp".to_string()),
                    ("udp", true) => (0u8, "udp6".to_string()),
                    ("quic", false) => (2u8, "quic".to_string()),
                    ("quic", true) => (2u8, "quic6".to_string()),
                    ("wg", _) => (4u8, "wg".to_string()),
                    ("tcp", false) => (5u8, "tcp".to_string()),
                    ("tcp", true) => (5u8, "tcp6".to_string()),
                    ("", _) => continue,
                    (other, _) => (7u8, other.to_string()),
                };
                let lat_ms = c
                    .pointer("/stats/latency_us")
                    .and_then(|v| v.as_u64())
                    .map(|us| ((us + 500) / 1000) as u32)
                    .filter(|&ms| ms > 0)
                    .unwrap_or(route_lat);
                let score = (loss_bad, rank, if lat_ms == 0 { u32::MAX } else { lat_ms });
                if best.as_ref().map(|b| score < b.0).unwrap_or(true) {
                    best = Some((score, label, lat_ms));
                }
            }
        }
        if let Some((_, proto, latency_ms)) = best {
            out.insert(octet, PeerTunnelInfo { proto, latency_ms });
        } else if cost > 1 {
            out.insert(
                octet,
                PeerTunnelInfo {
                    proto: "relay".to_string(),
                    latency_ms: route_lat,
                },
            );
        }
    }
    out
}

fn query_peer_tunnels(cli_path: &str, rpc_port: u16) -> Option<HashMap<u8, PeerTunnelInfo>> {
    if !Path::new(cli_path).is_file() {
        return None;
    }
    let mut cmd = Command::new(cli_path);
    cmd.args(["-p", &format!("127.0.0.1:{rpc_port}"), "-v", "peer"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(parse_peer_tunnels(&text))
}

#[cfg(test)]
mod tests {
    use super::{parse_peer_direct_ipv4, parse_peer_direct_ipv6, parse_peer_tunnels};

    #[test]
    fn test_parse_peer_direct_ipv4_prefers_clean_udp_and_skips_lossy() {
        let sample = r#"[
          {
            "route": { "ipv4_addr": { "address": { "addr": 177217029 } }, "hostname": "DEMO-PC" },
            "peer": {
              "conns": [
                { "is_closed": false, "loss_rate": 0.25, "tunnel": { "remote_addr": { "url": "udp://203.0.113.1:11010" } }, "stats": { "latency_us": 10000 } },
                { "is_closed": false, "loss_rate": 0.0, "tunnel": { "remote_addr": { "url": "udp://127.0.0.1:11010" } }, "stats": { "latency_us": 1000 } },
                { "is_closed": false, "loss_rate": 0.0, "tunnel": { "remote_addr": { "url": "tcp://203.0.113.2:11010" } }, "stats": { "latency_us": 12000 } },
                { "is_closed": false, "loss_rate": 0.0, "tunnel": { "remote_addr": { "url": "udp://198.51.100.8:11010" } }, "stats": { "latency_us": 14000 } },
                { "is_closed": false, "loss_rate": 0.0, "tunnel": { "remote_addr": { "url": "udp://[2001:db8::1]:11010" } }, "stats": { "latency_us": 8000 } }
              ]
            }
          }
        ]"#;
        let found = parse_peer_direct_ipv4(sample, 30005, 48200).expect("should extract clean IPv4");
        assert_eq!(found.to_string(), "198.51.100.8:48200");
    }

    #[test]
    fn test_parse_peer_direct_ipv6_from_easytier_json() {
        let sample = r#"[
          { "route": { "hostname": "coordinator" } },
          {
            "route": { "ipv4_addr": { "address": { "addr": 177217029 } }, "hostname": "DEMO-PC" },
            "peer": {
              "conns": [
                { "is_closed": true, "tunnel": { "remote_addr": { "url": "udp://[2001:db8:1::1]:11010" } } },
                { "is_closed": false, "tunnel": { "remote_addr": { "url": "udp://[fe80::1]:11010" } } },
                { "is_closed": false, "tunnel": { "remote_addr": { "url": "udp://[2001:db8:abcd:1234::16]:11010" } } }
              ]
            }
          }
        ]"#;
        let found = parse_peer_direct_ipv6(sample, 30005, 48200).expect("should extract global IPv6");
        assert_eq!(
            found.to_string(),
            "[2001:db8:abcd:1234::16]:48200"
        );
        assert!(parse_peer_direct_ipv6(sample, 30003, 48200).is_none());
    }

    #[test]
    fn test_parse_peer_tunnels_classifies_udp_tcp_and_relay() {
        let sample = r#"[
          {
            "route": { "ipv4_addr": { "address": { "addr": 177217179 } }, "cost": 1, "path_latency": 255 },
            "peer": {
              "conns": [
                { "is_closed": false, "tunnel": { "tunnel_type": "tcp", "remote_addr": { "url": "tcp://198.51.100.42:64209" } }, "stats": { "latency_us": 255120 } }
              ]
            }
          },
          {
            "route": { "ipv4_addr": { "address": { "addr": 177217266 } }, "cost": 1, "path_latency": 45 },
            "peer": {
              "conns": [
                { "is_closed": false, "tunnel": { "tunnel_type": "tcp", "remote_addr": { "url": "tcp://203.0.113.10:11010" } }, "stats": { "latency_us": 90000 } },
                { "is_closed": false, "tunnel": { "tunnel_type": "udp", "remote_addr": { "url": "udp://[2001:db8:701::1]:11010" } }, "stats": { "latency_us": 45340 } }
              ]
            }
          },
          {
            "route": { "ipv4_addr": { "address": { "addr": 177217034 } }, "cost": 2, "path_latency": 88 },
            "peer": { "conns": [] }
          }
        ]"#;
        let map = parse_peer_tunnels(sample);
        // 177217179 & 0xFF = 155
        let t155 = map.get(&155).expect("peer .155");
        assert_eq!(t155.proto, "tcp");
        assert_eq!(t155.latency_ms, 255);
        // 177217266 & 0xFF = 242 -> prefers udp6 over tcp
        let t242 = map.get(&242).expect("peer .242");
        assert_eq!(t242.proto, "udp6");
        assert_eq!(t242.latency_ms, 45);
        // 177217034 & 0xFF = 10 -> cost 2 with no direct conns => relay
        let t10 = map.get(&10).expect("peer .10");
        assert_eq!(t10.proto, "relay");
        assert_eq!(t10.latency_ms, 88);
    }
}
