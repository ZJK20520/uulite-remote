//! Real-time low-latency QUIC congestion controller tuned for interactive remote desktop
//! streaming across LAN, direct IPv6 WAN, and EasyTier P2P overlays.
//!
//! Why a dedicated controller instead of Quinn's built-in CUBIC or BBRv1:
//! - Quinn's BBRv1 performs a mandatory 200ms ProbeRTT collapse to 4*MTU every 10s, creating
//!   visible 200ms video freezes on smooth streams.
//! - Quinn's CUBIC collapses `cwnd` to 2*MTU (~2.2 KB) on persistent congestion and skips
//!   window recovery whenever `app_limited == true`, trapping variable-rate 30-60fps video at
//!   tiny `cwnd` (15-25 KB) for 10-20s after a single cross-ISP micro-burst drop.
//!
//! `RealtimeVideoCc` combines:
//! - Delay-gradient awareness (stops growing and gently trims when RTT inflates >=18ms).
//! - App-limited floor recovery so `cwnd` never stays trapped below `recover_floor` after loss.
//! - Smooth 1-RTT-coalesced loss backoff (`0.82x`, floor `max(18*MTU, 20KB)`) with zero
//!   periodic ProbeRTT freezes and full 60+ Mbps LAN ramp-up.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics};
use quinn_proto::RttEstimator;

const DEFAULT_INITIAL_WINDOW: u64 = 96 * 1024;
const DEFAULT_MAX_WINDOW: u64 = 4 * 1024 * 1024;
const DEFAULT_RECOVER_FLOOR: u64 = 96 * 1024;

#[derive(Debug, Clone)]
pub struct RealtimeVideoCcConfig {
    initial_window: u64,
    max_window: u64,
    recover_floor: u64,
}

impl Default for RealtimeVideoCcConfig {
    fn default() -> Self {
        Self {
            initial_window: DEFAULT_INITIAL_WINDOW,
            max_window: DEFAULT_MAX_WINDOW,
            recover_floor: DEFAULT_RECOVER_FLOOR,
        }
    }
}

impl RealtimeVideoCcConfig {
    pub fn initial_window(&mut self, bytes: u64) -> &mut Self {
        self.initial_window = bytes.max(20 * 1024);
        self
    }
}

impl ControllerFactory for RealtimeVideoCcConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(RealtimeVideoCc::new(self, now, current_mtu))
    }
}

#[derive(Debug, Clone)]
pub struct RealtimeVideoCc {
    config: Arc<RealtimeVideoCcConfig>,
    current_mtu: u64,
    window: u64,
    ssthresh: u64,
    recovery_start_time: Option<Instant>,
    last_delay_trim: Instant,
    cur_bucket_min_rtt: Duration,
    prev_bucket_min_rtt: Duration,
    bucket_started: Instant,
    last_rtt_infl: Duration,
    ca_bytes_acked: u64,
}

impl RealtimeVideoCc {
    pub fn new(config: Arc<RealtimeVideoCcConfig>, now: Instant, current_mtu: u16) -> Self {
        let mtu = (current_mtu as u64).max(1000);
        let init = config.initial_window.max(18 * mtu);
        Self {
            config,
            current_mtu: mtu,
            window: init,
            ssthresh: u64::MAX,
            recovery_start_time: None,
            last_delay_trim: now,
            cur_bucket_min_rtt: Duration::from_secs(10),
            prev_bucket_min_rtt: Duration::from_secs(10),
            bucket_started: now,
            last_rtt_infl: Duration::ZERO,
            ca_bytes_acked: 0,
        }
    }

    #[inline]
    fn min_window(&self) -> u64 {
        (18 * self.current_mtu).max(20 * 1024)
    }

    /// Floor preserved when packet loss occurs with FLAT RTT (`last_rtt_infl < 16ms`),
    /// characteristic of cross-ISP evening UDP QoS random drops (10-20% loss, zero queueing).
    /// 64 KB @ 56ms RTT sustains ~9 Mbps so 2K HEVC + RS-FEC stays silky smooth without bufferbloat.
    #[inline]
    fn random_loss_floor(&self) -> u64 {
        (58 * self.current_mtu).max(64 * 1024)
    }

