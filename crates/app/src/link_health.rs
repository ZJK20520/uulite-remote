//! One low-rate report per direction on the already authenticated QUIC session.
//! Never infer downlink quality from a small, successful ping.
use std::{net::SocketAddr, time::{Duration, Instant}};
use quinn::Connection;
use uu_proto::{ControlMsg, write_frame};

// Optional live status on the same datagram channel as the cursor. A codec
// change is confirmed by video frames, this only supplies the encoder backend.
const CODECS: [uu_proto::VideoCodec; 5] = {
    use uu_proto::VideoCodec::*;
    [H264, Hevc, Av1, TileJpeg, Lz4Bgra]
};
const BACKENDS: [uu_proto::EncoderBackend; 5] = {
    use uu_proto::EncoderBackend::*;
    [Nvenc, Amf, QuickSync, MfSoftwareH264, Lz4Fallback]
};

pub fn encoder_report(codec: uu_proto::VideoCodec, backend: uu_proto::EncoderBackend) -> Vec<u8> {
    let c = CODECS.iter().position(|&v| v == codec).unwrap_or(255);
    let b = BACKENDS.iter().position(|&v| v == backend).unwrap_or(255);
    vec![b'U', b'L', b'E', b'1', c as u8, b as u8]
}

pub fn parse_encoder(data: &[u8]) -> Option<(uu_proto::VideoCodec, uu_proto::EncoderBackend)> {
    if data.len() != 6 || !data.starts_with(b"ULE1") { return None; }
    Some((*CODECS.get(data[4] as usize)?, *BACKENDS.get(data[5] as usize)?))
}

#[test]
fn encoder_feedback_is_bounded_and_unambiguous() {
    for codec in CODECS {
        for backend in BACKENDS {
            assert_eq!(parse_encoder(&encoder_report(codec, backend)), Some((codec, backend)));
        }
    }
    assert!(parse_encoder(b"ULE1").is_none());
    assert!(parse_encoder(b"ULE1xx").is_none());
}

const REPORT: &[u8; 4] = b"ULQ1";
const REPLY: &[u8; 4] = b"ULR1";

#[derive(Default, Clone, Copy, Debug)]
pub struct Loss {
    pub packets: u64,
    pub lost: u64,
}

impl Loss {
    pub fn delta(&mut self, stats: &quinn::ConnectionStats) -> Self {
        let current = Self { packets: stats.udp_tx.datagrams, lost: stats.path.lost_packets };
        let diff = Self {
            packets: current.packets.saturating_sub(self.packets),
            lost: current.lost.saturating_sub(self.lost),
        };
        *self = current;
        diff
    }

    pub fn percent(self) -> u64 {
        (self.lost.saturating_mul(100) / self.packets.max(1)).min(100)
    }

    fn bad(self) -> bool {
        self.packets >= 24 && self.lost >= 8 && self.percent() >= 20
    }
}

// Only numeric counters, no user, network addresses, filenames or desktop data.
pub struct Feedback {
    pub tick: u32,
    pub reverse: Loss,
    pub rx: u32,
    pub decoded: u32,
    pub presented: u32,
    pub decode_us: u32,
    pub present_us: u32,
    pub age: u32,
}

fn pack(tag: &[u8; 4], fields: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4 + fields.len() * 4);
    bytes.extend_from_slice(tag);
    for field in fields { bytes.extend_from_slice(&field.to_le_bytes()); }
    bytes
}

fn unpack<const N: usize>(bytes: &[u8], tag: &[u8; 4]) -> Option<[u32; N]> {
    if bytes.len() != 4 + N * 4 || !bytes.starts_with(tag) { return None; }
    let mut fields = [0; N];
    for (field, chunk) in fields.iter_mut().zip(bytes[4..].chunks_exact(4)) {
        *field = u32::from_le_bytes(chunk.try_into().ok()?);
    }
    Some(fields)
}

impl Feedback {
    pub fn bytes(&self) -> Vec<u8> {
        pack(REPORT, &[self.tick, self.reverse.packets as u32, self.reverse.lost as u32,
             self.rx, self.decoded, self.presented, self.decode_us, self.present_us, self.age])
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let [tick, sent, lost, rx, decoded, presented, decode_us, present_us, age] = unpack(bytes, REPORT)?;
        Some(Self { tick, reverse: Loss { packets: sent.into(), lost: lost.into() },
                    rx, decoded, presented, decode_us, present_us, age })
    }

    pub fn reply(&self, forward: Loss) -> Vec<u8> {
        pack(REPLY, &[self.tick, forward.packets as u32, forward.lost as u32])
    }
}

