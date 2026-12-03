//! Retry pacing for recovery: first retry immediately, then 100 ms doubling
//! up to 1 s.

const FIRST_DELAY_MS: i64 = 100;
const MAX_DELAY_MS: i64 = 1_000;

pub(crate) struct Backoff {
    ticks_per_ms: i64,
    delay_ms: i64,
    next_attempt: i64,
}

impl Backoff {
    pub(crate) fn new(qpc_freq: i64) -> Self {
        Self {
            ticks_per_ms: (qpc_freq / 1_000).max(1),
            delay_ms: 0,
            next_attempt: i64::MIN,
        }
    }

    /// Milliseconds to wait before the next attempt, or `None` to try now.
    pub(crate) fn wait_ms(&self, now: i64) -> Option<u64> {
        if now >= self.next_attempt {
            return None;
        }
        let remaining = self.next_attempt - now;
        Some(((remaining + self.ticks_per_ms - 1) / self.ticks_per_ms).unsigned_abs())
    }

    pub(crate) fn on_failure(&mut self, now: i64) {
        self.delay_ms = if self.delay_ms == 0 {
            FIRST_DELAY_MS
        } else {
            (self.delay_ms * 2).min(MAX_DELAY_MS)
        };
        self.next_attempt = now + self.delay_ms * self.ticks_per_ms;
    }

    pub(crate) fn reset(&mut self) {
        self.delay_ms = 0;
        self.next_attempt = i64::MIN;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: i64 = 10_000_000;
    const MS: i64 = FREQ / 1_000;

    #[test]
    fn first_try_is_immediate() {
        assert_eq!(Backoff::new(FREQ).wait_ms(0), None);
    }

    #[test]
    fn doubles_up_to_one_second() {
        let mut b = Backoff::new(FREQ);
        let mut now = 0;
        for expected in [100, 200, 400, 800, 1000, 1000] {
            b.on_failure(now);
            assert_eq!(b.wait_ms(now), Some(expected));
            now += expected as i64 * MS;
            assert_eq!(b.wait_ms(now), None);
        }
    }

    #[test]
    fn reset_clears_delay() {
        let mut b = Backoff::new(FREQ);
        b.on_failure(0);
        b.reset();
        assert_eq!(b.wait_ms(0), None);
        b.on_failure(0);
        assert_eq!(b.wait_ms(0), Some(100));
    }
}
