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

const SAMPLE_INTERVAL: Duration = Duration::from_millis(12);
const SAMPLE_PACKETS: usize = 8;
const RTT_MARGIN_MS: u64 = 12;

pub struct RouteQuality {
    delay_ms: u64,
    loss_signals: u64,
    ack_batches: u64,
}

/// Samples transport ACKs before the application's Hello. Datagrams carry
/// padding only, so the peer needs no new application message handler.
/// This small sample provides comparative signals, not a loss-rate estimate.
pub async fn sample(conn: &quinn::Connection) -> RouteQuality {
    let initial = conn.stats();
    let mut min_rtt = conn.rtt();
    let mut max_rtt = min_rtt;
    let mut last_acks = initial.frame_rx.acks;
    let probe_size = conn.max_datagram_size().unwrap_or(0).min(960);
    for i in 0..SAMPLE_PACKETS {
        if probe_size > 0 && conn.send_datagram(vec![0; probe_size].into()).is_err() {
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
    tokio::time::sleep(conn.rtt().clamp(Duration::from_millis(20), Duration::from_millis(105))).await;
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
    }
}

pub fn prefer_native(native: &RouteQuality, overlay: &RouteQuality) -> bool {
    if native.ack_batches < 2 {
        return false;
    }
    let faster = native.delay_ms.saturating_add(RTT_MARGIN_MS) <= overlay.delay_ms;
    let comparable = native.delay_ms <= overlay.delay_ms.saturating_add(RTT_MARGIN_MS);
    let lower_loss = overlay.ack_batches >= 2
        && native.loss_signals.saturating_add(2) <= overlay.loss_signals;
    let no_higher_loss = overlay.ack_batches >= 2 && native.loss_signals <= overlay.loss_signals;
    faster && no_higher_loss || comparable && lower_loss
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(delay_ms: u64, loss_signals: u64, ack_batches: u64) -> RouteQuality {
        RouteQuality { delay_ms, loss_signals, ack_batches }
    }

    #[test]
    fn switches_only_with_evidence_of_a_better_path() {
        assert!(prefer_native(&path(65, 0, 4), &path(95, 1, 4)));
        assert!(prefer_native(&path(95, 0, 4), &path(95, 2, 4)));
        assert!(!prefer_native(&path(94, 0, 4), &path(95, 0, 4)));
        assert!(!prefer_native(&path(68, 2, 4), &path(95, 0, 4)));
        assert!(!prefer_native(&path(65, 0, 1), &path(95, 2, 4)));
    }
}
