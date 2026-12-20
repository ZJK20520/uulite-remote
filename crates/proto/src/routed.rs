//! Unicast confirmation for private addresses advertised by the room roster.
//! A fresh challenge binds the response to the requested device, port and room.
use crate::{Peer, LAN_DISCOVERY_PORT};
use ring::{hmac, rand::{SecureRandom, SystemRandom}};
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::net::UdpSocket;
use tokio::time::{timeout, Duration};

const PREFIX: &[u8] = b"UUL4";
const NONCE_SIZE: usize = 16;

pub fn room_key(room: &str, secret: &str) -> Option<hmac::Key> {
    if secret.trim().is_empty() {
        return None;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let derived = hmac::sign(&key, format!("uulite/lan/4/{room}").as_bytes());
    Some(hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref()))
}

pub use ring::hmac::Key;

fn signature(key: &Key, nonce: &[u8], id: &str, port: u16, reply: bool) -> hmac::Tag {
    let mut mac = hmac::Context::with_key(key);
    mac.update(&[reply as u8]);
    mac.update(nonce);
    mac.update(&port.to_be_bytes());
    mac.update(id.as_bytes());
    mac.sign()
}

pub fn answer(raw: &[u8], key: &Key, id: &str, port: u16) -> Option<hmac::Tag> {
    let packet = raw.strip_prefix(PREFIX)?;
    if id.is_empty() || packet.len() != NONCE_SIZE + 32 {
        return None;
    }
    let (nonce, tag) = packet.split_at(NONCE_SIZE);
    if signature(key, nonce, id, port, false).as_ref() != tag {
        return None;
    }
    Some(signature(key, nonce, id, port, true))
}

fn candidate(peer: &Peer) -> Option<SocketAddrV4> {
    let addr = peer.lan_addr.parse::<SocketAddrV4>().ok()?;
    (peer.online && !peer.id.is_empty() && addr.port() != 0 && addr.ip().is_private()
        && addr.ip().octets()[3] != 255).then_some(addr)
}

async fn confirm(key: &Key, id: &str, addr: SocketAddrV4, discovery_port: u16) -> Option<()> {
    let mut nonce = [0; NONCE_SIZE];
    SystemRandom::new().fill(&mut nonce).ok()?;
    let sig = signature(key, &nonce, id, addr.port(), false);
    let packet = [PREFIX, &nonce, sig.as_ref()].concat();
    let expected = signature(key, &nonce, id, addr.port(), true);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    socket.connect((*addr.ip(), discovery_port)).await.ok()?;
    let mut buf = [0; 64];
    for _ in 0..2 {
        socket.send(&packet).await.ok()?;
        if let Ok(Ok(n)) = timeout(Duration::from_millis(100), socket.recv(&mut buf)).await {
            if &buf[..n] == expected.as_ref() {
                return Some(());
            }
        }
    }
    None
}

pub async fn verify_addresses(peers: &mut [Peer], key: Option<Key>) {
    let mut tasks = tokio::task::JoinSet::new();
    for (i, peer) in peers.iter_mut().enumerate() {
        let addr = candidate(peer);
        peer.lan_addr.clear();
        if let (Some(key), Some(addr)) = (&key, addr) {
            if tasks.len() >= 64 {
                continue;
            }
            let id = peer.id.clone();
            let key = key.clone();
            tasks.spawn(async move {
                confirm(&key, &id, addr, LAN_DISCOVERY_PORT).await?;
                Some((i, addr))
            });
        }
    }
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some((i, addr))) = result {
            peers[i].lan_addr = addr.to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_online_private_candidates_are_probed() {
        let mut peer = Peer {
            id: "desk".into(), name: String::new(), code: String::new(),
            virtual_ip: String::new(), quic_addr: String::new(), ipv6_addr: String::new(),
            online: true, lan_addr: "192.168.192.9:48200".into(),
        };
        assert!(candidate(&peer).is_some());
        peer.online = false;
        assert!(candidate(&peer).is_none());
        peer.online = true;
        for invalid in ["192.168.1.255:48200", "127.0.0.1:48200", "10.1.1.1:0",
                        "example.com:48200", "203.0.113.1:48200"] {
            peer.lan_addr = invalid.into();
            assert!(candidate(&peer).is_none());
        }
    }

    #[tokio::test]
    async fn unicast_retries_after_unrelated_reply() {
        let key = room_key("room", "secret").unwrap();
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = peer.local_addr().unwrap().port();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 48200);
        let responder = async {
            let mut buf = [0; 64];
            for attempt in 0..2 {
                let (n, from) = peer.recv_from(&mut buf).await.unwrap();
                let proof = answer(&buf[..n], &key, "desk", 48200).unwrap();
                let reply: &[u8] = if attempt == 0 { b"unrelated" } else { proof.as_ref() };
                peer.send_to(reply, from).await.unwrap();
            }
        };
        let (verified, response) = tokio::join!(
            confirm(&key, "desk", addr, port), timeout(Duration::from_secs(2), responder)
        );
        assert!(response.is_ok() && verified.is_some());
    }

    #[test]
    fn proof_is_bound_to_device_port_room_and_nonce() {
        let key = room_key("room", "secret").unwrap();
        let nonce = [5; NONCE_SIZE];
        let tag = signature(&key, &nonce, "pc", 48200, false);
        let mut request = [PREFIX, &nonce, tag.as_ref()].concat();
        let reply = answer(&request, &key, "pc", 48200).unwrap();
        assert_ne!(reply.as_ref(), tag.as_ref());
        assert!(answer(&request, &key, "other", 48200).is_none());
        assert!(answer(&request, &key, "pc", 48201).is_none());
        assert!(answer(&request, &room_key("other", "secret").unwrap(), "pc", 48200).is_none());
        request[5] ^= 1;
        assert!(answer(&request, &key, "pc", 48200).is_none());
        assert!(room_key("room", "").is_none());
    }
}
