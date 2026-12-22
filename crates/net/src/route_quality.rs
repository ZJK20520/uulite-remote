use std::time::Duration;

/// Each host endpoint generates one ephemeral TLS identity. Require a
/// matching leaf for a warm alternate before sending session credentials.
pub fn same_server(a: &quinn::Connection, b: &quinn::Connection) -> bool {
    fn identity(c: &quinn::Connection) -> Option<Vec<rustls::pki_types::CertificateDer<'static>>> {
        let certs = c.peer_identity()?.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>().ok()?;
        (!certs.is_empty()).then_some(*certs)
    }
    matches!((identity(a), identity(b)), (Some(a), Some(b)) if a[0] == b[0])
}

const SAMPLE_INTERVAL: Duration = Duration::from_millis(8);
const SAMPLE_PACKETS: usize = 18;
const RTT_MARGIN_MS: u64 = 12;
const LOSS_PENALTY_PER_PCT_MS: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteQuality {
    pub delay_ms: u64,
    pub loss_signals: u64,
    pub ack_batches: u64,
    pub sent: u64,
}

impl RouteQuality {
    /// Loss percentage estimated from transport loss signals over probe datagrams sent.
    pub fn loss_pct(&self) -> u64 {
        let denom = self.sent.max(1);
        self.loss_signals.saturating_mul(100) / denom
    }

    /// Unified lower-is-better route score combining delay/jitter (ms) and packet-loss penalty.
    /// Every 1% loss adds 15ms of equivalent cost so a clean IPv4 path decisively beats a lossy IPv6 path.
    pub fn score(&self) -> u64 {
        self.delay_ms
            .saturating_add(self.loss_pct().saturating_mul(LOSS_PENALTY_PER_PCT_MS))
    }
}

/// Samples transport ACKs before the application's Hello. Datagrams carry
/// padding only, so the peer needs no new application message handler.
pub async fn sample(conn: &quinn::Connection) -> RouteQuality {
    let initial = conn.stats();
    let mut min_rtt = conn.rtt();
    let mut max_rtt = min_rtt;
    let mut last_acks = initial.frame_rx.acks;
    let probe_size = conn.max_datagram_size().unwrap_or(0).min(960);
    let mut sent = 0u64;
    for i in 0..SAMPLE_PACKETS {
        if probe_size > 0 && conn.send_datagram(vec![0; probe_size].into()).is_ok() {
            sent = sent.saturating_add(1);
        } else {
            break;
        }
        if i + 1 < SAMPLE_PACKETS {
            tokio::time::sleep(SAMPLE_INTERVAL).await;
        }
        let acks = conn.stats().frame_rx.acks;
        if acks > last_acks {
            last_acks = acks;
            min_rtt = min_rtt.min(conn.rtt());
            max_rtt = max_rtt.max(conn.rtt());
        }
    }
    // Let late ACKs and packet-threshold loss detection cover the probe train.
    tokio::time::sleep(conn.rtt().clamp(Duration::from_millis(25), Duration::from_millis(120))).await;
    let stats = conn.stats();
    if stats.frame_rx.acks > last_acks {
        min_rtt = min_rtt.min(conn.rtt());
        max_rtt = max_rtt.max(conn.rtt());
    }
    let jitter_ms = max_rtt.saturating_sub(min_rtt).as_millis() as u64;
    RouteQuality {
        delay_ms: (conn.rtt().as_millis() as u64).saturating_add(jitter_ms.saturating_mul(2)),
        loss_signals: stats.path.lost_packets.saturating_sub(initial.path.lost_packets),
        ack_batches: stats.frame_rx.acks.saturating_sub(initial.frame_rx.acks),
        sent: sent.max(1),
    }
}

/// Returns true when `candidate` is meaningfully better than `current`
/// (symmetric comparison usable across IPv4 direct, IPv6 direct, and overlay).
pub fn is_better(candidate: &RouteQuality, current: &RouteQuality) -> bool {
    if candidate.ack_batches < 2 {
        return false;
    }
    if current.ack_batches < 2 {
        return true;
    }
    candidate.score().saturating_add(RTT_MARGIN_MS) <= current.score()
}

/// Prefers native over overlay when native delivers ACKs and either scores
/// meaningfully lower (loss-adjusted) or ties within the RTT margin without higher loss.
pub fn prefer_native(native: &RouteQuality, overlay: &RouteQuality) -> bool {
    if native.ack_batches < 2 {
        return false;
    }
    if overlay.ack_batches < 2 {
        return true;
    }
    if native.loss_signals.saturating_add(2) <= overlay.loss_signals
        && native.delay_ms <= overlay.delay_ms.saturating_add(RTT_MARGIN_MS.saturating_mul(2))
    {
        return true;
    }
    if overlay.loss_signals.saturating_add(2) <= native.loss_signals {
        return false;
    }
    let faster = native.delay_ms.saturating_add(RTT_MARGIN_MS) <= overlay.delay_ms;
    let comparable = native.delay_ms <= overlay.delay_ms.saturating_add(RTT_MARGIN_MS);
    let lower_loss = native.loss_signals.saturating_add(2) <= overlay.loss_signals;
    let no_higher_loss = native.loss_signals <= overlay.loss_signals;
    (faster && no_higher_loss) || (comparable && lower_loss) || is_better(native, overlay)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(delay_ms: u64, loss_signals: u64, ack_batches: u64) -> RouteQuality {
        RouteQuality {
            delay_ms,
            loss_signals,
            ack_batches,
            sent: SAMPLE_PACKETS as u64,
        }
    }

    #[test]
    fn switches_only_with_evidence_of_a_better_path() {
        assert!(prefer_native(&path(65, 0, 4), &path(95, 1, 4)));
        assert!(prefer_native(&path(95, 0, 4), &path(95, 2, 4)));
        assert!(!prefer_native(&path(94, 0, 4), &path(95, 0, 4)));
        assert!(!prefer_native(&path(68, 2, 4), &path(95, 0, 4)));
        assert!(!prefer_native(&path(65, 0, 1), &path(95, 2, 4)));
    }

    #[test]
    fn clean_ipv4_beats_lossy_lower_rtt_ipv6() {
        let lossy_v6 = path(28, 4, 6); // ~22% loss
        let clean_v4 = path(45, 0, 6); // 0% loss
        assert!(!prefer_native(&lossy_v6, &clean_v4));
        assert!(is_better(&clean_v4, &lossy_v6));
        assert!(!is_better(&lossy_v6, &clean_v4));
    }

    #[test]
    fn symmetric_score_prefers_clean_and_fast() {
        let fast_clean = path(14, 0, 6);
        let slow_clean = path(32, 0, 6);
        let fast_lossy = path(14, 3, 6);
        assert!(is_better(&fast_clean, &slow_clean));
        assert!(!is_better(&slow_clean, &fast_clean));
        assert!(is_better(&slow_clean, &fast_lossy));
        assert!(!is_better(&fast_lossy, &slow_clean));
    }
}
