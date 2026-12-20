pub mod cc;
pub mod nic;
pub mod wol;
pub mod video_rate;
pub mod route_quality;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use quinn::{
    AckFrequencyConfig, ClientConfig, Endpoint, EndpointConfig, ServerConfig, TransportConfig,
    VarInt,
};
use socket2::{Domain, Protocol, Socket, Type};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tracing::info;

/// Builds a `reqwest::Client` that strictly ignores system/env proxies
/// (`HTTP_PROXY`, `HTTPS_PROXY`, Clash/Mihomo) so signaling never hangs or gets hijacked.
pub fn isolated_http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs))
        .build()?)
}

/// Maps an IPv4 target onto an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) when connecting
/// from a dual-stack `[::]` QUIC endpoint so Winsock2 seamlessly dials IPv4, LAN, EasyTier
/// loopback, and native global IPv6 from a single socket.
pub fn normalize_connect_addr(endpoint: &Endpoint, addr: SocketAddr) -> SocketAddr {
    let ep_is_v6 = endpoint
        .local_addr()
        .map(|a| a.is_ipv6())
        .unwrap_or(false);
    match (ep_is_v6, addr) {
        (true, SocketAddr::V4(v4)) => SocketAddr::V6(SocketAddrV6::new(
            v4.ip().to_ipv6_mapped(),
            v4.port(),
            0,
            0,
        )),
        _ => addr,
    }
}

fn bind_udp_socket_tuned(listen_port: u16) -> Result<std::net::UdpSocket> {
    // Prefer a dual-stack IPv6+IPv4 socket (`[::]:port`, IPV6_V6ONLY=0) with 4MB OS buffers
    // so both native IPv6 P2P and IPv4 LAN/EasyTier work simultaneously without 64KB burst drops.
    let try_v6 = (|| -> Result<std::net::UdpSocket> {
        let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_only_v6(false)?;
        let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
        let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
        let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), listen_port);
        sock.bind(&addr.into())?;
        sock.set_nonblocking(true)?;
        Ok(sock.into())
    })();
    if let Ok(udp) = try_v6 {
        return Ok(udp);
    }
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), listen_port);
    sock.bind(&addr.into())?;
    sock.set_nonblocking(true)?;
    Ok(sock.into())
}

/// Returns `true` if `ip` is a public global unicast IPv6 address (`2000::/3`).
pub fn is_global_unicast_ipv6(ip: Ipv6Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && (ip.segments()[0] & 0xe000) == 0x2000
}

/// Uses a zero-packet OS kernel route lookup (`UdpSocket::connect`) to determine the exact
/// outbound global IPv6 address Windows/OS will stamp on UDP packets sent to `target_v6`
/// (handles Windows RFC 4941 multiple temporary privacy IPv6 addresses accurately in <0.1ms).
pub fn detect_outbound_global_ipv6(target_v6: SocketAddrV6) -> Option<Ipv6Addr> {
    let sock = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)).ok()?;
    sock.connect(SocketAddr::V6(target_v6)).ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V6(local) if is_global_unicast_ipv6(*local.ip()) => Some(*local.ip()),
        _ => None,
    }
}

/// Creates an in-process dual-stack QUIC endpoint (no TUN, no virtual NIC, no routing changes).
/// Binds `[::]:<listen_port>` (IPv4+IPv6 dual-stack, fallback `0.0.0.0`) so incoming/outgoing
/// connections work seamlessly across physical LAN, direct global IPv6 P2P, public IPv4 WAN,
/// and EasyTier overlay links.
pub fn create_quic_endpoint(listen_port: u16) -> Result<(Endpoint, SocketAddr)> {
    let (ep, addr, _punch) = create_quic_endpoint_with_punch(listen_port)?;
    Ok((ep, addr))
}

