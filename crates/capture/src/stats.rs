//! Per-second frame statistics. Fixed-size counters: no allocation per frame.

use crate::frame::FrameInfo;

#[derive(Debug, Clone, Copy)]
struct Window {
    acquired: u64,
    accepted: u64,
    mouse_only: u64,
    flushed: u64,
    pointer_frames: u64,
    timeouts: u64,
    presented: u64,
    protected_masked: u64,
    interruptions: u64,
    lat_min: i64,
    lat_max: i64,
    lat_sum: i64,
    lat_n: u64,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            acquired: 0,
            accepted: 0,
            mouse_only: 0,
            flushed: 0,
            pointer_frames: 0,
            timeouts: 0,
            presented: 0,
            protected_masked: 0,
            interruptions: 0,
            lat_min: i64::MAX,
            lat_max: 0,
            lat_sum: 0,
            lat_n: 0,
        }
    }
}

impl Window {
    fn merge(&mut self, o: &Window) {
        self.acquired += o.acquired;
        self.accepted += o.accepted;
        self.mouse_only += o.mouse_only;
        self.flushed += o.flushed;
        self.pointer_frames += o.pointer_frames;
        self.timeouts += o.timeouts;
        self.presented += o.presented;
        self.protected_masked += o.protected_masked;
        self.interruptions += o.interruptions;
        self.lat_min = self.lat_min.min(o.lat_min);
        self.lat_max = self.lat_max.max(o.lat_max);
        self.lat_sum = self.lat_sum.saturating_add(o.lat_sum);
        self.lat_n += o.lat_n;
    }

    fn report(&self, elapsed_ticks: i64, freq: i64) -> Report {
        let latency_us = (self.lat_n > 0).then(|| LatencyUs {
            min: ticks_to_us(self.lat_min, freq),
            avg: ticks_to_us(self.lat_sum / self.lat_n as i64, freq),
            max: ticks_to_us(self.lat_max, freq),
        });
        Report {
            seconds: if freq > 0 {
                elapsed_ticks as f64 / freq as f64
            } else {
                0.0
            },
            acquired: self.acquired,
            accepted: self.accepted,
            rate_skipped: self.acquired - self.accepted,
            mouse_only: self.mouse_only,
            flushed: self.flushed,
            pointer_frames: self.pointer_frames,
            timeouts: self.timeouts,
            missed: self.presented.saturating_sub(self.acquired),
            protected_masked: self.protected_masked,
            interruptions: self.interruptions,
            latency_us,
        }
    }
}