pub fn parse_reply(bytes: &[u8]) -> Option<(u32, Loss)> {
    let [tick, sent, lost] = unpack(bytes, REPLY)?;
    Some((tick, Loss { packets: sent.into(), lost: lost.into() }))
}

#[derive(Default)]
pub struct PathWatch {
    last_tick: u32,
    streak: u8,
}
impl PathWatch {
    // Require repeated evidence plus actual video distress. Receiving/decoding
    // slowly on a healthy transport must never move a session to another path.
    pub fn observe(&mut self, tick: u32, forward: Option<(u32, Loss)>, reverse: Loss,
                   distressed: bool, blocked: bool) -> bool {
        let fresh = forward.filter(|(n, _)| *n > self.last_tick && *n <= tick && tick - *n <= 2);
        if let Some((n, _)) = fresh { self.last_tick = n; }
        let loss = fresh.is_some_and(|(_, sample)| sample.bad()) || reverse.bad();
        let silent = self.last_tick > 0 && tick.saturating_sub(self.last_tick) >= 3;
        if blocked || !distressed || !(loss || silent) {
            self.streak = 0;
        } else {
            self.streak = self.streak.saturating_add(1);
        }
        self.streak >= 2
    }
}

// Use monotonic time and actual receive progress, not timer tick counts or
// declared loss. QUIC can be waiting on PTO with a stale RTT and 0% loss.
pub struct RxSilence {
    received: u64,
    since: Instant,
}

impl RxSilence {
    pub fn new(received: u64, since: Instant) -> Self {
        Self { received, since }
    }

    pub fn observe(&mut self, received: u64, now: Instant) -> Duration {
        if received != self.received {
            *self = Self::new(received, now);
        }
        now.saturating_duration_since(self.since)
    }

    pub fn blackout(&self, now: Instant, bytes: u64, ctrl_ms: u64, video_ms: u64, blocked: bool) -> bool {
        !blocked && bytes > 0 && ctrl_ms >= 4000 && video_ms >= 4000
            && now.saturating_duration_since(self.since) >= Duration::from_secs(4)
    }
}

#[test]
fn blackout_needs_real_silence_after_first_video_and_stops_on_one_packet() {
    let start = Instant::now();
    let mut rx = RxSilence::new(82, start);
    let t = start + Duration::from_secs(4);
    assert_eq!(rx.observe(82, t), Duration::from_secs(4));
    assert!(rx.blackout(t, 1200, 4100, 4100, false));
    assert!(!rx.blackout(t, 0, 4100, 4100, false));
    assert!(!rx.blackout(t, 1200, 800, 60000, false));
    assert!(!rx.blackout(t, 1200, 4100, 250, false));
    assert!(!rx.blackout(t, 1200, 4100, 4100, true));
    assert_eq!(rx.observe(83, t), Duration::ZERO);
    assert!(!rx.blackout(t, 1200, 4100, 4100, false));
}

pub type Prepared = (quinn::Endpoint, Connection, SocketAddr);
#[derive(Default)]
pub struct Switch {
    pub next: Option<Prepared>,
    pub last: Option<Instant>,
}

const ECHO: &[u8; 4] = b"ULP1";
const PROBES: u8 = 12;
const SIZE: usize = 960;

// Same connection is reused for the ordinary Hello after a successful test.
// Only echo bounded datagrams; no capture, credentials or control permissions.
pub async fn echo_probe(conn: &Connection) -> anyhow::Result<(quinn::SendStream, quinn::RecvStream)> {
    let mut budget = PROBES;
    Ok(tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                streams = conn.accept_bi() => return streams,
                dg = conn.read_datagram(), if budget > 0 => {
                    let bytes = dg?;
                    budget -= 1;
                    if bytes.len() == SIZE && bytes.starts_with(ECHO) {
                        let _ = conn.send_datagram(bytes);
                    }
                }
            }
        }
    }).await??)
}

fn acceptable(replies: u32, delay: u64, current: u64) -> bool {
    replies >= 11 && delay <= (current + 15).min(150)
}

