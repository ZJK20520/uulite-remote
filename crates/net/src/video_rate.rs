/// Limit the initial IDR burst on an unmeasured WAN. The encoder choice is
/// only known after opening the capture pipeline. Never rebuild QSV or
/// reduce the high-FPS game pacer's starting budget.
pub fn startup_kbps(target: u32, fps: u32, probe_wan: bool, dynamic_hw: bool) -> u32 {
    if probe_wan && dynamic_hw && fps <= 60 {
        target.min(4_800)
    } else {
        target
    }
}

/// A sudden drop in available bandwidth can exhaust the frame credits before
/// the next 500 ms ABR sample. Check twice, without changing the normal clock
/// on healthy paths. No per-frame stats call or extra timer.
#[derive(Default)]
pub struct BurstGuard {
    checked: u8,
    samples: u8,
    remaining: u8,
    quiet: u8,
    severe: u8,
    persistent_loss: u8,
    payload: u32,
    stable: u8,
}

impl BurstGuard {
    const HOLD: u8 = 24;

    pub fn sample_due(&mut self, elapsed_ms: u64, losses: impl FnOnce() -> (u64, u64)) -> bool {
        let checkpoint = (elapsed_ms >= 150) as u8 + (elapsed_ms >= 320) as u8;
        if self.severe != 0 || checkpoint <= self.checked {
            return false;
        }
        self.checked = checkpoint;
        let (sent, lost) = losses();
        sent >= 64 && lost >= 24 && lost.saturating_mul(100) >= sent.saturating_mul(30)
    }

    /// Collapse of a shallow queue looks like random loss. On the first
    /// sample, cut the total wire load before adding more parity. If losses
    /// persist at the reduced rate the regular high-loss FEC takes over.
    pub fn observe(&mut self, sent: u64, lost: u64, ms: u64, fps: u32, fec: u32) -> u32 {
        self.checked = 0;
        self.samples = self.samples.saturating_add(1);
        let valid = sent >= 48_000 && lost < sent && ms <= 1_000;
        let loss = lost.saturating_mul(100) / sent.max(1);
        // Enter before the first parity burst on marginal links, even when
        // retransmission kept RTT flat and loss is below the collapse threshold.
        let burst = valid && (loss >= 30
            || (self.remaining == 0 && fec >= 4 && loss >= 3 && fps <= 60));
        self.severe = if valid && loss >= 30 {
            self.severe.saturating_add(1)
        } else {
            0
        };
        // Two consecutive collapses despite the rate cut suggest loss
        // independent of load. Keep the normal high parity and rate cap
        // through short dips in loss rather than alternating every sample.
        self.persistent_loss = if self.severe >= 2 {
            8
        } else {
            self.persistent_loss.saturating_sub(1)
        };
        if burst {
            self.remaining = Self::HOLD;
            self.quiet = 0;
            self.stable = 0;
            let delivered = (sent - lost).saturating_mul(8) / ms.max(1);
            let share = if fps >= 90 { 30 } else if loss >= 30 { 41 } else { 48 };
            self.payload = (delivered.saturating_mul(share) / 100).clamp(800, 60_000) as u32;
        } else if self.remaining > 0 {
            self.remaining = self.remaining.saturating_sub(1);
            if valid && loss >= 2 && self.remaining > 0 {
                self.remaining = self.remaining.max(10);
            }
        }
        if self.remaining == 0 || self.persistent_loss > 0 {
            return fec;
        }
        if self.severe == 1 && self.payload <= 1_200 {
            return fec;
        }
        if burst || loss <= 12 {
            fec.min(6)
        } else {
            fec
        }
    }

    pub fn startup_probe(&self, live: u32, tx: u32, loss: u64, busy: bool) -> Option<u32> {
        if self.samples > 4 || self.remaining > 0 || busy || loss > 1 || tx < live / 2
            || live >= 14_000
        {
            return None;
        }
        Some((live + live / 2).min(14_000))
    }