fn ticks_to_us(ticks: i64, freq: i64) -> u64 {
    if ticks <= 0 || freq <= 0 {
        return 0;
    }
    (i128::from(ticks) * 1_000_000 / i128::from(freq)) as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyUs {
    pub min: u64,
    pub avg: u64,
    pub max: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Report {
    pub seconds: f64,
    /// Frames with new desktop content.
    pub acquired: u64,
    /// Of those, frames that passed the fps cap (what M3 will encode).
    pub accepted: u64,
    pub rate_skipped: u64,
    /// Pointer-only updates (`AccumulatedFrames == 0`).
    pub mouse_only: u64,
    /// Frames the cap skipped that were sent at their slot because nothing
    /// newer came (so the last change before a quiet screen is kept).
    pub flushed: u64,
    /// Pointer-only updates sent as frames (cursor drawn, desktop unchanged).
    pub pointer_frames: u64,
    /// `AcquireNextFrame` timeouts: nothing changed on screen.
    pub timeouts: u64,
    /// Desktop presents folded into a later frame (we woke too late to see them).
    pub missed: u64,
    pub protected_masked: u64,
    pub interruptions: u64,
    /// Desktop present → our acquire returning.
    pub latency_us: Option<LatencyUs>,
}

impl Report {
    /// Frames handed to the sink: desktop frames that passed the cap,
    /// pointer-only frames, and skipped frames flushed at their slot.
    pub fn sent(&self) -> u64 {
        self.accepted + self.pointer_frames + self.flushed
    }

    /// Average rate of frames handed to the sink.
    pub fn sent_fps(&self) -> f64 {
        if self.seconds > 0.0 {
            self.sent() as f64 / self.seconds
        } else {
            0.0
        }
    }
}

pub struct Stats {
    freq: i64,
    started: i64,
    window_start: i64,
    window: Window,
    total: Window,
}

impl Stats {
    pub fn new(qpc_freq: i64, now: i64) -> Self {
        Self {
            freq: qpc_freq,
            started: now,
            window_start: now,
            window: Window::default(),
            total: Window::default(),
        }
    }

    #[inline]
    pub fn on_timeout(&mut self) {
        self.window.timeouts += 1;
    }

    #[inline]
    pub fn on_mouse_only(&mut self) {
        self.window.mouse_only += 1;
    }

    #[inline]
    pub fn on_flush(&mut self) {
        self.window.flushed += 1;
    }

    #[inline]
    pub fn on_pointer_frame(&mut self, accepted: bool) {
        self.window.pointer_frames += u64::from(accepted);
    }

    #[inline]
    pub fn on_interruption(&mut self) {
        self.window.interruptions += 1;
    }

    #[inline]
    pub fn on_frame(&mut self, f: &FrameInfo, accepted: bool, acquired_at: i64) {
        let w = &mut self.window;
        w.acquired += 1;
        w.presented += u64::from(f.accumulated_frames);
        w.accepted += u64::from(accepted);
        w.protected_masked += u64::from(f.protected_content_masked);
        if f.last_present_qpc > 0 {
            let lat = acquired_at - f.last_present_qpc;
            if lat >= 0 {
                w.lat_min = w.lat_min.min(lat);
                w.lat_max = w.lat_max.max(lat);
                w.lat_sum = w.lat_sum.saturating_add(lat);
                w.lat_n += 1;
            }
        }
    }

    /// Returns the last window's report once at least one second has passed.
    pub fn poll(&mut self, now: i64) -> Option<Report> {
        let elapsed = now - self.window_start;
        if elapsed < self.freq {
            return None;
        }
        let report = self.window.report(elapsed, self.freq);
        self.total.merge(&self.window);
        self.window = Window::default();
        self.window_start = now;
        Some(report)
    }

    /// Everything since `new`, including the unfinished window.
    pub fn totals(&self, now: i64) -> Report {
        let mut t = self.total;
        t.merge(&self.window);
        t.report(now - self.started, self.freq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: i64 = 10_000_000;
    const MS: i64 = FREQ / 1_000;

    fn frame(present: i64, accumulated: u32) -> FrameInfo {
        FrameInfo {
            last_present_qpc: present,
            accumulated_frames: accumulated,
            ..Default::default()
        }
    }

    #[test]
    fn one_second_window() {
        let mut s = Stats::new(FREQ, 0);
        s.on_frame(&frame(100, 3), true, 100 + 2 * MS);
        s.on_frame(&frame(200 * MS, 1), false, 200 * MS + 4 * MS);
        s.on_mouse_only();
        s.on_timeout();

        assert!(s.poll(FREQ / 2).is_none());
        let r = s.poll(FREQ).unwrap();
        assert_eq!(r.acquired, 2);
        assert_eq!(r.accepted, 1);
        assert_eq!(r.rate_skipped, 1);
        assert_eq!(r.missed, 2);
        assert_eq!(r.mouse_only, 1);
        assert_eq!(r.timeouts, 1);
        assert_eq!(
            r.latency_us,
            Some(LatencyUs {
                min: 2_000,
                avg: 3_000,
                max: 4_000
            })
        );
        assert!((r.sent_fps() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn sent_counts_pointer_and_flushed_frames() {
        let mut s = Stats::new(FREQ, 0);
        s.on_frame(&frame(100, 1), true, 200);
        s.on_frame(&frame(200, 1), false, 300); // skipped...
        s.on_flush(); // ...then sent at its slot
        s.on_mouse_only();
        s.on_pointer_frame(true);
        s.on_mouse_only();
        s.on_pointer_frame(false); // capped: not sent
        let r = s.poll(FREQ).unwrap();
        assert_eq!((r.accepted, r.flushed, r.pointer_frames), (1, 1, 1));
        assert_eq!(r.sent(), 3);
        assert!((r.sent_fps() - 3.0).abs() < 1e-9);
    }

    #[test]
    fn empty_window_and_totals() {
        let mut s = Stats::new(FREQ, 0);
        s.on_frame(&frame(100, 1), true, 100 + MS);
        s.poll(FREQ).unwrap();
        let idle = s.poll(2 * FREQ).unwrap();
        assert_eq!(idle.acquired, 0);
        assert!(idle.latency_us.is_none());

        s.on_frame(&frame(2 * FREQ, 1), true, 2 * FREQ + MS);
        let t = s.totals(3 * FREQ);
        assert_eq!(t.acquired, 2);
        assert!((t.seconds - 3.0).abs() < 1e-9);
    }

    #[test]
    fn mouse_only_frames_have_no_latency() {
        let mut s = Stats::new(FREQ, 0);
        s.on_frame(&frame(0, 1), true, MS);
        assert!(s.poll(FREQ).unwrap().latency_us.is_none());
    }
}