/// Like `create_quic_endpoint`, and also returns a cloned `std::net::UdpSocket` sharing the
/// exact same bound UDP port so bidirectional IPv6 UDP hole-punch packets (`b"UUPUNCH!"`) can
/// be emitted straight from the QUIC port to open home router IPv6 SPI firewalls.
pub fn create_quic_endpoint_with_punch(
    listen_port: u16,
) -> Result<(Endpoint, SocketAddr, std::net::UdpSocket)> {
    // ring is chosen deliberately for zero-cmake MinGW x64 builds.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cert = rcgen::generate_simple_self_signed(vec!["uulite-v3.local".to_string()])?;
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));

    let mut transport = TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    // Clamp QUIC MTU to 1100 and disable PMTUD probing so even double-encapsulated EasyTier
    // `udp6` packets (1100 + ~136B tunnel/IPv6 overhead = 1236B) stay strictly under the
    // 1280B IPv6 Minimum MTU and never trigger silent cross-ISP IPv6 path drops.
    transport.initial_mtu(1100);
    transport.mtu_discovery_config(None);
    transport.initial_rtt(cc::INITIAL_RTT);
    // Disable UDP GSO packet batching so bursts don't slam EasyTier's userspace smoltcp forwarder
    // or cross-ISP UDP token-bucket policers.
    transport.enable_segmentation_offload(false);
    // ACK every 2nd packet (cuts reverse EasyTier UDP PPS in half vs threshold=0) while capping
    // max ACK delay at 4ms (instead of RFC default 25ms) so interactive clicks/keys stay instant.
    let mut ack_cfg = AckFrequencyConfig::default();
    ack_cfg.ack_eliciting_threshold(VarInt::from_u32(1));
    ack_cfg.max_ack_delay(Some(Duration::from_millis(4)));
    transport.ack_frequency_config(Some(ack_cfg));
    // Real-time delay-sensitive video CC: avoids both BBRv1's 200ms ProbeRTT freeze and CUBIC's
    // 2KB collapse + app_limited recovery trap, keeping P2P video smooth through cross-ISP jitter.
    let mut rt_cc = cc::RealtimeVideoCcConfig::default();
    rt_cc.initial_window(96 * 1024);
    transport.congestion_controller_factory(Arc::new(rt_cc));
    transport.stream_receive_window(VarInt::from_u32(8 * 1024 * 1024));
    transport.receive_window(VarInt::from_u32(16 * 1024 * 1024));
    transport.send_window(16 * 1024 * 1024);
    // Enable QUIC datagrams for zero-HoL-blocking audio & hover mouse packets.
    transport.datagram_receive_buffer_size(Some(2 * 1024 * 1024));
    transport.datagram_send_buffer_size(2 * 1024 * 1024);
    let transport = Arc::new(transport);

    let mut server_cfg = ServerConfig::with_single_cert(vec![cert_der], key_der)?;
    server_cfg.transport_config(transport.clone());

    let client_tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification))
        .with_no_client_auth();
    let mut client_cfg = ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(client_tls)?,
    ));
    client_cfg.transport_config(transport);

    let std_udp = bind_udp_socket_tuned(listen_port)?;
    let punch_sock = std_udp.try_clone()?;
    let runtime = quinn::default_runtime()
        .ok_or_else(|| anyhow::anyhow!("no async runtime available for QUIC endpoint"))?;
    let mut endpoint = Endpoint::new(
        EndpointConfig::default(),
        Some(server_cfg),
        std_udp,
        runtime,
    )?;
    endpoint.set_default_client_config(client_cfg);
    let local_addr = endpoint.local_addr()?;
    info!(
        "uu-net QUIC endpoint bound to {} (dual-stack={}, physical_nic={})",
        local_addr,
        local_addr.is_ipv6(),
        nic::pick_physical_ipv4()
    );
    Ok((endpoint, local_addr, punch_sock))
}

#[derive(Debug)]
struct SkipServerVerification;

impl ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_quic_loopback_ack_freq_and_datagram_roundtrip() {
        let (server_ep, server_addr) = create_quic_endpoint(0).expect("server endpoint");
        let (client_ep, _) = create_quic_endpoint(0).expect("client endpoint");
        let port = server_addr.port();

