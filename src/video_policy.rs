use std::time::{Duration, Instant};

#[derive(Default)]
pub struct KeyframeRetry {
    waiting: bool,
    last_request: Option<Instant>,
}
impl KeyframeRetry {
    pub fn failed(&mut self) {
        self.waiting = true;
    }
    pub fn accept(&mut self, keyframe: bool) -> bool {
        if keyframe {
            self.waiting = false;
        }
        !self.waiting
    }
    /// Poll even when the capture is static or the encoder produces no output.
    pub fn request(&mut self, now: Instant) -> bool {
        if self.waiting
            && self
                .last_request
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
        {
            self.last_request = Some(now);
            true
        } else {
            false
        }
    }
}

pub fn encoder_bitrate(bitrate: u32, fps: u32) -> u32 {
    (u64::from(bitrate) * u64::from(fps) / 60).clamp(64_000, u32::MAX as u64) as u32
}
pub struct BitrateControl {
    cap: u32,
    base_rtt: Option<i32>,
    base_age: Option<i32>,
    last_drop: Option<Instant>,
    last_decrease: Option<Instant>,
    last_step: Option<Instant>,
}
impl Default for BitrateControl {
    fn default() -> Self {
        Self {
            cap: u32::MAX,
            base_rtt: None,
            base_age: None,
            last_drop: None,
            last_decrease: None,
            last_step: None,
        }
    }
}
impl BitrateControl {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn bitrate(&self, desired: u32) -> u32 {
        desired.min(self.cap)
    }
    /// Kotlin sends -1 for missing samples. Use latency relative to the best RTT,
    /// so a stable high-latency VPN is not mistaken for a saturated link.
    pub fn sample(
        &mut self,
        desired: u32,
        age: i32,
        age_max: Option<i32>,
        rtt: i32,
        rtt_max: Option<i32>,
        now: Instant,
    ) -> bool {
        if rtt >= 0 {
            self.base_rtt = Some(self.base_rtt.map_or(rtt, |b| b.min(rtt)));
        }
        let base = self.base_rtt.unwrap_or(0);
        if age >= 0 {
            self.base_age = Some(self.base_age.map_or(age, |b| b.min(age)));
        }
        let age_base = self.base_age.unwrap_or(0);
        let behind = (age >= 0 && age > age_base.saturating_add(180))
            || (self.base_age.is_some()
                && age_max.is_some_and(|v| v > age_base.saturating_add(350)))
            || (rtt >= 0 && rtt > base + 80)
            || (self.base_rtt.is_some() && rtt_max.is_some_and(|v| v > base + 180));
        if behind {
            self.congested(desired, now);
        }
        behind
    }
    pub fn congested(&mut self, desired: u32, now: Instant) {
        self.last_drop = Some(now);
        if self
            .last_decrease
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
        {
            self.cap = (self.bitrate(desired) * 3 / 4).max(500_000);
            self.last_decrease = Some(now);
        }
    }
    pub fn recover(&mut self, desired: u32, now: Instant) {
        let quiet = self
            .last_drop
            .is_some_and(|last| now.duration_since(last) >= Duration::from_secs(5));
        let ready = self
            .last_step
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(5));
        if self.cap != u32::MAX && quiet && ready {
            let next = self.cap.saturating_add((self.cap / 4).max(1));
            self.cap = if next >= desired { u32::MAX } else { next };
            self.last_step = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stats_ignore_missing_and_stable_vpn_but_drop_for_latency_growth() {
        let mut r = BitrateControl::default();
        let now = Instant::now();
        r.sample(15_000_000, -1, Some(-1), -1, Some(-1), now);
        assert_eq!(r.bitrate(15_000_000), 15_000_000);
        r.sample(15_000_000, 25, Some(40), 220, Some(240), now);
        assert_eq!(r.bitrate(15_000_000), 15_000_000);
        r.sample(15_000_000, 200, Some(400), 340, Some(500), now);
        assert_eq!(r.bitrate(15_000_000), 11_250_000);
        r.sample(
            15_000_000,
            200,
            None,
            340,
            None,
            now + Duration::from_millis(250),
        );
        assert_eq!(r.bitrate(15_000_000), 11_250_000);
    }
    #[test]
    fn retries_failed_forced_keyframes_and_static_samples_once_per_second() {
        let mut retry = KeyframeRetry::default();
        let now = Instant::now();
        assert!(!retry.request(now));
        retry.failed();
        assert!(retry.request(now));
        retry.failed(); // The forced sample also failed.
        assert!(!retry.request(now + Duration::from_millis(999)));
        assert!(!retry.accept(false));
        assert!(retry.request(now + Duration::from_secs(1)));
        assert!(!retry.request(now + Duration::from_secs(1)));
        assert!(retry.request(now + Duration::from_secs(2))); // No new output required.
        assert!(retry.accept(true));
        assert!(retry.accept(false));
        assert!(!retry.request(now + Duration::from_secs(3)));
        retry.failed();
        assert!(retry.request(now + Duration::from_secs(3)));
    }
    #[test]
    fn bitrate_recovers_in_steps_after_sustained_quiet() {
        let mut rate = BitrateControl::default();
        let now = Instant::now();
        rate.congested(15_000_000, now);
        assert_eq!(rate.bitrate(15_000_000), 11_250_000);
        rate.recover(15_000_000, now + Duration::from_secs(4));
        assert_eq!(rate.bitrate(15_000_000), 11_250_000);
        rate.recover(15_000_000, now + Duration::from_secs(5));
        assert_eq!(rate.bitrate(15_000_000), 14_062_500);
        rate.recover(15_000_000, now + Duration::from_secs(9));
        assert_eq!(rate.bitrate(15_000_000), 14_062_500);
        rate.recover(15_000_000, now + Duration::from_secs(10));
        assert_eq!(rate.cap, u32::MAX);
    }
    #[test]
    fn continued_drops_prevent_recovery_and_reductions_have_a_floor() {
        let mut rate = BitrateControl::default();
        let now = Instant::now();
        for seconds in 0..30 {
            let t = now + Duration::from_secs(seconds);
            rate.congested(15_000_000, t);
            rate.recover(15_000_000, t);
        }
        assert_eq!(rate.bitrate(15_000_000), 500_000);
        rate.recover(15_000_000, now + Duration::from_secs(33));
        assert_eq!(rate.bitrate(15_000_000), 500_000);
        rate.recover(15_000_000, now + Duration::from_secs(34));
        assert_eq!(rate.bitrate(15_000_000), 625_000);
    }
    #[test]
    fn reset_clears_caps_and_cooldowns() {
        let mut rate = BitrateControl::default();
        let now = Instant::now();
        rate.congested(15_000_000, now);
        rate.reset();
        assert_eq!(rate.bitrate(25_000_000), 25_000_000);
        rate.congested(25_000_000, now);
        assert_eq!(rate.bitrate(25_000_000), 18_750_000);
        rate.congested(25_000_000, now + Duration::from_millis(999));
        assert_eq!(rate.bitrate(25_000_000), 18_750_000);
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    #[test]
    fn stable_cross_device_clock_skew_is_not_congestion() {
        let mut rate = BitrateControl::default();
        let now = Instant::now();
        for seconds in 0..20 {
            assert!(!rate.sample(
                15_000_000,
                2000,
                Some(2050),
                220,
                Some(250),
                now + Duration::from_secs(seconds)
            ));
        }
        assert_eq!(rate.bitrate(15_000_000), 15_000_000);
        assert!(rate.sample(
            15_000_000,
            2250,
            Some(2500),
            220,
            Some(250),
            now + Duration::from_secs(20)
        ));
        assert_eq!(rate.bitrate(15_000_000), 11_250_000);
    }
    #[test]
    fn bitrate_is_per_sixty_frames_with_safe_arithmetic() {
        assert_eq!(encoder_bitrate(15_000_000, 30), 7_500_000);
        assert_eq!(encoder_bitrate(15_000_000, 120), 30_000_000);
        assert_eq!(encoder_bitrate(u32::MAX, 120), u32::MAX);
    }
}

/// Honor an MFT's advertised bitrate range and increment, when available.
pub fn clamp_encoder_bitrate(bitrate: u32, bounds: (u32, u32, u32)) -> u32 {
    let (minimum, maximum, step) = bounds;
    let maximum = maximum.max(minimum);
    let value = bitrate.clamp(minimum, maximum);
    minimum + (value - minimum) / step.max(1) * step.max(1)
}
#[cfg(test)]
mod mft_range_tests {
    #[test]
    fn hardware_range_and_steps_are_respected() {
        use super::clamp_encoder_bitrate as clamp;
        assert_eq!(
            clamp(300_000_000, (500_000, 80_000_000, 100_000)),
            80_000_000
        );
        assert_eq!(
            clamp(15_250_000, (500_000, 80_000_000, 100_000)),
            15_200_000
        );
        assert_eq!(clamp(1, (500_000, 80_000_000, 0)), 500_000);
    }
}
