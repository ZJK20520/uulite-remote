//! Zero-config LAN UDP broadcast discovery for same-subnet UU Lite peers.
//!
//! Broadcasts a lightweight room-authenticated beacon (never exposing plaintext
//! room secrets) over the physical NIC so devices on the same LAN discover each
//! other even without internet access and connect over raw physical-NIC QUIC
//! (`<lan_ip>:48200`, <1ms RTT) instead of detouring through EasyTier overlay.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{info, warn};
use uu_proto::{connect_code, room_beacon_tag, Peer, LAN_DISCOVERY_PORT};

const BEACON_INTERVAL: Duration = Duration::from_secs(3);
const PEER_TTL: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanBeacon {
    pub v: u8,
    pub tag: String,
    pub id: String,
    pub code: String,
    pub name: String,
    pub quic_port: u16,
}

#[derive(Debug, Clone)]
pub struct LanPeerEntry {
    pub id: String,
    pub code: String,
    pub name: String,
    pub lan_addr: String,
    pub last_seen: Instant,
}

/// Thread-safe registry of currently active same-LAN peers.
pub struct LanDiscovery {
    tag: RwLock<String>,
    key: RwLock<Option<uu_proto::routed::Key>>,
    local_nic: Ipv4Addr,
    entries: RwLock<HashMap<String, LanPeerEntry>>,
}

fn compute_lan_tag(room: &str, secret: &str) -> String {
    if secret.trim().is_empty() {
        String::new()
    } else {
        room_beacon_tag(room, secret)
    }
}

