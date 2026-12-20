//! Adaptive frame-rate cap (config `recording.adaptive_fps`). Pure, unit-tested.
//!
//! When the encoder falls behind, the capture thread finds its input pool
//! empty and drops the frame. Those drops land wherever the encoder happens
//! to be full, so motion stutters unevenly (Valorant 2026-12-14: 9,755 random
//! drops in 8 min). Lowering the capture cap instead gives fewer frames that
//! are evenly spaced, and the encoder catches up.
//!
//! Each second of frames is judged:
//! - more than 5% of frames dropped (and at least 2): one step down the
//!   ladder (cap, 3/4, 1/2, 1/3, 1/4 of it, never below [`MIN_FPS`]);
//! - no drops, with at least half the current rate's frames offered: a clean
//!   second. After `probe_wait` clean seconds, one step back up;
//! - too few frames (quiet desktop, VFR) to tell: ignored.
//!
//! A step up that fails within [`PROBE_FAIL_SECONDS`] doubles the wait
//! before the next try (up to [`MAX_PROBE_WAIT`]), so a level the encoder
//! can't hold isn't retried every few seconds. Holding the higher level for
//! [`PROBE_OK_SECONDS`] resets the wait.

/// Never cap below this (unless the configured cap is lower).
pub const MIN_FPS: u32 = 10;
/// Clean seconds before the first step back up.
const BASE_PROBE_WAIT: u32 = 10;
const MAX_PROBE_WAIT: u32 = 160;
/// A step down this soon after a step up means the probe failed.
const PROBE_FAIL_SECONDS: u32 = 3;
/// Seconds at a higher level that count as a successful probe.
const PROBE_OK_SECONDS: u32 = 30;
/// A gap this long (QPC seconds) between frames starts a fresh window.
const IDLE_GAP_SECONDS: i64 = 3;

/// A cap change, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateChange {
    pub from: u32,
    pub to: u32,
    /// Frames offered / dropped in the second that decided it.
    pub offered: u32,
    pub dropped: u32,
    /// Clean seconds needed before the next step up.
    pub probe_wait: u32,
}

pub struct RateGovernor {
    levels: [u32; 5],
    n_levels: usize,
    level: usize,
    freq: i64,
    window_start: Option<i64>,
    last_frame: i64,
    offered: u32,
    dropped: u32,
    clean: u32,
    probe_wait: u32,
    /// Seconds judged since the last step up (None: no step up pending).
    since_up: Option<u32>,
}

impl RateGovernor {
    pub fn new(cap: u32, qpc_freq: i64) -> Self {
        let cap = cap.max(1);
        let mut levels = [0u32; 5];
        let mut n = 0;
        for (num, den) in [(1, 1), (3, 4), (1, 2), (1, 3), (1, 4)] {
            let f = (cap * num / den).max(MIN_FPS.min(cap));
            if n == 0 || f < levels[n - 1] {
                levels[n] = f;
                n += 1;
            }
        }
        Self {
            levels,
            n_levels: n,
            level: 0,
            freq: qpc_freq.max(1),
            window_start: None,
            last_frame: 0,
            offered: 0,
            dropped: 0,
            clean: 0,
            probe_wait: BASE_PROBE_WAIT,
            since_up: None,
        }
    }

    /// The cap to use now.
    #[inline]
    pub fn fps(&self) -> u32 {
        self.levels[self.level]
    }

    /// One frame passed the capture cap at `now_qpc`; `dropped` when the
    /// encoder had no room for it. Returns a change when the cap moved.
    #[inline]
    pub fn on_frame(&mut self, now_qpc: i64, dropped: bool) -> Option<RateChange> {
        let start = match self.window_start {
            Some(s) if now_qpc - self.last_frame < IDLE_GAP_SECONDS * self.freq => s,
            _ => {
                // First frame, or after an idle gap: a fresh window.
                self.window_start = Some(now_qpc);
                self.offered = 0;
                self.dropped = 0;
                now_qpc
            }
        };
        self.last_frame = now_qpc;
        let change = if now_qpc - start >= self.freq {
            let c = self.judge();
            self.window_start = Some(now_qpc);
            self.offered = 0;
            self.dropped = 0;
            c
        } else {
            None
        };
        self.offered += 1;
        self.dropped += u32::from(dropped);
        change
    }

    /// Judges the window that just ended.
    fn judge(&mut self) -> Option<RateChange> {
        let (offered, dropped) = (self.offered, self.dropped);
        if let Some(s) = self.since_up.as_mut() {
            *s += 1;
        }
        let behind = dropped >= 2 && dropped * 20 > offered;
        if behind {
            self.clean = 0;
            if self.since_up.is_some_and(|s| s <= PROBE_FAIL_SECONDS) {
                self.probe_wait = (self.probe_wait * 2).min(MAX_PROBE_WAIT);
            }
            self.since_up = None;
            if self.level + 1 < self.n_levels {
                return Some(self.step(self.level + 1, offered, dropped));
            }
            return None;
        }
        if self.since_up.is_some_and(|s| s >= PROBE_OK_SECONDS) {
            self.since_up = None;
            self.probe_wait = BASE_PROBE_WAIT;
        }
        if dropped == 0 && offered * 2 >= self.fps() {
            self.clean += 1;
            if self.level > 0 && self.clean >= self.probe_wait {
                self.clean = 0;
                self.since_up = Some(0);
                return Some(self.step(self.level - 1, offered, dropped));
            }
        }
        None
    }