    /// Probe in small steps during recovery. Do not keep applying the
    /// previous collapse's FEC cost once the loss has cleared.
    pub fn budget(&mut self, live: u32, tx: u32, loss: u64, busy: bool) -> Option<u32> {
        if self.remaining == 0 || self.persistent_loss > 0 {
            return None;
        }
        if self.remaining == Self::HOLD {
            return Some(self.payload.min(live));
        }
        if busy || loss > 4 || tx < live.saturating_mul(65) / 100 {
            self.stable = 0;
            self.quiet = 0;
            return Some(if loss > 4 { live.min(self.payload) } else { live });
        }
        self.stable = self.stable.saturating_add(1);
        self.quiet = if loss == 0 { self.quiet.saturating_add(1) } else { 0 };
        // Recover quickly from an underestimate. Near the measured capacity
        // leave room for keyframes, probes and bursts of three lost packets.
        let interval = if live < self.payload || self.quiet >= 4 { 2 } else { 8 };
        if self.stable >= interval {
            self.stable = 0;
            let step = if live < self.payload { 300 } else if self.quiet >= 4 {
                (live / 8).clamp(200, 450)
            } else {
                (live / 20).clamp(80, 200)
            };
            let next = live.saturating_add(step);
            if self.quiet >= 4 {
                return Some(next);
            }
            // Don't undo a successful probe on one small loss. Reopen
            // headroom slowly if light random loss never goes away.
            let ceiling = self.payload.saturating_mul(115) / 100;
            if live >= ceiling {
                self.payload = self.payload.saturating_add(step / 2);
            }
            return Some(next.min(ceiling).max(live));
        }
        Some(live)
    }
}

/// Holds the encoder below the estimated payload capacity during sustained WAN
/// loss. A few clean samples release the cap while the normal ABR ramps back up.
#[derive(Default)]
pub struct WeakLink {
    bad_windows: u8,
    clean_windows: u8,
    limited: bool,
    // A shallow ISP queue can discard packets without reducing cwnd or raising RTT.
    delivery_cap: Option<u32>,
    mild_ticks: u8,
    probe_ticks: u8,
}

impl WeakLink {
    pub fn observe(&mut self, baseline_rtt_ms: u64, loss_pct: u64, lost: u64, credit_wait: bool) {
        // Repeated losses below 4% can still stall most multi-packet frames
        // on a reliable stream. Ignore sparse traffic and isolated losses.
        self.mild_ticks = if baseline_rtt_ms >= 18 && lost >= 3 {
            self.mild_ticks.saturating_add(1)
        } else {
            0
        };
        // A residual 4-6% random loss may never reach the clean threshold.
        // Probe gently once the high-loss burst has subsided.
        self.probe_ticks = if self.limited && !credit_wait && loss_pct <= 6 {
            self.probe_ticks.saturating_add(1)
        } else {
            0
        };
        let weak = baseline_rtt_ms >= 18 && (loss_pct >= 7 && lost >= 4 || credit_wait);
        if weak {
            self.bad_windows = self.bad_windows.saturating_add(1);
            self.clean_windows = 0;
            self.limited |= self.bad_windows >= 2 || loss_pct >= 10 && lost >= 8;
        } else {
            self.bad_windows = 0;
            if loss_pct <= 3 {
                self.clean_windows = self.clean_windows.saturating_add(1);
                if self.clean_windows >= 6 {
                    self.limited = false;
                    self.delivery_cap = None;
                }
            } else {
                self.clean_windows = 0;
            }
        }
    }

    pub fn sustained_drops(&self) -> bool {
        self.mild_ticks >= 2
    }

    /// The ordinary ABR cannot probe while the loss ceiling is holding.
    /// Only probe on real video demand, below the current FEC-adjusted budget.
    pub fn recovery_probe(&mut self, kbps: u32, tx_kbps: u32, busy: bool) -> Option<u32> {
        if !self.limited || busy || tx_kbps < kbps.saturating_mul(65) / 100 {
            self.probe_ticks = 0;
            return None;
        }
        if self.probe_ticks < 4 {
            return None;
        }
        self.probe_ticks = 0;
        let next = kbps.saturating_add((kbps / 8).clamp(150, 500));
        if let Some(cap) = &mut self.delivery_cap {
            *cap = (*cap).max(next);
        }
        Some(next)
    }

