//! QPC → Media Foundation time (100 ns units). Pure, unit-tested.

/// Converts QPC timestamps to MF sample times relative to a recording origin,
/// guaranteeing strictly increasing output (the MP4 sink rejects equal or
/// backwards times). Also subtracts accumulated pause time (milestone 5).
#[derive(Debug, Clone, Copy)]
pub struct Timeline {
    origin_qpc: i64,
    freq: i64,
    last_hns: Option<i64>,
}

impl Timeline {
    pub fn new(origin_qpc: i64, freq: i64) -> Self {
        Self {
            origin_qpc,
            freq: freq.max(1),
            last_hns: None,
        }
    }

    /// `paused_ticks`: total QPC ticks spent paused before `qpc`.
    #[inline]
    pub fn to_hns(&mut self, qpc: i64, paused_ticks: i64) -> i64 {
        let ticks = (qpc - self.origin_qpc - paused_ticks).max(0);
        let mut hns = (i128::from(ticks) * 10_000_000 / i128::from(self.freq)) as i64;
        if let Some(last) = self.last_hns {
            if hns <= last {
                hns = last + 1;
            }
        }
        self.last_hns = Some(hns);
        hns
    }

    pub fn last_hns(&self) -> Option<i64> {
        self.last_hns
    }
}

/// QPC ticks → 100 ns units, without monotonic correction.
#[inline]
pub fn qpc_to_hns(ticks: i64, freq: i64) -> i64 {
    (i128::from(ticks) * 10_000_000 / i128::from(freq.max(1))) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: i64 = 10_000_000;

    #[test]
    fn relative_to_origin() {
        let mut t = Timeline::new(5 * FREQ, FREQ);
        assert_eq!(t.to_hns(5 * FREQ, 0), 0);
        assert_eq!(t.to_hns(6 * FREQ, 0), 10_000_000);
    }

    #[test]
    fn before_origin_clamps_to_zero() {
        let mut t = Timeline::new(5 * FREQ, FREQ);
        assert_eq!(t.to_hns(4 * FREQ, 0), 0);
    }

    #[test]
    fn strictly_increasing() {
        let mut t = Timeline::new(0, FREQ);
        assert_eq!(t.to_hns(100, 0), 100);
        assert_eq!(t.to_hns(100, 0), 101);
        assert_eq!(t.to_hns(50, 0), 102);
    }

    #[test]
    fn pause_is_subtracted() {
        let mut t = Timeline::new(0, FREQ);
        assert_eq!(t.to_hns(3 * FREQ, FREQ), 20_000_000);
    }

    #[test]
    fn other_frequencies() {
        // Typical QPC frequency on this laptop class.
        let mut t = Timeline::new(0, 2_437_500);
        assert_eq!(t.to_hns(2_437_500, 0), 10_000_000);
        assert_eq!(qpc_to_hns(24_375, 2_437_500), 100_000);
    }
}
