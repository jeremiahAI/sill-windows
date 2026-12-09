//! Shared capture-clock to wire-clock mapping for video and audio.
use std::collections::VecDeque;

pub fn wall_time(capture: f64, monotonic_now: f64, wall_now: f64) -> f64 {
    wall_now - (monotonic_now - capture)
}
/// Reject driver timestamps on a different clock (including zero and nonfinite values).
pub fn capture_time(time: f64, now: f64) -> f64 {
    if time.is_finite() && time > 0. && (now - time).abs() <= 1. {
        time
    } else {
        now
    }
}
/// A capture stamp belongs to its first submission only. Static retries describe a new picture.
pub fn frame_time(capture: &mut Option<f64>, now: f64) -> f64 {
    capture
        .take()
        .filter(|t| t.is_finite() && (now - t).abs() <= 0.5)
        .unwrap_or(now)
}
#[cfg(windows)]
pub fn monotonic() -> windows::core::Result<f64> {
    use windows::Win32::System::Performance::*;
    unsafe {
        let mut count = 0;
        let mut frequency = 0;
        QueryPerformanceCounter(&mut count)?;
        QueryPerformanceFrequency(&mut frequency)?;
        Ok(count as f64 / frequency as f64)
    }
}
/// MFT sample times identify frames; their capture times are on the QPC clock. No B frames.
#[derive(Default)]
pub struct VideoTimes {
    pending: VecDeque<(i64, f64)>,
}
impl VideoTimes {
    pub fn submitted(&mut self, pts: i64, capture: f64) {
        if self.pending.len() == 64 {
            self.pending.pop_front();
        }
        self.pending.push_back((pts, capture));
    }
    pub fn take(&mut self, pts: Option<i64>) -> Option<f64> {
        if let Some(pts) = pts {
            while self.pending.front().is_some_and(|(p, _)| *p < pts) {
                self.pending.pop_front();
            }
            if self.pending.front().is_none_or(|(p, _)| *p != pts) {
                return None;
            }
        }
        self.pending.pop_front().map(|(_, time)| time)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_and_video_share_capture_clock_despite_encode_delay_and_wall_steps() {
        let capture = 1234.;
        assert_eq!(
            wall_time(capture, 1234.010, 1700000000.010),
            wall_time(capture, 1234.050, 1700000000.050)
        );
        assert_eq!(wall_time(capture, 1234.050, 1700000010.050), 1700000010.);
    }
    #[test]
    fn mft_output_maps_capture_time_and_static_retry_without_accumulating_dropped_frames() {
        let mut times = VideoTimes::default();
        times.submitted(0, 100.);
        times.submitted(1, 100.010);
        times.submitted(2, 100.010);
        assert_eq!(times.take(Some(1)), Some(100.010));
        assert_eq!(times.take(Some(2)), Some(100.010));
        assert!(times.take(None).is_none());
        for i in 0..1000 {
            times.submitted(i, 200. + i as f64 * 0.01);
        }
        assert_eq!(times.pending.len(), 64);
        assert_eq!(times.take(Some(999)), Some(209.99));
    }
    #[test]
    fn frame_stamps_use_capture_once_and_refresh_static_or_old_input() {
        let mut capture = Some(capture_time(100., 100.01));
        assert_eq!(frame_time(&mut capture, 100.02), 100.);
        assert_eq!(capture, None);
        assert_eq!(frame_time(&mut capture, 160.), 160.);
        assert_eq!(frame_time(&mut Some(100.), 101.), 101.);
        for bad in [0., -1., 10., 102., f64::NAN, f64::INFINITY] {
            assert_eq!(capture_time(bad, 100.), 100.);
        }
        assert_eq!(capture_time(99.5, 100.), 99.5);
        // Encoder recreation cannot resurrect the already consumed capture stamp.
        let mut recreated = VideoTimes::default();
        recreated.submitted(0, frame_time(&mut capture, 200.));
        assert_eq!(recreated.take(Some(0)), Some(200.));
    }
}
