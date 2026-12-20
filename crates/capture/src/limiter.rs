//! Frame-rate cap on desktop present timestamps (QPC ticks).
//!
//! Uses a fixed grid of due times rather than "time since last accepted
//! frame", so display jitter can't halve the rate (a 60 Hz desktop with a
//! 60 fps cap must yield 60, not 30). A frame is accepted when it lands
//! within a quarter interval before the next due time.

pub(crate) struct FrameLimiter {
    /// The configured cap; [`set_fps`](Self::set_fps) never goes above it.
    max_fps: u32,
    fps: u32,
    freq: i64,
    interval: i64,
    tolerance: i64,
    next_due: Option<i64>,
}

impl FrameLimiter {
    pub(crate) fn new(fps: u32, qpc_freq: i64) -> Self {
        let fps = fps.max(1);
        let interval = qpc_freq / i64::from(fps);
        Self {
            max_fps: fps,
            fps,
            freq: qpc_freq,
            interval,
            tolerance: interval / 4,
            next_due: None,
        }
    }

    /// Changes the cap (clamped to 1..=the configured cap). Cheap when
    /// unchanged, so it can be called every loop iteration. The grid carries
    /// on from the next due time.
    #[inline]
    pub(crate) fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, self.max_fps);
        if fps != self.fps {
            self.fps = fps;
            self.interval = self.freq / i64::from(fps);
            self.tolerance = self.interval / 4;
        }
    }

    /// Forget the grid (after an interruption) so the next frame is accepted.
    pub(crate) fn reset(&mut self) {
        self.next_due = None;
    }

    /// Earliest time `accept` would take a frame (`None`: right away).
    #[inline]
    pub(crate) fn earliest(&self) -> Option<i64> {
        self.next_due.map(|due| due - self.tolerance)
    }

    #[inline]
    pub(crate) fn accept(&mut self, present_qpc: i64) -> bool {
        let t = present_qpc;
        match self.next_due {
            Some(due) if t < due - self.tolerance => false,
            Some(due) => {
                // After an idle gap (VFR), restart the grid at this frame.
                let next = if t - due >= self.interval {
                    t + self.interval
                } else {
                    due + self.interval
                };
                self.next_due = Some(next);
                true
            }
            None => {
                self.next_due = Some(t + self.interval);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: i64 = 10_000_000;

    /// Feeds `seconds` of a `display_hz` desktop with ±`jitter` ticks.
    fn accepted(display_hz: f64, cap: u32, seconds: f64, jitter: i64) -> usize {
        let mut l = FrameLimiter::new(cap, FREQ);
        let period = FREQ as f64 / display_hz;
        let n = (seconds * display_hz) as usize;
        (0..n)
            .filter(|&k| {
                let j = if k % 2 == 0 { jitter } else { -jitter };
                l.accept(FREQ + (k as f64 * period) as i64 + j)
            })
            .count()
    }

    #[test]
    fn cap_equal_to_refresh_keeps_every_frame_despite_jitter() {
        assert_eq!(accepted(60.0, 60, 10.0, 5_000), 600);
    }

    #[test]
    fn half_cap_halves() {
        assert_eq!(accepted(60.0, 30, 10.0, 5_000), 300);
    }

    #[test]
    fn high_refresh_is_capped() {
        let n = accepted(144.0, 60, 10.0, 0);
        assert!((598..=602).contains(&n), "got {n}");
    }

    #[test]
    fn low_refresh_passes_through() {
        assert_eq!(accepted(30.0, 60, 10.0, 0), 300);
    }

    #[test]
    fn idle_gap_restarts_grid() {
        let mut l = FrameLimiter::new(60, FREQ);
        assert!(l.accept(FREQ));
        assert!(!l.accept(FREQ + 1_000));
        assert!(l.accept(5 * FREQ));
        assert!(l.accept(5 * FREQ + FREQ / 60));
    }

    #[test]
    fn set_fps_lowers_and_restores_but_never_exceeds_the_cap() {
        let mut l = FrameLimiter::new(60, FREQ);
        l.set_fps(30);
        let n = (0..600).filter(|&k| l.accept(FREQ + k * FREQ / 60)).count();
        assert_eq!(n, 300);
        l.set_fps(240);
        assert_eq!(l.fps, 60);
    }

    #[test]
    fn reset_accepts_next() {
        let mut l = FrameLimiter::new(60, FREQ);
        assert!(l.accept(FREQ));
        l.reset();
        assert!(l.accept(FREQ + 1));
    }
}
