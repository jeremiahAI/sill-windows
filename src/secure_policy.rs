//! Platform-free timing rules for the Default-desktop LockApp path.
use std::time::{Duration, Instant};

pub const LOCK_APP_SETTLE: Duration = Duration::from_millis(500);
pub const CONTINUITY: Duration = Duration::from_millis(150);
pub const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_millis(250);

/// Reacquire/refresh the service lease before SAS after disconnect or expiry.
pub fn sas_needs_secure_on(
    claimed: bool,
    has_pipe: bool,
    now: Instant,
    next_renew: Instant,
) -> bool {
    !claimed || !has_pipe || now >= next_renew
}

#[derive(Default)]
pub struct LockApp {
    since: Option<Instant>,
    last_seen: Option<Instant>,
}
impl LockApp {
    pub fn reset(&mut self) {
        self.since = None;
        self.last_seen = None;
    }
    /// Returns false when continuity was broken (including a failed witness).
    pub fn observe(&mut self, locked: bool, identity: bool, now: Instant) -> bool {
        let continuous = self
            .last_seen
            .is_some_and(|last| now.saturating_duration_since(last) <= CONTINUITY);
        if !locked || !identity || !continuous {
            self.reset();
        }
        if locked && identity {
            self.since.get_or_insert(now);
            self.last_seen = Some(now);
        }
        continuous && locked && identity
    }
    pub fn settling(&mut self, now: Instant) -> bool {
        let permitted = self.permitted(now);
        self.since.is_some() && !permitted
    }
    pub fn permitted(&mut self, now: Instant) -> bool {
        if self
            .last_seen
            .is_none_or(|last| now.saturating_duration_since(last) > CONTINUITY)
        {
            self.reset();
            return false;
        }
        self.since
            .is_some_and(|since| now.saturating_duration_since(since) >= LOCK_APP_SETTLE)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameRelease {
    Wait,
    Send,
    Discard,
}
pub struct FrameGuard {
    captured: Instant,
    generation: u64,
}
impl FrameGuard {
    pub fn new(captured: Instant, generation: u64) -> Self {
        Self {
            captured,
            generation,
        }
    }
    pub fn check(&self, now: Instant, generation: u64, permitted: bool) -> FrameRelease {
        if !permitted || generation != self.generation {
            FrameRelease::Discard
        } else if now.saturating_duration_since(self.captured) < DEFAULT_FRAME_INTERVAL {
            FrameRelease::Wait
        } else {
            FrameRelease::Send
        }
    }
}

#[derive(Default)]
pub struct Dismissal {
    last: Option<Instant>,
}
impl Dismissal {
    pub fn ready(&self, now: Instant) -> bool {
        self.last
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
    }
    /// Reserve one attempt globally, even if Windows later refuses SendInput.
    pub fn take(&mut self, now: Instant, permitted: bool) -> bool {
        if !permitted || !self.ready(now) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sas_refreshes_unclaimed_disconnected_or_due_leases() {
        let now = Instant::now();
        let future = now + Duration::from_secs(5);
        for claimed in [false, true] {
            for has_pipe in [false, true] {
                assert_eq!(
                    sas_needs_secure_on(claimed, has_pipe, now, future),
                    !claimed || !has_pipe
                );
                assert!(sas_needs_secure_on(claimed, has_pipe, now, now));
                assert!(sas_needs_secure_on(claimed, has_pipe, future, now));
            }
        }
    }
    #[test]
    fn settle_requires_locked_identity_and_continuous_observations() {
        let start = Instant::now();
        let mut app = LockApp::default();
        for ms in (0..=600).step_by(100) {
            app.observe(false, true, start + Duration::from_millis(ms));
        }
        assert!(!app.settling(start));
        for ms in (700..=1200).step_by(100) {
            app.observe(true, true, start + Duration::from_millis(ms));
            assert_eq!(app.settling(start + Duration::from_millis(ms)), ms < 1200);
            assert_eq!(app.permitted(start + Duration::from_millis(ms)), ms == 1200);
        }
        assert!(!app.settling(start + Duration::from_millis(1200)));
        assert!(app.permitted(start + Duration::from_millis(1350)));
        assert!(!app.permitted(start + Duration::from_millis(1351)));
        assert!(!app.settling(start + Duration::from_millis(1351)));
        assert!(!app.observe(true, true, start + Duration::from_millis(1351)));
        assert!(!app.permitted(start + Duration::from_millis(1351)));
        app.observe(true, false, start + Duration::from_millis(1400));
        assert!(!app.settling(start + Duration::from_millis(1400)));
        app.observe(true, true, start + Duration::from_millis(1500));
        app.reset(); // select errors and disconnect use this same reset
        assert!(!app.settling(start));
        app.observe(true, true, start + Duration::from_secs(20));
        assert!(!app.permitted(start + Duration::from_secs(20)));
    }
    #[test]
    fn default_frame_waits_and_never_survives_a_failed_check_or_generation_change() {
        let start = Instant::now();
        let frame = FrameGuard::new(start, 7);
        assert_eq!(
            frame.check(start + Duration::from_millis(249), 7, true),
            FrameRelease::Wait
        );
        assert_eq!(
            frame.check(start + Duration::from_millis(250), 7, true),
            FrameRelease::Send
        );
        for elapsed in [0, 249, 250, 1000] {
            let now = start + Duration::from_millis(elapsed);
            assert_eq!(frame.check(now, 7, false), FrameRelease::Discard);
            assert_eq!(frame.check(now, 8, true), FrameRelease::Discard);
        }
    }
    #[test]
    fn one_space_attempt_per_second_shared_by_all_batches_and_devices() {
        let start = Instant::now();
        let mut dismissal = Dismissal::default();
        assert!(!dismissal.take(start, false));
        assert!(dismissal.take(start, true));
        for ms in [0, 1, 250, 999] {
            assert!(!dismissal.take(start + Duration::from_millis(ms), true));
        }
        assert!(dismissal.take(start + Duration::from_secs(1), true));
        assert!(!dismissal.take(start + Duration::from_secs(2), false));
        assert!(dismissal.take(start + Duration::from_secs(2), true));
    }
}
