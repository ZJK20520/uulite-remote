use std::net::{IpAddr, Ipv4Addr};

/// Keywords identifying virtual/VPN/proxy/tunnel adapters that must NEVER be
/// chosen as the primary physical bind interface for P2P QUIC traffic.
const VIRTUAL_ADAPTER_KEYWORDS: &[&str] = &[
    "tailscale",
    "wintun",
    "clash",
    "mihomo",
    "meta",
    "sing-box",
    "wireguard",
    "tap-windows",
    "openvpn",
    "zerotier",
    "easytier",
    "vethernet",
    "hyper-v",
    "vmware",
    "virtualbox",
    "vboxnet",
    "nordlynx",
    "cloudflare",
    "warp",
    "radmin",
    "hamachi",
    "loopback",
];

/// Returns `true` if `ip` belongs to a known VPN/CGNAT/Clash-FakeIP/link-local
/// range that should be excluded when picking a physical outbound interface.
pub fn is_virtual_or_tunnel_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
        return true;
    }
    // 100.64.0.0/10 — Tailscale / CGNAT virtual overlay
    if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        return true;
    }
    // 198.18.0.0/15 — Clash / Mihomo Fake-IP TUN range
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return true;
    }
    false
}

/// Returns `true` if the adapter name/description looks like a virtual VPN/TUN NIC.
pub fn is_virtual_adapter_name(name_or_desc: &str) -> bool {
    let lower = name_or_desc.to_ascii_lowercase();
    VIRTUAL_ADAPTER_KEYWORDS.iter().any(|k| lower.contains(k))
}

/// Picks the best physical IPv4 address and its 6-byte hardware MAC address.
pub fn pick_physical_ipv4_and_mac() -> (Ipv4Addr, Option<[u8; 6]>) {
    #[cfg(windows)]
    {
        if let Some(pair) = pick_physical_ipv4_and_mac_windows() {
            return pair;
        }
    }
    (Ipv4Addr::UNSPECIFIED, None)
}

/// Picks the best physical IPv4 address on this host, strictly excluding
/// Tailscale, Clash TUN, Wintun, Hyper-V, VMware, and Fake-IP adapters.
/// Falls back to `Ipv4Addr::UNSPECIFIED` (0.0.0.0) if no physical IPv4 is found.
pub fn pick_physical_ipv4() -> Ipv4Addr {
    pick_physical_ipv4_and_mac().0
}

/// Picks the 6-byte MAC address of the primary physical NIC (for Wake-on-LAN).
pub fn pick_physical_mac() -> Option<[u8; 6]> {
    pick_physical_ipv4_and_mac().1
}

/// Formats a 6-byte MAC address as uppercase colon-separated hex (`AA:BB:CC:DD:EE:FF`).
pub fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[cfg(windows)]
fn pick_physical_ipv4_and_mac_windows() -> Option<(Ipv4Addr, Option<[u8; 6]>)> {
    use std::ptr;
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf = vec![0u8; size as usize];
        let mut rc = GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            ptr::null_mut(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut size,
        );
        if rc == ERROR_BUFFER_OVERFLOW {
            buf.resize(size as usize, 0);
            rc = GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                ptr::null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            );
        }
        if rc != 0 {
            return None;
        }

        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let adapter = &*cur;
            if adapter.OperStatus == IfOperStatusUp {
                let desc = wide_ptr_to_string(adapter.Description);
                let friendly = wide_ptr_to_string(adapter.FriendlyName);
                if !is_virtual_adapter_name(&desc) && !is_virtual_adapter_name(&friendly) {
                    let mut ua = adapter.FirstUnicastAddress;
                    while !ua.is_null() {
                        let addr = &*ua;
                        if !addr.Address.lpSockaddr.is_null() {
                            let sin = &*(addr.Address.lpSockaddr as *const SOCKADDR_IN);
                            if sin.sin_family == AF_INET as u16 {
                                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                                if !is_virtual_or_tunnel_ipv4(ip) {
                                    let mac = if adapter.PhysicalAddressLength == 6 {
                                        let mut m = [0u8; 6];
                                        m.copy_from_slice(&adapter.PhysicalAddress[..6]);
                                        if m.iter().any(|&b| b != 0) {
                                            Some(m)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };
                                    return Some((ip, mac));
                                }
                            }
                        }
                        ua = addr.Next;
                    }
                }
            }
            cur = adapter.Next;
        }
        None
    }
}

#[cfg(windows)]
unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 && len < 512 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

pub fn pick_physical_bind_addr(port: u16) -> std::net::SocketAddr {
    std::net::SocketAddr::new(IpAddr::V4(pick_physical_ipv4()), port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filters_tailscale_and_clash_fake_ip() {
        assert!(is_virtual_or_tunnel_ipv4(Ipv4Addr::new(100, 64, 180, 92)));
        assert!(is_virtual_or_tunnel_ipv4(Ipv4Addr::new(100, 103, 190, 57)));
        assert!(is_virtual_or_tunnel_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_virtual_or_tunnel_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_virtual_or_tunnel_ipv4(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(!is_virtual_or_tunnel_ipv4(Ipv4Addr::new(10, 0, 0, 5)));

        assert!(is_virtual_adapter_name("Tailscale Tunnel"));
        assert!(is_virtual_adapter_name("Meta Wintun Adapter"));
        assert!(is_virtual_adapter_name("vEthernet (WSL)"));
        assert!(!is_virtual_adapter_name("Intel(R) Wi-Fi 6E AX211"));
        assert!(!is_virtual_adapter_name("Realtek PCIe 2.5GbE Family Controller"));
    }
}
