use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};

use anyhow::{bail, Result};
use tracing::info;

use crate::nic::pick_physical_ipv4;

/// Parses a MAC address in `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, or `AABBCCDDEEFF` form.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let hex_only: String = s
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    if hex_only.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    for i in 0..6 {
        mac[i] = u8::from_str_radix(&hex_only[i * 2..i * 2 + 2], 16).ok()?;
    }
    if mac.iter().all(|&b| b == 0) {
        return None;
    }
    Some(mac)
}

/// Builds a standard 102-byte Wake-on-LAN magic packet (`6 * 0xFF` + `16 * MAC`).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[..6].fill(0xFF);
    for i in 0..16 {
        pkt[6 + i * 6..6 + (i + 1) * 6].copy_from_slice(&mac);
    }
    pkt
}

/// Broadcasts Wake-on-LAN magic packets via the primary physical IPv4 NIC
/// (avoiding Clash/Tailscale virtual interfaces).
pub fn send_wol(mac_str: &str) -> Result<()> {
    let Some(mac) = parse_mac(mac_str) else {
        bail!("invalid MAC address: {mac_str}");
    };
    let pkt = build_magic_packet(mac);
    let phys_ip = pick_physical_ipv4();
    let bind_ip = if phys_ip.is_unspecified() {
        Ipv4Addr::UNSPECIFIED
    } else {
        phys_ip
    };
    let sock = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(bind_ip, 0)))
        .or_else(|_| UdpSocket::bind("0.0.0.0:0"))?;
    sock.set_broadcast(true)?;

    let mut targets = vec![
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, 9)),
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, 7)),
    ];
    if !phys_ip.is_unspecified() {
        let o = phys_ip.octets();
        let sub = Ipv4Addr::new(o[0], o[1], o[2], 255);
        targets.push(SocketAddr::V4(SocketAddrV4::new(sub, 9)));
        targets.push(SocketAddr::V4(SocketAddrV4::new(sub, 7)));
    }
    let mut sent = 0usize;
    for t in &targets {
        if sock.send_to(&pkt, t).is_ok() {
            sent += 1;
        }
    }
    if sent == 0 {
        bail!("failed to broadcast WoL magic packet");
    }
    info!(
        "wol: broadcast magic packet for {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} via {} ({} targets)",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], bind_ip, sent
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wol_magic_packet_and_mac_parsing() {
        let mac = parse_mac("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(parse_mac("AA-BB-CC-DD-EE-FF"), Some(mac));
        assert_eq!(parse_mac("aabbccddeeff"), Some(mac));
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac("bad"), None);

        let pkt = build_magic_packet(mac);
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..6 + (i + 1) * 6], &mac);
        }
    }
}