pub async fn probe(ep: &quinn::Endpoint, active: &Connection, addr: SocketAddr) -> Option<Connection> {
    let candidate = ep.connect(uu_net::normalize_connect_addr(ep, addr), "uulite-v3.local").ok()?.await.ok()?;
    if !uu_net::route_quality::same_server(active, &candidate) { return None; }
    let (mut send, _recv) = candidate.open_bi().await.ok()?;
    write_frame(&mut send, &ControlMsg::PathProbe).await.ok()?;
    send.finish().ok()?;
    for i in 0..PROBES {
        let mut data = vec![0; SIZE];
        data[..4].copy_from_slice(ECHO);
        data[4] = i;
        candidate.send_datagram(data.into()).ok()?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let until = tokio::time::Instant::now() + Duration::from_millis(220);
    let mut mask = 0u32;
    while let Ok(Ok(bytes)) = tokio::time::timeout_at(until, candidate.read_datagram()).await {
        if bytes.len() == SIZE && bytes.starts_with(ECHO) && bytes[4] < PROBES {
            mask |= 1 << bytes[4];
        }
        if mask.count_ones() == PROBES as u32 { break; }
    }
    let delay = candidate.rtt().as_millis() as u64;
    let current = active.rtt().as_millis() as u64;
    acceptable(mask.count_ones(), delay, current).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn probe_ipv4_from_ipv6_then_reuse_and_reject_other_hosts() {
        tokio::time::timeout(Duration::from_secs(6), async {
            let (host, local) = uu_net::create_quic_endpoint(0).unwrap();
            let (viewer, _) = uu_net::create_quic_endpoint(0).unwrap();
            let (other, other_addr) = uu_net::create_quic_endpoint(0).unwrap();
            let v4: SocketAddr = ([127,0,0,1], local.port()).into();
            let v6: SocketAddr = (std::net::Ipv6Addr::LOCALHOST, local.port()).into();
            let primary = if local.is_ipv6() { v6 } else { v4 };
            let dial = viewer.connect(uu_net::normalize_connect_addr(&viewer, primary), "uulite-v3.local").unwrap();
            let (active, _primary_host) = tokio::join!(dial, async { host.accept().await.unwrap().await.unwrap() });
            let active = active.unwrap();
            let other_v4: SocketAddr = ([127,0,0,1], other_addr.port()).into();
            let (foreign, _) = tokio::join!(probe(&viewer, &active, other_v4),
                async { other.accept().await.unwrap().await });
            assert!(foreign.is_none());
            let service = async {
                let conn = host.accept().await.unwrap().await.unwrap();
                let (_s, mut r) = conn.accept_bi().await.unwrap();
                let request: ControlMsg = uu_proto::read_frame(&mut r).await.unwrap();
                assert!(matches!(request, ControlMsg::PathProbe));
                let (_s, mut r) = echo_probe(&conn).await.unwrap();
                let next: ControlMsg = uu_proto::read_frame(&mut r).await.unwrap();
                assert!(matches!(next, ControlMsg::Ping { ts_us: 17 }));
            };
            let client = async {
                let conn = probe(&viewer, &active, v4).await.unwrap();
                assert!(active.close_reason().is_none());
                let (mut send, _r) = conn.open_bi().await.unwrap();
                write_frame(&mut send, &ControlMsg::Ping { ts_us: 17 }).await.unwrap();
                send.finish().unwrap();
                conn
            };
            let (_, _conn) = tokio::join!(service, client);
        }).await.expect("direct path check timed out");
    }

    #[test]
    fn direction_and_codec() {
        let f = Feedback { tick: 8, reverse: Loss { packets: 94, lost: 48 },
            rx: 43, decoded: 42, presented: 41, decode_us: 432, present_us: 212, age: 55 };
        let bytes = f.bytes();
        assert!(Feedback::parse(&bytes[..39]).is_none());
        assert!(parse_reply(&bytes).is_none());
        let got = Feedback::parse(&bytes).unwrap();
        assert_eq!((got.reverse.percent(), got.presented, got.age), (51, 41, 55));
        let (tick, forward) = parse_reply(&got.reply(Loss { packets: 1000, lost: 950 })).unwrap();
        assert_eq!((tick, forward.percent()), (8, 95));
    }

    #[test]
    fn no_switch_on_jitter_reordered_reports_or_bulk() {
        let mut watch = PathWatch::default();
        let clean = Loss::default();
        let bad = Loss { packets: 500, lost: 260 };
        assert!(!watch.observe(2, Some((1, bad)), clean, true, false));
        assert!(!watch.observe(3, Some((1, bad)), clean, true, false));
        assert!(!watch.observe(4, Some((3, bad)), clean, false, false));
        assert!(!watch.observe(5, Some((4, bad)), clean, true, true));
        assert!(!watch.observe(6, Some((5, bad)), clean, true, false));
        assert!(watch.observe(7, Some((6, bad)), clean, true, false));
        assert!(!watch.observe(8, Some((7, clean)), clean, true, false));
        assert!(!acceptable(8, 30, 48));
        assert!(!acceptable(12, 95, 48));
        assert!(acceptable(12, 51, 48));
    }
}