    /// Floor preserved for zero-loss delay-only trims (`rtt_infl >= trim_thresh` with 0 packet loss).
    /// EasyTier P2P / cross-ISP links naturally jitter ±12-20ms around 60-85ms RTT; trimming all the
    /// way down to 20 KB hard-caps throughput to `20 KB / 65ms = 313 KB/s` (14fps @ 2K HEVC) and adds
    /// 140ms+ frame tail delay! Holding a 60 KB floor sustains ~7.5 Mbps (full 60fps HEVC) while still
    /// capping queue growth cleanly; true congested packet loss can still back off down to `min_window`.
    #[inline]
    fn delay_trim_floor(&self) -> u64 {
        (54 * self.current_mtu).max(60 * 1024)
    }

    #[inline]
    fn persistent_min_window(&self) -> u64 {
        (10 * self.current_mtu).max(11 * 1024)
    }

    /// Computes `(hold_thresh, trim_thresh)` scaled with baseline RTT:
    /// - LAN (`min_rtt < 15ms`): razor-tight `(8ms, 14ms)`
    /// - WAN / EasyTier P2P (`min_rtt >= 15ms`): tolerates natural EasyTier `smoltcp`/NAT jitter
    ///   (`~25%` hold, `~45%` trim, e.g. at 60ms RTT -> `15ms` hold / `27ms` trim) so healthy zero-loss
    ///   P2P links never collapse into the 20 KB / 313 KB/s starvation trap.
    #[inline]
    fn delay_thresholds(min_rtt: Duration) -> (Duration, Duration) {
        let base_ms = min_rtt.as_millis() as u64;
        if base_ms < 15 {
            (Duration::from_millis(8), Duration::from_millis(14))
        } else {
            let hold_ms = (base_ms / 4).clamp(10, 22);
            let trim_ms = (base_ms * 45 / 100).clamp(22, 45);
            (Duration::from_millis(hold_ms), Duration::from_millis(trim_ms))
        }
    }

    fn update_min_rtt(&mut self, now: Instant, sample: Duration) -> Duration {
        // Use 25s buckets (25-50s memory) so standing bufferbloat on EasyTier/WAN never poisons
        // the baseline RTT upward after 10 seconds, while genuinely cleaner samples update instantly.
        if now.saturating_duration_since(self.bucket_started) >= Duration::from_secs(25) {
            self.prev_bucket_min_rtt = self.cur_bucket_min_rtt;
            self.cur_bucket_min_rtt = sample;
            self.bucket_started = now;
        } else if sample < self.cur_bucket_min_rtt {
            self.cur_bucket_min_rtt = sample;
        }
        self.cur_bucket_min_rtt.min(self.prev_bucket_min_rtt)
    }

