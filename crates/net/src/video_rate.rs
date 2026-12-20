/// Holds the encoder below the estimated payload capacity during sustained WAN
/// loss. A few clean samples release the cap while the normal ABR ramps back up.
#[derive(Default)]
pub struct WeakLink {
    bad_windows: u8,
    clean_windows: u8,
    limited: bool,
}

impl WeakLink {
    pub fn observe(&mut self, baseline_rtt_ms: u64, loss_pct: u64, lost: u64, credit_wait: bool) {
        let weak = baseline_rtt_ms >= 45 && (loss_pct >= 7 && lost >= 4 || credit_wait);
        if weak {
            self.bad_windows = self.bad_windows.saturating_add(1);
            self.clean_windows = 0;
            self.limited |= self.bad_windows >= 2 || loss_pct >= 10 && lost >= 8;
        } else {
            self.bad_windows = 0;
            if loss_pct <= 3 {
                self.clean_windows = self.clean_windows.saturating_add(1);
                self.limited &= self.clean_windows < 6;
            } else {
                self.clean_windows = 0;
            }
        }
    }

    pub fn ceiling(&self, window_bytes: u64, rtt_ms: u64, parity_pct: u64) -> Option<u32> {
        if !self.limited {
            return None;
        }
        // Convert in-flight bytes per RTT to kbps. Reserve wire bandwidth
        // for FEC, contention and short bursts from encoder keyframes.
        let wire_kbps = window_bytes.saturating_mul(8) / rtt_ms.max(1);
        let video_kbps = wire_kbps.saturating_mul(50) / (100 + parity_pct.min(1_000));
        Some(video_kbps.clamp(800, 60_000) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
