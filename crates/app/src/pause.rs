//! Whether the file being recorded is paused. The file output removes the
//! paused span itself (see `encode::output`); this flag tells the capture
//! loop it may idle (when no replay buffer needs frames) and the UI what to show.

use std::sync::atomic::{AtomicBool, Ordering};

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
}