    /// One sample per ABR interval. Estimate capacity only on a substantial
    /// collapse. The QUIC loss counter can refer to the preceding interval,
    /// so never infer a zero-capacity path from a delayed loss report.
    pub fn observe_delivery(
        &mut self,
        sent_bytes: u64,
        lost_bytes: u64,
        elapsed_ms: u64,
        video_kbps: u32,
        parity_pct: u64,
    ) {
        if !self.limited || self.bad_windows == 0 || sent_bytes < 64 * 1024
            || lost_bytes >= sent_bytes || elapsed_ms > 1_000
        {
            return;
        }
        let loss = lost_bytes.saturating_mul(100) / sent_bytes;
        if loss < 30 {
            return;
        }
        let delivered = (sent_bytes - lost_bytes).saturating_mul(8) / elapsed_ms.max(1);
        let estimate = delivered.saturating_mul(85) / (100 + parity_pct.min(1_000));
        // Do not ratchet down on a static desktop or a single late ACK burst.
        let bound = (estimate.clamp(800, 60_000) as u32)
            .max(video_kbps / 2)
            .min(video_kbps);
        self.delivery_cap = Some(self.delivery_cap.unwrap_or(bound).min(bound));
    }

    /// Repeated light packet loss keeps the congestion window small even when
    /// the RTT stays flat. Leave room for parity before the send queue fills.
    pub fn light_fec_ceiling(window_bytes: u64, rtt_ms: u64, parity_pct: u64) -> u32 {
        let wire_kbps = window_bytes.saturating_mul(8) / rtt_ms.max(1);
        (wire_kbps.saturating_mul(80) / (100 + parity_pct.min(1_000)))
            .clamp(800, 60_000) as u32
    }