    fn step(&mut self, to: usize, offered: u32, dropped: u32) -> RateChange {
        let from = self.fps();
        self.level = to;
        RateChange {
            from,
            to: self.fps(),
            offered,
            dropped,
            probe_wait: self.probe_wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: i64 = 1_000_000; // QPC ticks per second

    /// Feeds `seconds` at `fps` frames/s from `t0`; every `drop_every`-th
    /// frame (0 = none) is dropped. Returns the end time and the changes.
    fn run(g: &mut RateGovernor, t0: i64, seconds: u32, drop_every: u32) -> (i64, Vec<RateChange>) {
        let mut changes = Vec::new();
        let mut t = t0;
        let mut k = 0u32;
        let end = t0 + i64::from(seconds) * F;
        loop {
            k += 1;
            // The frame at the end closes (judges) the phase's last window
            // and is itself clean, so phases don't bleed into each other.
            let last = t >= end;
            let dropped = !last && drop_every != 0 && k.is_multiple_of(drop_every);
            changes.extend(g.on_frame(t, dropped));
            let closed = g.window_start == Some(t);
            t += F / i64::from(g.fps());
            if last && closed {
                return (t, changes);
            }
        }
    }

    #[test]
    fn ladders() {
        assert_eq!(RateGovernor::new(60, F).levels[..5], [60, 45, 30, 20, 15]);
        let g = RateGovernor::new(30, F);
        assert_eq!(g.levels[..g.n_levels], [30, 22, 15, 10]);
        let g = RateGovernor::new(8, F);
        assert_eq!(g.levels[..g.n_levels], [8]);
    }

    #[test]
    fn clean_encoder_keeps_the_cap() {
        let mut g = RateGovernor::new(60, F);
        let (_, c) = run(&mut g, 0, 30, 0);
        assert!(c.is_empty());
        assert_eq!(g.fps(), 60);
    }

    #[test]
    fn a_few_drops_are_tolerated() {
        let mut g = RateGovernor::new(60, F);
        let (_, c) = run(&mut g, 0, 10, 60); // 1 drop a second
        assert!(c.is_empty(), "{c:?}");
    }

    #[test]
    fn steady_drops_step_down_until_clean() {
        let mut g = RateGovernor::new(60, F);
        // Every 3rd frame dropped: one step per second.
        let (t, c) = run(&mut g, 0, 3, 3);
        assert_eq!(c.first().map(|c| (c.from, c.to)), Some((60, 45)));
        assert!(g.fps() < 60);
        let at = g.fps();
        let (_, c) = run(&mut g, t, 5, 0);
        assert!(c.is_empty(), "{c:?} at {at}");
        assert_eq!(g.fps(), at);
    }

    #[test]
    fn never_below_the_floor() {
        let mut g = RateGovernor::new(60, F);
        run(&mut g, 0, 20, 2);
        assert_eq!(g.fps(), 15);
    }

    #[test]
    fn steps_back_up_after_clean_seconds() {
        let mut g = RateGovernor::new(60, F);
        let (t, _) = run(&mut g, 0, 1, 3);
        assert_eq!(g.fps(), 45);
        let (_, c) = run(&mut g, t, BASE_PROBE_WAIT + 2, 0);
        assert_eq!(c.last().map(|c| (c.from, c.to)), Some((45, 60)));
        assert_eq!(g.fps(), 60);
    }

    #[test]
    fn failed_probe_doubles_the_wait() {
        let mut g = RateGovernor::new(60, F);
        let (t, _) = run(&mut g, 0, 1, 3);
        let (t, _) = run(&mut g, t, BASE_PROBE_WAIT + 2, 0);
        assert_eq!(g.fps(), 60);
        let (_, c) = run(&mut g, t, 2, 3); // 60 fails at once
        assert_eq!(
            c.first().map(|c| (c.to, c.probe_wait)),
            Some((45, 2 * BASE_PROBE_WAIT))
        );
    }

    #[test]
    fn quiet_desktop_is_not_evidence() {
        let mut g = RateGovernor::new(60, F);
        let (t, _) = run(&mut g, 0, 1, 3);
        assert_eq!(g.fps(), 45);
        // 2 frames a second for a minute: too few to count as clean.
        let mut t = t;
        for _ in 0..120 {
            assert!(g.on_frame(t, false).is_none());
            t += F / 2;
        }
        assert_eq!(g.fps(), 45);
    }

    #[test]
    fn idle_gap_starts_a_fresh_window() {
        let mut g = RateGovernor::new(60, F);
        // Two drops, then 10 s of nothing, then clean frames: the old drops
        // must not be judged together with the new frames.
        g.on_frame(0, true);
        g.on_frame(1, true);
        let (_, c) = run(&mut g, 10 * F, 3, 0);
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(g.fps(), 60);
    }
}
