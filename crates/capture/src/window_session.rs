//! The capture loop for a single window (Windows.Graphics.Capture). Same
//! contract as the display loop: frames go to a [`FrameSink`], capped at the
//! configured fps, with stats once a second. Safe code only; FFI is in `wgc`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tracing::{info, warn};

use crate::dxgi::{D3dDevice, DuplicationDesc, Topology};
use crate::frame::FrameInfo;
use crate::limiter::FrameLimiter;
use crate::session::{log_report, FrameSink};
use crate::stats::{Report, Stats};
use crate::sys::{qpc_frequency, qpc_now, MmcssGuard};
use crate::topology::{attached_outputs, OutputSelector, Rotation, VENDOR_INTEL};
use crate::wgc::{self, WgcFrame, WgcNext, WindowCapture};
use crate::CaptureError;

const WAIT_MS: u64 = 100;
const RETRY_MS: u64 = 500;

#[derive(Debug, Clone, Copy)]
pub struct WindowCaptureConfig {
    /// The window's `HWND` value (from [`crate::wgc::list_windows`]).
    pub window: isize,
    pub fps: u32,
    /// Let WGC draw the mouse pointer into the frames.
    pub cursor: bool,
}

/// Records one window until `stop` is set, the sink is finished, or the
/// window closes. Failures after start-up are retried, not fatal.
pub fn run_window<S: FrameSink>(
    cfg: &WindowCaptureConfig,
    stop: &AtomicBool,
    sink: &mut S,
) -> Result<Report, CaptureError> {
    if !wgc::is_supported() {
        return Err(CaptureError::WindowCaptureUnsupported(
            "needs Windows 10 1903 or later",
        ));
    }
    let _mmcss = MmcssGuard::register_capture_thread()
        .map_err(|e| warn!(error = %e, "MMCSS registration failed"))
        .ok();
    let freq = qpc_frequency()?;

    let (device, capture) = open(cfg)?;
    let mut l = Loop {
        cfg: *cfg,
        freq,
        device,
        capture: Some(capture),
        limiter: FrameLimiter::new(cfg.fps, freq),
        stats: Stats::new(freq, qpc_now()),
        size: None,
        pending: None,
        held: None,
        paused: false,
        sink,
    };
    info!(fps_cap = cfg.fps, "window capture running");

    while !stop.load(Ordering::Relaxed) && !l.sink.finished() {
        if !l.tick()? {
            break;
        }
    }
    l.capture = None; // release the held frame before the sink goes away
    Ok(l.stats.totals(qpc_now()))
}

/// D3D11 device on the adapter that owns the window's monitor, and the capture.
fn open(cfg: &WindowCaptureConfig) -> Result<(D3dDevice, WindowCapture), CaptureError> {
    let topo = Topology::enumerate()?;
    let monitor = wgc::window_monitor_name(cfg.window);
    let index = monitor.as_deref().and_then(|name| {
        attached_outputs(topo.adapters())
            .position(|s| topo.adapters()[s.adapter].outputs[s.output].name == name)
    });
    let selector = index.map_or(OutputSelector::Primary, OutputSelector::Index);
    let sel = topo.select(selector)?;
    let a = &topo.adapters()[sel.adapter];
    info!(
        adapter = %a.name,
        vendor = a.vendor_name(),
        monitor = monitor.as_deref().unwrap_or("?"),
        "window capture adapter selected"
    );
    if a.vendor_id != VENDOR_INTEL {
        warn!(
            vendor = a.vendor_name(),
            "capture adapter is not Intel; Quick Sync will not be available"
        );
    }
    let (adapter, _) = topo.handles(sel).ok_or(CaptureError::Unexpected(
        "selection does not match enumerated handles",
    ))?;
    let device = D3dDevice::create_on(adapter)?;
    let capture = WindowCapture::new(device.device(), cfg.window, cfg.cursor)?;
    info!(
        window = format_args!("{:#x}", cfg.window),
        cursor = cfg.cursor,
        "Windows.Graphics.Capture started"
    );
    Ok((device, capture))
}

struct Loop<'a, S: FrameSink> {
    cfg: WindowCaptureConfig,
    freq: i64,
    device: D3dDevice,
    capture: Option<WindowCapture>,
    limiter: FrameLimiter,
    stats: Stats,
    /// Input size last given to the sink (even-aligned).
    size: Option<(u32, u32)>,
    /// A frame the cap skipped, still held; sent at its slot if nothing newer comes.
    pending: Option<FrameInfo>,
    /// Sizes of the frame `capture` holds.
    held: Option<WgcFrame>,
    paused: bool,
    sink: &'a mut S,
}

