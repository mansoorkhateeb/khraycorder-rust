//! Pause/resume shared by the video and audio paths. While paused nothing is
//! written; on resume, timestamps continue where they stopped (no gap).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

#[derive(Debug, Default)]
pub struct PauseClock {
    paused: AtomicBool,
    /// QPC when the current pause began (valid while paused).
    since: AtomicI64,
    /// Total QPC ticks of completed pauses.
    total: AtomicI64,
}

impl PauseClock {
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Returns the new state (true = paused).
    #[allow(dead_code)] // wired to the pause hotkey in milestone 5/6
    pub fn toggle(&self, now_qpc: i64) -> bool {
        if self.is_paused() {
            let since = self.since.load(Ordering::Acquire);
            self.total.fetch_add(now_qpc - since, Ordering::AcqRel);
            self.paused.store(false, Ordering::Release);
            false
        } else {
            self.since.store(now_qpc, Ordering::Release);
            self.paused.store(true, Ordering::Release);
            true
        }
    }

    /// QPC ticks to subtract from a timestamp taken at `now_qpc`.
    #[inline]
    pub fn paused_ticks(&self, now_qpc: i64) -> i64 {
        let total = self.total.load(Ordering::Acquire);
        if self.is_paused() {
            total + (now_qpc - self.since.load(Ordering::Acquire))
        } else {
            total
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_pauses() {
        let p = PauseClock::default();
        assert_eq!(p.paused_ticks(100), 0);
        assert!(p.toggle(100));
        assert_eq!(p.paused_ticks(150), 50);
        assert!(!p.toggle(200));
        assert_eq!(p.paused_ticks(1_000), 100);
        assert!(p.toggle(1_000));
        assert!(!p.toggle(1_010));
        assert_eq!(p.paused_ticks(2_000), 110);
    }
}