        // Exercise BOTH IPv4 (127.0.0.1) and native IPv6 ([::1]) against the SAME dual-stack server!
        let mut targets = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)];
        if server_addr.is_ipv6() {
            targets.push(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port));
        }

        for target in targets {
            let sep = server_ep.clone();
            let srv = tokio::spawn(async move {
                let incoming = sep.accept().await.expect("incoming");
                let conn = incoming.await.expect("server conn");
                let (mut s_tx, mut s_rx) = conn.accept_bi().await.expect("accept_bi");
                let mut buf = [0u8; 4];
                s_rx.read_exact(&mut buf).await.expect("read bi");
                assert_eq!(&buf, b"PING");
                s_tx.write_all(b"PONG").await.expect("write bi");
                let dg = conn.read_datagram().await.expect("read_datagram");
                assert_eq!(dg.len(), 10);
                assert_eq!(&dg[..2], b"UM");
                let mut uni = conn.open_uni().await.expect("open_uni");
                uni.write_all(&vec![0x5Au8; 16_384]).await.expect("write uni");
                uni.finish().expect("finish uni");
                conn.closed().await;
            });

            let t0 = std::time::Instant::now();
            let dial = normalize_connect_addr(&client_ep, target);
            let conn = client_ep
                .connect(dial, "uulite-v3.local")
                .expect("connect start")
                .await
                .expect("client conn");
            let (mut c_tx, mut c_rx) = conn.open_bi().await.expect("open_bi");
            c_tx.write_all(b"PING").await.expect("send PING");
            let mut resp = [0u8; 4];
            c_rx.read_exact(&mut resp).await.expect("recv PONG");
            assert_eq!(&resp, b"PONG");

            let mut um = [0u8; 10];
            um[0] = b'U';
            um[1] = b'M';
            um[2..6].copy_from_slice(&0.5f32.to_le_bytes());
            um[6..10].copy_from_slice(&0.5f32.to_le_bytes());
            conn.send_datagram(um.to_vec().into()).expect("send UM");

            let mut uni_rx = conn.accept_uni().await.expect("accept_uni");
            let payload = uni_rx.read_to_end(32_768).await.expect("read uni");
            assert_eq!(payload.len(), 16_384);
            let elapsed_ms = t0.elapsed().as_millis();
            eprintln!("[QUIC-LOOPBACK {target}] handshake+bi+UM+16KB_uni completed in {elapsed_ms}ms");
            conn.close(0u32.into(), b"done");
            let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
        }
    }

    #[tokio::test]
    async fn test_punch_socket_coexists_with_quic_handshake() {
        let (server_ep, server_addr, srv_punch) =
            create_quic_endpoint_with_punch(0).expect("server endpoint");
        let (client_ep, client_addr, cli_punch) =
            create_quic_endpoint_with_punch(0).expect("client endpoint");
        let target = if server_addr.is_ipv6() {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), server_addr.port())
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server_addr.port())
        };
        let cli_target = if client_addr.is_ipv6() {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), client_addr.port())
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), client_addr.port())
        };

        // Fire bidirectional non-QUIC UDP punch datagrams from both QUIC sockets BEFORE handshake.
        let _ = srv_punch.send_to(b"UUPUNCH!", cli_target);
        let _ = cli_punch.send_to(b"UUPUNCH!", target);

        let sep = server_ep.clone();
        let srv = tokio::spawn(async move {
            let incoming = sep.accept().await.expect("incoming");
            let conn = incoming.await.expect("server conn");
            let (mut s_tx, mut s_rx) = conn.accept_bi().await.expect("accept_bi");
            let mut b = [0u8; 2];
            s_rx.read_exact(&mut b).await.expect("read");
            assert_eq!(&b, b"OK");
            s_tx.write_all(b"GO").await.expect("write");
            conn.closed().await;
        });

        let dial = normalize_connect_addr(&client_ep, target);
        let conn = client_ep
            .connect(dial, "uulite-v3.local")
            .expect("connect")
            .await
            .expect("handshake after UDP punch");
        let (mut c_tx, mut c_rx) = conn.open_bi().await.expect("open_bi");
        c_tx.write_all(b"OK").await.expect("write");
        let mut resp = [0u8; 2];
        c_rx.read_exact(&mut resp).await.expect("read");
        assert_eq!(&resp, b"GO");
        conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;

        assert!(is_global_unicast_ipv6("2409:8a1b::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("::1".parse().unwrap()));
    }
}