    fn on_ack_sample(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        smoothed: Duration,
        min_sample: Duration,
    ) {
        let min_rtt = self.update_min_rtt(now, smoothed.min(min_sample));
        let rtt_infl = smoothed.saturating_sub(min_rtt);
        self.last_rtt_infl = rtt_infl;

        // Do not grow window for packets sent before the latest loss recovery event.
        if self
            .recovery_start_time
            .map(|t| sent <= t)
            .unwrap_or(false)
        {
            return;
        }

        let (hold_thresh, trim_thresh) = Self::delay_thresholds(min_rtt);

        // Delay-gradient guard: when WAN/EasyTier queue genuinely builds (`>= trim_thresh`), stop
        // growing and gently trim once per RTT down to `delay_trim_floor` (never collapsing a
        // zero-loss jittery EasyTier link into the 20 KB / 313 KB/s starvation trap).
        if rtt_infl >= trim_thresh {
            let cooldown = smoothed.max(Duration::from_millis(30));
            if now.saturating_duration_since(self.last_delay_trim) >= cooldown {
                self.last_delay_trim = now;
                let floor = self.delay_trim_floor();
                if self.window > floor {
                    self.window = (self.window * 94 / 100).max(floor);
                    self.ssthresh = self.ssthresh.min(self.window);
                }
            }
            return;
        }

        // Critical fix over CUBIC: when video is app-limited between frames (30-60fps),
        // still allow `window` to recover back up to `recover_floor` while delay is clean
        // so a single transient loss or EasyTier jitter bump never traps frames in 2-RTT stalls!
        if app_limited {
            if rtt_infl <= hold_thresh && self.window < self.config.recover_floor {
                let inc = (bytes / 2).max(1);
                self.window = (self.window + inc).min(self.config.recover_floor);
            }
            return;
        }

        if rtt_infl > hold_thresh {
            // Queue starting to form: hold window steady instead of overshooting.
            return;
        }

        if self.window < self.ssthresh {
            // Smooth slow-start (0.75x bytes instead of 1.0x prevents violent 2x/RTT spikes on WAN).
            let gain = (bytes * 3 / 4).max(1);
            self.window = (self.window + gain).min(self.config.max_window);
        } else {
            // Congestion avoidance: +1 MTU per window ACKed (slightly faster below 96KB for snappy recovery).
            self.ca_bytes_acked = self.ca_bytes_acked.saturating_add(bytes);
            let denom = if self.window < 96 * 1024 {
                (self.window / 2).max(self.current_mtu)
            } else {
                self.window.max(self.current_mtu)
            };
            if self.ca_bytes_acked >= denom {
                self.ca_bytes_acked -= denom;
                self.window = (self.window + self.current_mtu).min(self.config.max_window);
            }
        }
    }
}

impl Controller for RealtimeVideoCc {
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.on_ack_sample(now, sent, bytes, app_limited, rtt.get(), rtt.min());
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
        if self
            .recovery_start_time
            .map(|t| sent <= t)
            .unwrap_or(false)
        {
            return;
        }
        self.recovery_start_time = Some(now);
        self.ca_bytes_acked = 0;