impl LanDiscovery {
    pub fn new(room: &str, secret: &str, local_nic: Ipv4Addr) -> Self {
        Self {
            tag: RwLock::new(compute_lan_tag(room, secret)),
            key: RwLock::new(uu_proto::routed::room_key(room, secret)),
            local_nic,
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Hot-reloads the room authentication tag and clears peers from the previous room.
    /// When `secret` is empty, LAN broadcasting & ingestion are paused so unconfigured
    /// installations never expose themselves or mix with strangers on shared Wi-Fi.
    pub fn update_room(&self, room: &str, secret: &str) {
        *self.key.write().unwrap() = uu_proto::routed::room_key(room, secret);
        let next = compute_lan_tag(room, secret);
        *self.tag.write().unwrap() = next;
        self.entries.write().unwrap().clear();
    }

    pub async fn verify_routes(&self, peers: &mut [Peer]) {
        let key = self.key.read().unwrap().clone();
        uu_proto::routed::verify_addresses(peers, key).await;
    }

    /// Validates an incoming beacon and records the peer if it belongs to the same room.
    pub fn ingest_beacon(
        &self,
        raw: &[u8],
        src_ip: IpAddr,
        self_id: &str,
        self_code: &str,
    ) -> bool {
        let IpAddr::V4(v4) = src_ip else {
            return false;
        };
        if v4.is_loopback() || v4.is_unspecified() || v4 == self.local_nic {
            return false;
        }
        let Ok(b) = serde_json::from_slice::<LanBeacon>(raw) else {
            return false;
        };
        if b.v != 3 || b.id.is_empty() || b.quic_port == 0 {
            return false;
        }
        let cur_tag = self.tag.read().unwrap().clone();
        if cur_tag.is_empty() {
            return false;
        }
        let tag_ok: bool = b.tag.as_bytes().ct_eq(cur_tag.as_bytes()).into();
        if !tag_ok {
            return false;
        }
        if b.id == self_id || (!self_code.is_empty() && b.code.eq_ignore_ascii_case(self_code)) {
            return false;
        }
        let code = if b.code.is_empty() {
            connect_code(&b.id)
        } else {
            b.code
        };
        let lan_addr = format!("{v4}:{}", b.quic_port);
        let key = if !code.is_empty() {
            code.clone()
        } else {
            b.id.clone()
        };
        let mut map = self.entries.write().unwrap();
        let is_new = !map.contains_key(&key);
        map.insert(
            key,
            LanPeerEntry {
                id: b.id,
                code,
                name: b.name,
                lan_addr: lan_addr.clone(),
                last_seen: Instant::now(),
            },
        );
        if is_new {
            info!("lan-discovery: discovered same-LAN peer at {}", lan_addr);
        }
        true
    }

    /// Returns all non-expired LAN peers.
    pub fn snapshot(&self) -> Vec<LanPeerEntry> {
        let now = Instant::now();
        let mut map = self.entries.write().unwrap();
        map.retain(|_, v| now.duration_since(v.last_seen) <= PEER_TTL);
        map.values().cloned().collect()
    }

    /// Merges discovered LAN peers into the signaling peer roster:
    /// - Existing peers gain `lan_addr` and are marked online if reachable on LAN.
    /// - LAN-only peers (e.g. when internet / relay-server is unreachable) are appended.
    pub fn merge_into(&self, peers: &mut Vec<Peer>) {
        let lan = self.snapshot();
        for lp in lan {
            if let Some(existing) = peers.iter_mut().find(|p| {
                p.id == lp.id
                    || (!lp.code.is_empty() && p.code.eq_ignore_ascii_case(&lp.code))
                    || (!lp.name.is_empty() && p.name.eq_ignore_ascii_case(&lp.name))
            }) {
                existing.lan_addr = lp.lan_addr;
                existing.online = true;
            } else {
                peers.push(Peer {
                    id: lp.id,
                    code: lp.code,
                    name: lp.name,
                    virtual_ip: String::new(),
                    quic_addr: lp.lan_addr.clone(),
                    lan_addr: lp.lan_addr,
                    ipv6_addr: String::new(),
                    online: true,
                });
            }
        }
        peers.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// Spawns background UDP beacon broadcaster + listener bound to the physical NIC.
    pub fn spawn(
        self: &Arc<Self>,
        self_info: Arc<dyn Fn() -> (String, String, String) + Send + Sync>,
        quic_port: u16,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let rx_sock = match UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], LAN_DISCOVERY_PORT)))
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    warn!(
                        "lan-discovery: bind 0.0.0.0:{} failed ({e}); LAN listener disabled",
                        LAN_DISCOVERY_PORT
                    );
                    return;
                }
            };
            let _ = rx_sock.set_broadcast(true);

            // Bind sender specifically to the physical NIC IP so Windows doesn't route
            // UDP broadcasts out Clash/Tailscale/WSL virtual adapters.
            let tx_bind = if !me.local_nic.is_unspecified() && !me.local_nic.is_loopback() {
                SocketAddr::V4(SocketAddrV4::new(me.local_nic, 0))
            } else {
                SocketAddr::from(([0, 0, 0, 0], 0))
            };
            let tx_sock = match UdpSocket::bind(tx_bind).await {
                Ok(s) => {
                    let _ = s.set_broadcast(true);
                    Some(s)
                }
                Err(e) => {
                    warn!("lan-discovery: sender bind {} failed ({e})", tx_bind);
                    None
                }
            };

            let mut targets = vec![SocketAddr::from(([255, 255, 255, 255], LAN_DISCOVERY_PORT))];
            if !me.local_nic.is_unspecified() && !me.local_nic.is_loopback() {
                let o = me.local_nic.octets();
                let directed = Ipv4Addr::new(o[0], o[1], o[2], 255);
                targets.push(SocketAddr::V4(SocketAddrV4::new(directed, LAN_DISCOVERY_PORT)));
            }
            info!(
                "lan-discovery: active on udp/{} (physical_nic={}, targets={:?})",
                LAN_DISCOVERY_PORT, me.local_nic, targets
            );

            let mut iv = tokio::time::interval(BEACON_INTERVAL);
            let mut buf = [0u8; 1024];
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { break; }
                    }
                    _ = iv.tick() => {
                        if let Some(ref tx) = tx_sock {
                            let (id, code, name) = self_info();
                            let cur_tag = me.tag.read().unwrap().clone();
                            if !id.is_empty() && !cur_tag.is_empty() {
                                let beacon = LanBeacon {
                                    v: 3,
                                    tag: cur_tag,
                                    id,
                                    code,
                                    name,
                                    quic_port,
                                };
                                if let Ok(bytes) = serde_json::to_vec(&beacon) {
                                    for t in &targets {
                                        let _ = tx.send_to(&bytes, t).await;
                                    }
                                }
                            }
                        }
                    }
                    res = rx_sock.recv_from(&mut buf) => {
                        if let Ok((n, from)) = res {
                            let (sid, scode, _) = self_info();
                            if matches!(from.ip(), IpAddr::V4(ip) if ip.is_private()) {
                                let reply = me.key.read().unwrap().as_ref().and_then(|key| {
                                    uu_proto::routed::answer(&buf[..n], key, &sid, quic_port)
                                });
                                if let Some(tag) = reply {
                                    let _ = rx_sock.send_to(tag.as_ref(), from).await;
                                    continue;
                                }
                            }
                            me.ingest_beacon(&buf[..n], from.ip(), &sid, &scode);
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lan_beacon_auth_and_peer_merge() {
        let local = Ipv4Addr::new(192, 168, 1, 10);
        let disc = LanDiscovery::new("100001", "top-secret", local);

        // Wrong room secret must be rejected.
        let bad = LanBeacon {
            v: 3,
            tag: room_beacon_tag("100001", "wrong-secret"),
            id: "peer-bad".into(),
            code: connect_code("peer-bad"),
            name: "evil".into(),
            quic_port: 48200,
        };
        assert!(!disc.ingest_beacon(
            &serde_json::to_vec(&bad).unwrap(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            "self-id",
            "AAAA-BBBB"
        ));

        // Self IP must be ignored.
        let good_self = LanBeacon {
            v: 3,
            tag: room_beacon_tag("100001", "top-secret"),
            id: "peer-1".into(),
            code: connect_code("peer-1"),
            name: "workstation".into(),
            quic_port: 48200,
        };
        assert!(!disc.ingest_beacon(
            &serde_json::to_vec(&good_self).unwrap(),
            IpAddr::V4(local),
            "self-id",
            "AAAA-BBBB"
        ));

        // Valid LAN peer accepted.
        assert!(disc.ingest_beacon(
            &serde_json::to_vec(&good_self).unwrap(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55)),
            "self-id",
            "AAAA-BBBB"
        ));

        // Merge enriches existing EasyTier peer with direct lan_addr and adds offline-only peers.
        let mut peers = vec![Peer {
            id: "peer-1".into(),
            code: connect_code("peer-1"),
            name: "workstation".into(),
            virtual_ip: "10.144.30.3".into(),
            quic_addr: "127.0.0.1:30003".into(),
            lan_addr: String::new(),
            ipv6_addr: String::new(),
            online: false,
        }];
        disc.merge_into(&mut peers);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].lan_addr, "192.168.1.55:48200");
        assert!(peers[0].online);

        // Offline mode (empty signaling roster) still discovers the LAN peer.
        let mut offline_peers = Vec::new();
        disc.merge_into(&mut offline_peers);
        assert_eq!(offline_peers.len(), 1);
        assert_eq!(offline_peers[0].quic_addr, "192.168.1.55:48200");
        assert_eq!(offline_peers[0].lan_addr, "192.168.1.55:48200");

        // Empty room secret disables LAN discovery completely so unconfigured installs
        // never mix with strangers on shared Wi-Fi.
        let blank = LanDiscovery::new("local", "", local);
        let blank_beacon = LanBeacon {
            v: 3,
            tag: room_beacon_tag("local", ""),
            id: "stranger-1".into(),
            code: connect_code("stranger-1"),
            name: "stranger".into(),
            quic_port: 48200,
        };
        assert!(!blank.ingest_beacon(
            &serde_json::to_vec(&blank_beacon).unwrap(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88)),
            "self-id",
            "AAAA-BBBB"
        ));
        blank.update_room("local", "my-lan-secret");
        let authed_beacon = LanBeacon {
            tag: room_beacon_tag("local", "my-lan-secret"),
            ..blank_beacon
        };
        assert!(blank.ingest_beacon(
            &serde_json::to_vec(&authed_beacon).unwrap(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88)),
            "self-id",
            "AAAA-BBBB"
        ));
    }
}