impl<S: FrameSink> Loop<'_, S> {
    /// `Ok(false)`: the window is gone, stop.
    fn tick(&mut self) -> Result<bool, CaptureError> {
        if let Some(r) = self.stats.poll(qpc_now()) {
            log_report(&r);
        }
        let Some(cap) = self.capture.as_mut() else {
            return self.recover();
        };

        // Paused: keep taking frames (so the newest is held when we resume)
        // but send nothing.
        let paused = self.sink.paused();
        if paused {
            self.pending = None;
        } else if std::mem::take(&mut self.paused) {
            // Resumed: show the window as it is now, stamped now.
            self.limiter.reset();
            if let (Some(tex), Some(w)) = (cap.texture(), self.held) {
                if !ensure_size(&mut self.size, &w, &self.device, self.sink)? {
                    return Ok(true);
                }
                let now = qpc_now();
                let f = frame_info(now);
                self.limiter.accept(now);
                self.stats.on_flush();
                self.sink.on_frame(tex, &f);
            }
        }
        self.paused = paused;

        if let Some(p) = self.pending {
            let now = qpc_now();
            let earliest = self.limiter.earliest().unwrap_or(now);
            if now < earliest {
                let ms = ((earliest - now) * 1_000 / self.freq.max(1)).clamp(1, WAIT_MS as i64);
                std::thread::sleep(Duration::from_millis(ms as u64));
                return Ok(true);
            }
            self.pending = None;
            if let Some(tex) = cap.texture() {
                self.limiter.accept(now);
                self.stats.on_flush();
                self.sink.on_frame(tex, &p);
            }
        }

        match cap.next(WAIT_MS) {
            Ok(WgcNext::Timeout) => {
                self.stats.on_timeout();
                // The Closed event doesn't always fire (measured); a quiet
                // window is checked directly. IsWindow is a cheap lookup.
                if !wgc::window_exists(self.cfg.window) {
                    info!("captured window was closed; stopping");
                    return Ok(false);
                }
                self.sink.on_idle(qpc_now());
            }
            Ok(WgcNext::Closed) => {
                info!("captured window was closed; stopping");
                return Ok(false);
            }
            Ok(WgcNext::Frame(w)) => {
                let acquired_at = qpc_now();
                self.held = Some(w);
                if self.paused {
                    return Ok(true);
                }
                if !ensure_size(&mut self.size, &w, &self.device, self.sink)? {
                    return Ok(true); // minimised / zero-sized: nothing to show
                }
                // SystemRelativeTime is DWM's target present time and can be
                // slightly in the future: clamp it for the file. Stats get the
                // raw value (they ignore negative latencies).
                let raw = hns_to_qpc(w.time_hns, self.freq);
                let t = raw.min(acquired_at);
                let f = frame_info(t);
                let accepted = self.limiter.accept(t);
                let mut sf = f;
                sf.last_present_qpc = raw;
                self.stats.on_frame(&sf, accepted, acquired_at);
                if accepted {
                    if let Some(tex) = cap.texture() {
                        self.sink.on_frame(tex, &f);
                    }
                } else {
                    self.pending = Some(f);
                }
            }
            Err(e) => {
                warn!(error = %e, "window capture interrupted; recovering");
                self.held = None;
                self.stats.on_interruption();
                self.pending = None;
                self.capture = None;
            }
        }
        Ok(true)
    }

    /// Rebuilds device + capture (device loss, driver reset). Stops if the
    /// window no longer exists.
    fn recover(&mut self) -> Result<bool, CaptureError> {
        if !wgc::window_exists(self.cfg.window) {
            info!("captured window no longer exists; stopping");
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(RETRY_MS));
        match open(&self.cfg) {
            Ok((device, capture)) => {
                self.device = device;
                self.capture = Some(capture);
                self.size = None; // the sink gets on_start (new device) with the next frame
                self.limiter.reset();
                info!("window capture recovered");
            }
            Err(e) => warn!(error = %e, "window capture restart failed; retrying"),
        }
        Ok(true)
    }
}

/// Tells the sink when the window's size changes. `false`: nothing to show.
fn ensure_size<S: FrameSink>(
    current: &mut Option<(u32, u32)>,
    w: &WgcFrame,
    device: &D3dDevice,
    sink: &mut S,
) -> Result<bool, CaptureError> {
    let Some(size) = input_size(w) else {
        return Ok(false);
    };
    if *current != Some(size) {
        *current = Some(size);
        let desc = DuplicationDesc {
            width: size.0,
            height: size.1,
            refresh_hz: 0.0,
            format: "B8G8R8A8_UNORM",
            rotation: Rotation::Identity,
            image_in_system_memory: false,
            api: "Windows.Graphics.Capture",
        };
        info!(width = size.0, height = size.1, "window size");
        sink.on_start(device, &desc).map_err(CaptureError::Sink)?;
    }
    Ok(true)
}

fn frame_info(t: i64) -> FrameInfo {
    FrameInfo {
        last_present_qpc: t,
        accumulated_frames: 1,
        time_qpc: t,
        ..Default::default()
    }
}

/// The part of the texture holding the window, even-aligned for NV12.
fn input_size(w: &WgcFrame) -> Option<(u32, u32)> {
    let width = w.content_width.min(w.texture_width) & !1;
    let height = w.content_height.min(w.texture_height) & !1;
    (width > 0 && height > 0).then_some((width, height))
}

/// `SystemRelativeTime` is the QPC clock in 100 ns units.
fn hns_to_qpc(hns: i64, freq: i64) -> i64 {
    (i128::from(hns) * i128::from(freq) / 10_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wf(cw: u32, ch: u32, tw: u32, th: u32) -> WgcFrame {
        WgcFrame {
            time_hns: 0,
            content_width: cw,
            content_height: ch,
            texture_width: tw,
            texture_height: th,
        }
    }

    #[test]
    fn input_size_clips_to_texture_and_evens() {
        assert_eq!(input_size(&wf(801, 601, 1000, 1000)), Some((800, 600)));
        assert_eq!(input_size(&wf(1200, 900, 1000, 800)), Some((1000, 800)));
        assert_eq!(input_size(&wf(1, 600, 800, 600)), None);
        assert_eq!(input_size(&wf(0, 0, 800, 600)), None);
    }

    #[test]
    fn hns_round_trip() {
        let freq = 10_000_000;
        assert_eq!(hns_to_qpc(12_345_678, freq), 12_345_678);
        assert_eq!(hns_to_qpc(10_000_000, 3_000_000), 3_000_000);
        // A machine up for a year at a 10 MHz QPC doesn't overflow.
        let year = 365 * 24 * 3600 * 10_000_000i64;
        assert_eq!(hns_to_qpc(year, 10_000_000), year);
    }
}
