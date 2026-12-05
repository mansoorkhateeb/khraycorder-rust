//! Whether the file being recorded is paused, and how long it has run. The
//! file output removes the paused span itself (see `encode::output`); the
//! flag tells the capture loop it may idle (when no replay buffer needs
//! frames) and the UI what to show.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct PauseClock {
    paused: AtomicBool,
}

impl PauseClock {
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Returns the new state (true = paused).
    pub fn toggle(&self) -> bool {
        !self.paused.fetch_xor(true, Ordering::AcqRel)
    }
}

/// Recorded time of the current file, paused spans left out (for the UI).
#[derive(Debug, Default, Clone, Copy)]
pub struct FileTimer {
    started: Option<Instant>,
    paused_since: Option<Instant>,
    paused_total: Duration,
}

impl FileTimer {
    pub fn start(&mut self, now: Instant) {
        *self = Self {
            started: Some(now),
            ..Self::default()
        };
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn set_paused(&mut self, paused: bool, now: Instant) {
        match (paused, self.paused_since) {
            (true, None) => self.paused_since = Some(now),
            (false, Some(at)) => {
                self.paused_total += now.saturating_duration_since(at);
                self.paused_since = None;
            }
            _ => {}
        }
    }

    /// `None` when no file is being written.
    pub fn elapsed(&self, now: Instant) -> Option<Duration> {
        let start = self.started?;
        let end = self.paused_since.unwrap_or(now);
        Some(
            end.saturating_duration_since(start)
                .saturating_sub(self.paused_total),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles() {
        let p = PauseClock::default();
        assert!(!p.is_paused());
        assert!(p.toggle());
        assert!(p.is_paused());
        assert!(!p.toggle());
        assert!(!p.is_paused());
    }

    #[test]
    fn timer_leaves_out_pauses() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut t = FileTimer::default();
        assert_eq!(t.elapsed(s(5)), None);
        t.start(s(0));
        assert_eq!(t.elapsed(s(10)), Some(Duration::from_secs(10)));
        t.set_paused(true, s(10));
        t.set_paused(true, s(12)); // already paused: no change
        assert_eq!(t.elapsed(s(30)), Some(Duration::from_secs(10)));
        t.set_paused(false, s(30));
        assert_eq!(t.elapsed(s(35)), Some(Duration::from_secs(15)));
        t.stop();
        assert_eq!(t.elapsed(s(40)), None);
    }
}