    pub fn ceiling(&self, window_bytes: u64, rtt_ms: u64, parity_pct: u64) -> Option<u32> {
        if !self.limited {
            return None;
        }
        // Convert in-flight bytes per RTT to kbps. Reserve wire bandwidth
        // for FEC, contention and short bursts from encoder keyframes.
        let wire_kbps = window_bytes.saturating_mul(8) / rtt_ms.max(1);
        let video_kbps = wire_kbps.saturating_mul(50) / (100 + parity_pct.min(1_000));
        Some((video_kbps.clamp(800, 60_000) as u32).min(self.delivery_cap.unwrap_or(u32::MAX)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_preserves_local_high_fps_and_non_dynamic_encoders() {
        assert_eq!(startup_kbps(14_000, 60, true, true), 4_800);
        assert_eq!(startup_kbps(2_000, 60, true, true), 2_000);
        assert_eq!(startup_kbps(14_000, 120, true, true), 14_000);
        assert_eq!(startup_kbps(14_000, 60, true, false), 14_000);
        assert_eq!(startup_kbps(35_000, 60, false, true), 35_000);
        let mut guard = BurstGuard::default();
        for (live, target) in [(4800, 7200), (7200, 10800), (10800, 14000)] {
            assert_eq!(guard.observe(300_000, 0, 500, 60, 0), 0);
            assert_eq!(guard.budget(live, live, 0, false), None);
            assert_eq!(guard.startup_probe(live, live, 0, false), Some(target));
            assert_eq!(guard.startup_probe(live, live, 0, true), None);
        }
    }

    #[test]
    fn early_sampling_ignores_sparse_loss_and_runs_at_most_twice() {
        let mut guard = BurstGuard::default();
        assert!(!guard.sample_due(149, || unreachable!()));
        assert!(!guard.sample_due(150, || (30, 25)));
        assert!(!guard.sample_due(310, || unreachable!()));
        assert!(guard.sample_due(320, || (200, 67)));
        assert!(!guard.sample_due(400, || unreachable!()));
        assert_eq!(guard.observe(600_000, 300_000, 500, 60, 28), 6);
        assert_eq!(guard.budget(14_000, 10_000, 50, false), Some(1_968));
        assert!(!guard.sample_due(320, || unreachable!()));
        assert_eq!(guard.observe(600_000, 300_000, 500, 60, 28), 28);
        assert_eq!(guard.budget(1968, 1600, 50, false), None);
        assert_eq!(guard.observe(200_000, 10_000, 500, 60, 18), 18);
        assert_eq!(guard.budget(1600, 1500, 5, false), None);
    }

    #[test]
    fn stale_loss_and_idle_scenes_do_not_push_bitrate_down() {
        let mut guard = BurstGuard::default();
        for (sent, lost, ms) in [(100_000, 120_000, 500), (200_000, 140_000, 2000),
                                 (8_000, 5_000, 500)] {
            assert_eq!(guard.observe(sent, lost, ms, 60, 6), 6);
            assert_eq!(guard.budget(5000, 500, 5, false), None);
        }
        guard.observe(300_000, 15_000, 500, 60, 6);
        for _ in 0..8 {
            guard.observe(100_000, 1_000, 500, 60, 4);
            assert_eq!(guard.budget(2900, 300, 1, false), Some(2900));
        }
        for _ in 0..24 {
            guard.observe(300_000, 0, 500, 60, 0);
        }
        assert_eq!(guard.budget(2900, 2800, 0, false), None);
    }

    #[test]
    fn light_fec_leaves_headroom_and_preserves_the_high_rate_ceiling() {
        assert_eq!(WeakLink::light_fec_ceiling(96 * 1024, 43, 25), 11704);
        assert_eq!(WeakLink::light_fec_ceiling(512 * 1024, 43, 25), 60_000);
        assert_eq!(WeakLink::light_fec_ceiling(1024, 180, 25), 800);
    }

    #[test]
    fn flat_rtt_collapse_stays_below_delivery_rate_until_clean() {
        let mut link = WeakLink::default();
        link.observe(42, 46, 273, false);
        link.observe_delivery(600_000, 276_000, 500, 14_000, 200);
        assert_eq!(link.ceiling(96 * 1024, 43, 200), Some(3048));
        link.observe(42, 61, 476, false);
        link.observe_delivery(800_000, 480_000, 500, 3048, 200);
        assert_eq!(link.ceiling(96 * 1024, 43, 200), Some(1524));
        for _ in 0..5 {
            link.observe(42, 2, 12, false);
            assert_eq!(link.ceiling(96 * 1024, 43, 30), Some(1524));
        }
        link.observe(42, 0, 0, false);
        assert_eq!(link.ceiling(96 * 1024, 43, 30), None);
    }

    #[test]
    fn residual_loss_probes_only_when_active_and_uncongested() {
        let mut link = WeakLink::default();
        link.observe(42, 60, 120, false);
        link.observe_delivery(800_000, 480_000, 500, 3048, 200);
        for _ in 0..8 {
            link.observe(42, 5, 15, false);
            assert_eq!(link.recovery_probe(1524, 100, false), None);
        }
        for _ in 0..3 {
            link.observe(42, 5, 15, false);
            assert_eq!(link.recovery_probe(1524, 1410, false), None);
        }
        link.observe(42, 5, 15, false);
        assert_eq!(link.recovery_probe(1524, 1410, false), Some(1714));
        assert_eq!(link.ceiling(96 * 1024, 43, 200), Some(1714));
        for _ in 0..5 {
            link.observe(42, 5, 15, false);
            assert_eq!(link.recovery_probe(1714, 1700, true), None);
        }
    }

    #[test]
    fn brief_loss_lan_and_delayed_reports_do_not_set_a_delivery_cap() {
        for base in [4, 42, 85] {
            let mut link = WeakLink::default();
            for _ in 0..20 {
                link.observe(base, 0, 0, false);
                assert!(!link.sustained_drops());
                assert_eq!(link.ceiling(96 * 1024, base, 0), None);
            }
            link.observe(base, 2, 8, false);
            assert!(!link.sustained_drops());
            link.observe(base, 1, 4, false);
            assert_eq!(link.sustained_drops(), base >= 18);
            link.observe(base, 0, 0, false);
            assert!(!link.sustained_drops());
            link.observe(base, 55, 120, false);
            let before = link.ceiling(96 * 1024, base, 50);
            link.observe_delivery(500_000, 510_000, 500, 10_000, 100);
            link.observe_delivery(500_000, 250_000, 3_500, 10_000, 100);
            assert_eq!(link.ceiling(96 * 1024, base, 50), before);
            if base < 18 {
                assert_eq!(before, None);
            }
        }
    }

    #[test]
    fn sustained_loss_holds_a_fec_adjusted_ceiling_until_the_path_recovers() {
        let mut link = WeakLink::default();
        link.observe(95, 8, 7, false);
        assert_eq!(link.ceiling(80 * 1024, 95, 55), None);
        link.observe(95, 8, 7, false);
        let budget = link.ceiling(80 * 1024, 95, 55).unwrap();
        assert!((2_200..2_300).contains(&budget));
        assert!(link.ceiling(80 * 1024, 95, 80).unwrap() < budget);
        for _ in 0..5 {
            link.observe(95, 0, 0, false);
            assert_eq!(link.ceiling(80 * 1024, 95, 55), Some(budget));
        }
        link.observe(95, 0, 0, false);
        assert_eq!(link.ceiling(80 * 1024, 95, 55), None);
        link.observe(95, 11, 20, false);
        assert_eq!(link.ceiling(80 * 1024, 95, 55), Some(budget));
    }
}

/// Additional tail only when newer cumulative ACKs have stopped.
/// With normal frame delivery each new ACK cancels the previous timer.
pub fn ack_retry_ms(retry: usize) -> Option<u64> {
    [42, 72, 122].get(retry).copied()
}

/// An exhausted credit window is also a gate on capture. Check *before*
/// waiting for the next frame. Do not shorten the normal deadline unless
/// QUIC actually declared a burst lost during this interval.
pub fn credit_deadlines(rtt_ms: u64) -> (u64, u64) {
    let rtt = rtt_ms.min(400);
    // Allow a previous keyframe request and the replacement frame to
    // cross the link (the peer retries after 260 ms on a 48 ms path).
    ((rtt * 3 + 150).clamp(300, 600), (rtt * 4 + 450).clamp(650, 1200))
}

/// A keyframe encoded at the pre-outage rate can consume several hundred
/// milliseconds of the remaining uplink. Cut *before* reopening credit.
pub fn rescue_rate(live: u32, fps: u32, sent: u64, lost: u64) -> u32 {
    if fps <= 60 && lost >= 32 && lost.saturating_mul(2) >= sent {
        live.min(2000)
    } else {
        live
    }
}

pub fn severe_burst(sent: u64, lost: u64) -> bool {
    lost >= 12 && lost.saturating_mul(100) >= sent.saturating_mul(30)
}

/// After a collapse, require multiple clean samples before cautiously
/// probing back up. Never probe into a growing queue or through a new loss.
#[derive(Default)]
pub struct Outage {
    thin: u8,
    random_loss: u8,
    remaining: u8,
    clean: u8,
}
impl Outage {
    pub fn observe(&mut self, sent: u64, lost: u64) {
        if severe_burst(sent, lost) {
            self.remaining = 16;
            self.clean = 0;
        } else {
            self.remaining = self.remaining.saturating_sub(1);
            self.clean = if lost == 0 && sent >= 20 {
                self.clean.saturating_add(1)
            } else { 0 };
        }
    }
    // Estimate delivery in bytes rather than assuming that small frames
    // have the parity cost of 12-shard frames. Hold across a few samples
    // so the rate controller can observe the effect of reducing overhead.
    pub fn measure(&mut self, wire: u64, lost: u64, ms: u64, live: u32) {
        if wire < 16000 || ms == 0 { return; }
        let delivered = wire.saturating_sub(lost).saturating_mul(8) / ms;
        // If shedding parity did not help even at the bitrate floor, the
        // drops are not tracking load. Restore erasure protection promptly.
        if self.thin > 0 && live <= 1000 && wire.saturating_mul(8) / ms <= 1450
            && lost >= wire / 4 {
            self.thin = 0;
            self.random_loss = 8;
        } else if self.random_loss > 0 {
            self.random_loss -= 1;
        } else if self.remaining > 0 && live <= 2000
            && lost >= wire / 4 && (450..1750).contains(&delivered) {
            self.thin = 6;
        } else {
            self.thin = self.thin.saturating_sub(1);
        }
    }

    pub fn parity_limit(&self, live: u32, fps: u32, key: bool) -> usize {
        // At 120fps a 1.2 Mbps payload is ~1250 bytes. A high-loss RS
        // estimate on two shards can otherwise cost over 6 Mbps and keep
        // the link congested. Preserve a short burst margin on tiny frames.
        if fps > 60 {
            return if self.remaining > 0 && live <= 2400 {
                3 + usize::from(key)
            } else { usize::MAX };
        }
        if self.thin > 0 && live <= 2000 {
            if key { 2 } else if live <= 1000 { 0 } else { 1 }
        } else { usize::MAX }
    }

    pub fn probe(&self, live: u32, tx: u32, busy: bool, cap: u32) -> Option<u32> {
        if self.remaining == 0 || self.clean < 3 || busy || live >= 4800 || tx < live * 2 / 3 {
            return None;
        }
        Some((live + (live / 3).min(650)).min(4800).min(cap))
    }
}

#[cfg(test)]
mod outage_tests {
    use super::*;
    #[test]
    fn thin_only_when_delivery_recovers_with_lower_overhead() {
        let mut state = Outage::default();
        assert_eq!(state.parity_limit(1200, 120, false), usize::MAX);
        state.observe(450, 320);
        assert_eq!(state.parity_limit(1200, 120, false), 3);
        assert_eq!(state.parity_limit(1200, 120, true), 4);
        assert_eq!(state.parity_limit(14000, 120, false), usize::MAX);
        state.measure(320000, 260000, 500, 800);
        assert_eq!(state.parity_limit(800, 60, false), 0);
        assert_eq!(state.parity_limit(800, 60, true), 2);
        state.measure(56000, 42900, 500, 800);
        assert_eq!(state.parity_limit(800, 60, false), usize::MAX);
        state.measure(320000, 260000, 500, 800);
        assert_eq!(state.parity_limit(800, 60, true), usize::MAX);
    }
    #[test]
    fn no_outage_override_on_clean_or_sparse_paths() {
        assert_eq!(credit_deadlines(48), (300, 650));
        assert_eq!(rescue_rate(20_000, 60, 100, 76), 2000);
        assert_eq!(rescue_rate(20_000, 120, 100, 76), 20_000);
        assert_eq!(rescue_rate(20_000, 60, 100, 4), 20_000);
        assert_eq!(rescue_rate(800, 60, 100, 95), 800);
        assert_eq!(credit_deadlines(400), (600, 1200));
        assert!(!severe_burst(11, 11));
        assert!(!severe_burst(400, 30));
        let mut o = Outage::default();
        for _ in 0..10 { o.observe(120, 0); }
        assert_eq!(o.probe(800, 800, false, 20000), None);
        o.observe(2300, 1787);
        for _ in 0..2 { o.observe(100, 0); }
        assert_eq!(o.probe(800, 800, false, 20000), None);
        o.observe(100, 0);
        assert_eq!(o.probe(800, 800, true, 20000), None);
        assert_eq!(o.probe(800, 800, false, 900), Some(900));
        o.observe(100, 1);
        assert_eq!(o.probe(800, 800, false, 20000), None);
    }
}