        if is_persistent_congestion {
            self.window = (self.window * 55 / 100)
                .max(self.persistent_min_window())
                .min(self.window);
            self.ssthresh = self.window;
        } else if self.last_rtt_infl >= Duration::from_millis(16) {
            // Genuine router queue congestion (RTT inflated + loss): standard protective backoff.
            self.window = (self.window * 82 / 100)
                .max(self.min_window())
                .min(self.window);
            self.ssthresh = self.window;
        } else {
            // Non-congestion random ISP UDP QoS drop (flat RTT, empty router queue):
            // gently damp instead of collapsing cwnd to 20KB so FEC + 2K HEVC keeps flowing!
            self.window = (self.window * 94 / 100)
                .max(self.random_loss_floor())
                .min(self.window);
            self.ssthresh = self.window;
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.current_mtu = (new_mtu as u64).max(1000);
        self.window = self.window.max(self.persistent_min_window());
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = ControllerMetrics::default();
        m.congestion_window = self.window;
        m.ssthresh = Some(self.ssthresh);
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.config.initial_window.max(self.min_window())
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_realtime_cc_never_collapses_to_2kb_and_recovers_when_app_limited() {
        let t0 = Instant::now();
        let cfg = Arc::new(RealtimeVideoCcConfig::default());
        let mut cc = RealtimeVideoCc::new(cfg, t0, 1100);
        assert_eq!(cc.window(), 96 * 1024);

        // Simulate genuine queue-inflated congestion losses (RTT inflated +25ms): must back off
        // cleanly without collapsing below 20KB (or 11KB on persistent congestion).
        cc.on_ack_sample(
            t0 + Duration::from_millis(20),
            t0,
            1100,
            false,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        cc.on_ack_sample(
            t0 + Duration::from_millis(40),
            t0 + Duration::from_millis(10),
            1100,
            false,
            Duration::from_millis(75),
            Duration::from_millis(50),
        );
        let mut t = t0 + Duration::from_millis(50);
        for _ in 0..8 {
            cc.on_congestion_event(t, t - Duration::from_millis(5), false, 1100);
            t += Duration::from_millis(60);
        }
        assert!(
            cc.window() >= 20 * 1024 && cc.window() < 50 * 1024,
            "congested loss window out of expected backoff range: {}",
            cc.window()
        );

        cc.on_congestion_event(t, t - Duration::from_millis(5), true, 4400);
        assert!(
            cc.window() >= 11 * 1024,
            "persistent congestion collapsed window too low: {}",
            cc.window()
        );

        // Even while app_limited (typical 30-60fps video between frames), clean ACKs must recover
        // window back up to recover_floor (96KB) instead of trapping video like CUBIC!
        let sent_after = t + Duration::from_millis(10);
        let ack_time = t + Duration::from_millis(60);
        for _ in 0..160 {
            cc.on_ack_sample(
                ack_time,
                sent_after,
                1100,
                true,
                Duration::from_millis(48),
                Duration::from_millis(48),
            );
        }
        assert!(
            cc.window() >= 96 * 1024,
            "app_limited clean ACKs failed to recover floor: {}",
            cc.window()
        );

        // Delay-gradient guard trims gently when RTT inflates +24ms over 48ms baseline
        // (above trim_thresh=22ms), while respecting delay_trim_floor (60KB).
        let before_trim = cc.window();
        cc.on_ack_sample(
            ack_time + Duration::from_millis(100),
            sent_after + Duration::from_millis(50),
            1100,
            false,
            Duration::from_millis(72),
            Duration::from_millis(48),
        );
        assert!(
            cc.window() < before_trim && cc.window() >= 60 * 1024,
            "delay-gradient trim out of range: before={before_trim} after={}",
            cc.window()
        );
    }

    #[test]
    fn test_realtime_cc_preserves_headroom_under_flat_rtt_random_isp_loss() {
        let t0 = Instant::now();
        let cfg = Arc::new(RealtimeVideoCcConfig::default());
        let mut cc = RealtimeVideoCc::new(cfg, t0, 1100);
        // Baseline 56ms flat RTT (zero queue buildup, typical Mobile<->Telecom random UDP drop).
        cc.on_ack_sample(
            t0 + Duration::from_millis(56),
            t0,
            1100,
            false,
            Duration::from_millis(56),
            Duration::from_millis(56),
        );
        let mut t = t0 + Duration::from_millis(120);
        for _ in 0..12 {
            cc.on_congestion_event(t, t - Duration::from_millis(5), false, 1100);
            t += Duration::from_millis(60);
        }
        assert!(
            cc.window() >= 64 * 1024,
            "flat-RTT random ISP loss collapsed cwnd below 64KB: {}",
            cc.window()
        );
    }

    #[test]
    fn test_realtime_cc_survives_easytier_p2p_jitter_without_313kbs_collapse() {
        // Reproduces real EasyTier P2P trace: 60ms baseline RTT with natural 62-84ms jitter
        // and zero packet loss. `cwnd` MUST NOT collapse to 20 KB (which caps throughput to 313 KB/s!).
        let t0 = Instant::now();
        let cfg = Arc::new(RealtimeVideoCcConfig::default());
        let mut cc = RealtimeVideoCc::new(cfg, t0, 1100);
        let mut t = t0;
        let samples_ms = [60u64, 72, 78, 65, 84, 70, 76, 61, 82, 68, 74, 63, 79, 67, 73, 62];
        for _ in 0..4 {
            for &ms in &samples_ms {
                t += Duration::from_millis(75);
                cc.on_ack_sample(
                    t,
                    t - Duration::from_millis(ms),
                    16_384,
                    true,
                    Duration::from_millis(ms),
                    Duration::from_millis(60),
                );
            }
        }
        assert!(
            cc.window() >= 60 * 1024,
            "EasyTier zero-loss jitter crushed cwnd below 60KB floor: {} bytes",
            cc.window()
        );
    }
}
