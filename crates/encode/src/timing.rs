//! QPC → Media Foundation time (100 ns units). Pure, unit-tested.

/// Converts QPC timestamps to sample times relative to a recording origin.
/// Output is strictly increasing (equal or backwards times would give zero
/// or negative durations). Pause time is subtracted.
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
        let mut hns = qpc_to_hns(ticks, self.freq);
        if let Some(last) = self.last_hns {
            if hns <= last {
                hns = last + 1;
            }
        }
        self.last_hns = Some(hns);
        hns
    }

    /// Like [`to_hns`](Self::to_hns) but without recording the result.
    pub fn peek_hns(&self, qpc: i64, paused_ticks: i64) -> i64 {
        let ticks = (qpc - self.origin_qpc - paused_ticks).max(0);
        qpc_to_hns(ticks, self.freq)
    }

    pub fn last_hns(&self) -> Option<i64> {
        self.last_hns
    }
}

/// QPC ticks → 100 ns units.
#[inline]
pub fn qpc_to_hns(ticks: i64, freq: i64) -> i64 {
    (i128::from(ticks) * 10_000_000 / i128::from(freq.max(1))) as i64
}

/// 100 ns units → `timescale` units, rounded to nearest. Absolute times are
/// converted (never durations), so rounding cannot accumulate.
#[inline]
pub fn hns_to_timescale(hns: i64, timescale: u32) -> i64 {
    let t = i128::from(hns) * i128::from(timescale);
    ((t + 5_000_000) / 10_000_000) as i64
}

/// Decides when to force a keyframe so they come every `interval` of media
/// time, not every N frames: under VFR a quiet desktop sends few frames, so a
/// frame-counted GOP alone would leave 10+ s between keyframes.
#[derive(Debug, Clone, Copy)]
pub struct KeyframeClock {
    interval: i64,
    last_key: Option<i64>,
}

impl KeyframeClock {
    pub fn new(interval_hns: i64) -> Self {
        Self {
            interval: interval_hns.max(1),
            last_key: None,
        }
    }

    /// Call for each frame about to enter the encoder. `true`: force this
    /// one to be a keyframe. The first frame is a keyframe anyway.
    #[inline]
    pub fn on_input(&mut self, hns: i64) -> bool {
        match self.last_key {
            None => {
                self.last_key = Some(hns);
                false
            }
            Some(last) if hns - last >= self.interval => {
                self.last_key = Some(hns);
                true
            }
            Some(_) => false,
        }
    }

    /// Call for each keyframe the encoder emits (forced or from its own
    /// GOP), so a natural keyframe resets the clock.
    #[inline]
    pub fn on_output_key(&mut self, hns: i64) {
        self.last_key = Some(self.last_key.map_or(hns, |l| l.max(hns)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframe_clock_forces_by_time() {
        let mut k = KeyframeClock::new(20_000_000);
        assert!(!k.on_input(0)); // first frame: IDR anyway
        assert!(!k.on_input(10_000_000));
        assert!(k.on_input(25_000_000)); // sparse VFR frame after 2.5 s
        assert!(!k.on_input(30_000_000));
        assert!(k.on_input(45_000_000));
    }

    #[test]
    fn keyframe_clock_natural_key_resets() {
        let mut k = KeyframeClock::new(20_000_000);
        assert!(!k.on_input(0));
        k.on_output_key(15_000_000);
        assert!(!k.on_input(30_000_000));
        assert!(k.on_input(35_000_000));
        k.on_output_key(1); // an older output never moves the clock back
        assert!(!k.on_input(40_000_000));
    }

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
        assert_eq!(t.peek_hns(1000, 0), 1000);
        assert_eq!(t.last_hns(), Some(102));
    }

    #[test]
    fn pause_is_subtracted() {
        let mut t = Timeline::new(0, FREQ);
        assert_eq!(t.to_hns(3 * FREQ, FREQ), 20_000_000);
    }

    #[test]
    fn other_frequencies() {
        let mut t = Timeline::new(0, 2_437_500);
        assert_eq!(t.to_hns(2_437_500, 0), 10_000_000);
        assert_eq!(qpc_to_hns(24_375, 2_437_500), 100_000);
    }

    #[test]
    fn timescale_conversion_rounds() {
        assert_eq!(hns_to_timescale(10_000_000, 90_000), 90_000);
        assert_eq!(hns_to_timescale(166_667, 90_000), 1500);
        assert_eq!(hns_to_timescale(166_666, 90_000), 1500);
        assert_eq!(hns_to_timescale(10_000_000, 48_000), 48_000);
    }
}
