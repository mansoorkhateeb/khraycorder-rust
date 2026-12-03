//! Keeps an audio track's sample count locked to wall-clock (QPC) time.
//! Pure logic, unit-tested.
//!
//! The written timeline is continuous (sample N plays at N / rate), which is
//! what AAC in MP4 wants. Real capture isn't: loopback delivers nothing while
//! nothing plays, devices glitch, and clocks drift a little. The aligner
//! compares each packet's QPC timestamp with where the timeline is and asks
//! for silence (gap) or for samples to be skipped (overlap) when they differ
//! by more than the tolerance.

const HNS_PER_SEC: i64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fix {
    /// Write this many frames of silence before the packet.
    pub silence: u64,
    /// Drop this many frames from the start of the packet.
    pub skip: u64,
}

#[derive(Debug, Clone)]
pub struct Aligner {
    rate: u32,
    origin_hns: i64,
    written: u64,
    tolerance: u64,
}

impl Aligner {
    /// `origin_hns`: time zero of the file, in QPC-based 100 ns units.
    pub fn new(rate: u32, origin_hns: i64) -> Self {
        Self {
            rate,
            origin_hns,
            written: 0,
            tolerance: u64::from(rate) / 50, // 20 ms
        }
    }

    /// Frames written to the timeline so far (also: the next frame's index).
    pub fn written(&self) -> u64 {
        self.written
    }

    fn expected_frames(&self, hns: i64, paused_hns: i64) -> u64 {
        let rel = (hns - self.origin_hns - paused_hns).max(0);
        (i128::from(rel) * i128::from(self.rate) / i128::from(HNS_PER_SEC)) as u64
    }

    /// A packet of `frames` frames captured at `packet_hns`.
    pub fn on_packet(&mut self, packet_hns: i64, frames: u64, paused_hns: i64) -> Fix {
        let expected = self.expected_frames(packet_hns, paused_hns);
        let mut fix = Fix::default();
        if expected > self.written + self.tolerance {
            fix.silence = expected - self.written;
        } else if expected + self.tolerance < self.written {
            fix.skip = (self.written - expected).min(frames);
        }
        self.written += fix.silence + frames - fix.skip;
        fix
    }

    /// Nothing arrived (e.g. loopback while nothing plays). Returns how much
    /// silence to write so the timeline trails `now` by about `lag_ms`.
    pub fn idle(&mut self, now_hns: i64, paused_hns: i64, lag_ms: u32) -> u64 {
        let lag = u64::from(self.rate) * u64::from(lag_ms) / 1000;
        let target = self
            .expected_frames(now_hns, paused_hns)
            .saturating_sub(lag);
        if target > self.written + self.tolerance {
            let fill = target - self.written;
            self.written = target;
            fill
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: u32 = 48_000;
    const MS: i64 = 10_000; // hns per ms

    #[test]
    fn steady_stream_needs_no_fixes() {
        let mut a = Aligner::new(R, 0);
        for i in 0..100 {
            // 10 ms packets, exactly on time.
            assert_eq!(a.on_packet(i * 10 * MS, 480, 0), Fix::default());
        }
        assert_eq!(a.written(), 48_000);
    }

    #[test]
    fn small_jitter_is_tolerated() {
        let mut a = Aligner::new(R, 0);
        a.on_packet(0, 480, 0);
        // 15 ms late: within 20 ms tolerance.
        assert_eq!(a.on_packet(25 * MS, 480, 0), Fix::default());
    }

    #[test]
    fn gap_is_filled_with_silence() {
        let mut a = Aligner::new(R, 0);
        a.on_packet(0, 480, 0); // written = 480 (10 ms)
        let fix = a.on_packet(1000 * MS, 480, 0); // next packet 1 s later
        assert_eq!(fix.silence, 48_000 - 480);
        assert_eq!(a.written(), 48_000 + 480);
    }

    #[test]
    fn overlap_is_skipped() {
        let mut a = Aligner::new(R, 0);
        a.on_packet(0, 4_800, 0); // 100 ms written
                                  // A packet stamped 50 ms: 50 ms overlaps what we already wrote.
        let fix = a.on_packet(50 * MS, 4_800, 0);
        assert_eq!(fix.skip, 2_400);
        assert_eq!(a.written(), 4_800 + 2_400);
    }

    #[test]
    fn idle_fills_up_to_lag() {
        let mut a = Aligner::new(R, 0);
        assert_eq!(a.idle(1000 * MS, 0, 50), 48_000 - 2_400);
        assert_eq!(a.idle(1005 * MS, 0, 50), 0); // within tolerance
    }

    #[test]
    fn origin_and_pause_shift_the_timeline() {
        let mut a = Aligner::new(R, 500 * MS);
        // 1.5 s wall clock, 0.5 s origin, 0.5 s paused → 0.5 s of timeline.
        let fix = a.on_packet(1500 * MS, 480, 500 * MS);
        assert_eq!(fix.silence, 24_000);
    }
}
