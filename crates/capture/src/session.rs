//! The capture loop: acquire frames, cap the rate, keep stats, recover from
//! interruptions without stopping. Safe code only; FFI is in `dxgi`/`sys`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tracing::{debug, info, warn};
use windows::core::HRESULT;
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
    DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED,
};

use crate::backoff::Backoff;
use crate::dxgi::{Acquired, D3dDevice, Duplication, Topology};
use crate::error::Hr;
use crate::limiter::FrameLimiter;
use crate::stats::{Report, Stats};
use crate::sys::{qpc_frequency, qpc_now, MmcssGuard};
use crate::topology::{OutputSelector, Rotation, VENDOR_INTEL};
use crate::CaptureError;

/// Upper bound on how long one `AcquireNextFrame` blocks, so the stop flag
/// is seen promptly. Waiting costs no CPU.
const ACQUIRE_TIMEOUT_MS: u32 = 100;
/// Longest single sleep while backing off, for the same reason.
const STOP_POLL_MS: u64 = 50;
/// Consecutive failed duplication attempts before rebuilding device + topology.
/// Access-denied (secure desktop) doesn't count: it can legitimately last long.
const DUPLICATION_FAILURES_BEFORE_FULL_REBUILD: u32 = 3;

#[derive(Debug, Clone, Copy)]
pub struct CaptureConfig {
    pub output: OutputSelector,
    pub fps: u32,
}

/// Runs the capture loop on the calling thread until `stop` is set.
/// Returns totals for the whole run. Only start-up problems and an
/// NVIDIA-owned output are fatal; everything else is recovered.
pub fn run(cfg: &CaptureConfig, stop: &AtomicBool) -> Result<Report, CaptureError> {
    let _mmcss = match MmcssGuard::register_capture_thread() {
        Ok(g) => Some(g),
        Err(e) => {
            warn!(error = %e, "MMCSS registration failed; capture thread runs at normal priority");
            None
        }
    };

    let freq = qpc_frequency()?;
    let mut pipeline = Pipeline::open(cfg.output)?;
    pipeline
        .start_duplication()
        .map_err(|source| CaptureError::Windows {
            context: "start Desktop Duplication",
            source,
        })?;

    let mut s = Session {
        cfg: *cfg,
        pipeline: Some(pipeline),
        limiter: FrameLimiter::new(cfg.fps, freq),
        stats: Stats::new(freq, qpc_now()),
        backoff: Backoff::new(freq),
        outage: None,
        freq,
    };
    info!(fps_cap = cfg.fps, "capture running");

    while !stop.load(Ordering::Relaxed) {
        s.tick()?;
    }
    Ok(s.stats.totals(qpc_now()))
}

struct Pipeline {
    device: D3dDevice,
    output: IDXGIOutput,
    dup: Option<Duplication>,
}

impl Pipeline {
    /// Fresh enumeration → selection → D3D11 device on the owning adapter.
    fn open(selector: OutputSelector) -> Result<Self, CaptureError> {
        let topo = Topology::enumerate()?;
        let sel = topo.select(selector)?;
        let a = &topo.adapters()[sel.adapter];
        let o = &a.outputs[sel.output];
        info!(
            adapter = %a.name,
            vendor = a.vendor_name(),
            luid = a.luid,
            output = %o.name,
            width = o.rect.width(),
            height = o.rect.height(),
            "capture target selected"
        );
        if a.vendor_id != VENDOR_INTEL {
            warn!(
                vendor = a.vendor_name(),
                "capture adapter is not Intel; Quick Sync will not be available"
            );
        }

        let (adapter, output) = topo.handles(sel).ok_or(CaptureError::Unexpected(
            "selection does not match enumerated handles",
        ))?;
        let device = D3dDevice::create_on(adapter)?;
        info!(
            feature_level = device.feature_level_name(),
            "D3D11 device created"
        );

        Ok(Self {
            device,
            output: output.clone(),
            dup: None,
        })
    }

    fn start_duplication(&mut self) -> windows::core::Result<()> {
        let dup = Duplication::new(&self.output, self.device.device())?;
        let d = dup.desc();
        info!(
            api = d.api,
            width = d.width,
            height = d.height,
            refresh_hz = d.refresh_hz,
            format = d.format,
            rotation = ?d.rotation,
            "Desktop Duplication started"
        );
        if matches!(
            d.rotation,
            Rotation::Rotate90 | Rotation::Rotate180 | Rotation::Rotate270
        ) {
            warn!(rotation = ?d.rotation, "rotated display: frames are unrotated until milestone 2");
        }
        if d.image_in_system_memory {
            warn!("desktop image is in system memory: slow path, check the adapter selection");
        }
        self.dup = Some(dup);
        Ok(())
    }
}

/// What to throw away after an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rebuild {
    /// Keep the device; recreate the duplication interface.
    Duplication,
    /// Re-enumerate adapters/outputs and recreate the device too.
    Everything,
}

fn rebuild_for(code: HRESULT) -> Rebuild {
    if code == DXGI_ERROR_ACCESS_LOST
        || code == E_ACCESSDENIED
        || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        || code == DXGI_ERROR_SESSION_DISCONNECTED
        || code == DXGI_ERROR_INVALID_CALL
    {
        Rebuild::Duplication
    } else {
        // DEVICE_REMOVED / DEVICE_RESET / DEVICE_HUNG / UNSUPPORTED (wrong
        // adapter after a topology change) and anything unexpected.
        Rebuild::Everything
    }
}

struct Outage {
    started: i64,
    attempts: u32,
    duplication_failures: u32,
}

struct Session {
    cfg: CaptureConfig,
    pipeline: Option<Pipeline>,
    limiter: FrameLimiter,
    stats: Stats,
    backoff: Backoff,
    outage: Option<Outage>,
    freq: i64,
}

impl Session {
    /// One loop iteration. Hot path when the pipeline is up: no allocations,
    /// no blocking I/O, at most one log line per second.
    fn tick(&mut self) -> Result<(), CaptureError> {
        if let Some(r) = self.stats.poll(qpc_now()) {
            log_report(&r);
        }

        let ready = self.pipeline.as_ref().is_some_and(|p| p.dup.is_some());
        if !ready {
            return self.recover();
        }
        let Some(dup) = self.pipeline.as_mut().and_then(|p| p.dup.as_mut()) else {
            return Ok(());
        };

        match dup.acquire(ACQUIRE_TIMEOUT_MS) {
            Ok(Acquired::Timeout) => self.stats.on_timeout(),
            Ok(Acquired::Frame(f)) => {
                let acquired_at = qpc_now();
                if f.accumulated_frames == 0 {
                    self.stats.on_mouse_only();
                } else {
                    let accepted = self.limiter.accept(f.last_present_qpc);
                    self.stats.on_frame(&f, accepted, acquired_at);
                    // Milestone 2: accepted frames go to the video processor here.
                }
            }
            Err(e) => self.interrupt(&e),
        }
        Ok(())
    }

    fn interrupt(&mut self, err: &windows::core::Error) {
        let rebuild = rebuild_for(err.code());
        warn!(error = %err, hresult = %Hr(err.code()), ?rebuild, "capture interrupted; recovering");
        self.stats.on_interruption();
        match rebuild {
            Rebuild::Duplication => {
                if let Some(p) = self.pipeline.as_mut() {
                    p.dup = None;
                }
            }
            Rebuild::Everything => self.pipeline = None,
        }
        self.backoff.reset();
        self.outage = Some(Outage {
            started: qpc_now(),
            attempts: 0,
            duplication_failures: 0,
        });
    }

    /// One recovery attempt (or a short sleep if backing off).
    fn recover(&mut self) -> Result<(), CaptureError> {
        let now = qpc_now();
        if let Some(ms) = self.backoff.wait_ms(now) {
            std::thread::sleep(Duration::from_millis(ms.min(STOP_POLL_MS)));
            return Ok(());
        }
        let outage = self.outage.get_or_insert(Outage {
            started: now,
            attempts: 0,
            duplication_failures: 0,
        });
        outage.attempts += 1;

        if self.pipeline.is_none() {
            match Pipeline::open(self.cfg.output) {
                Ok(p) => self.pipeline = Some(p),
                Err(e @ CaptureError::WrongAdapter { .. }) => return Err(e),
                Err(e) => {
                    debug!(error = %e, "pipeline rebuild failed; will retry");
                    self.backoff.on_failure(now);
                    return Ok(());
                }
            }
        }
        let Some(p) = self.pipeline.as_mut() else {
            return Ok(());
        };

        match p.start_duplication() {
            Ok(()) => {
                self.backoff.reset();
                self.limiter.reset();
                if let Some(o) = self.outage.take() {
                    let after_ms = (qpc_now() - o.started) * 1_000 / self.freq.max(1);
                    info!(after_ms, attempts = o.attempts, "capture recovered");
                }
            }
            Err(e) => {
                let code = e.code();
                debug!(error = %e, hresult = %Hr(code), "duplication restart failed; will retry");
                let mut escalate = rebuild_for(code) == Rebuild::Everything;
                if code != E_ACCESSDENIED {
                    if let Some(o) = self.outage.as_mut() {
                        o.duplication_failures += 1;
                        if o.duplication_failures >= DUPLICATION_FAILURES_BEFORE_FULL_REBUILD {
                            o.duplication_failures = 0;
                            escalate = true;
                        }
                    }
                }
                if escalate {
                    self.pipeline = None;
                }
                self.backoff.on_failure(now);
            }
        }
        Ok(())
    }
}

fn log_report(r: &Report) {
    match r.latency_us {
        Some(l) => info!(
            target: "khraycorder::stats",
            acquired = r.acquired,
            accepted = r.accepted,
            rate_skipped = r.rate_skipped,
            mouse_only = r.mouse_only,
            timeouts = r.timeouts,
            missed = r.missed,
            protected = r.protected_masked,
            interruptions = r.interruptions,
            lat_min_us = l.min,
            lat_avg_us = l.avg,
            lat_max_us = l.max,
            "capture 1s"
        ),
        None => info!(
            target: "khraycorder::stats",
            acquired = r.acquired,
            mouse_only = r.mouse_only,
            timeouts = r.timeouts,
            interruptions = r.interruptions,
            "capture 1s (no new frames)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_UNSUPPORTED,
    };

    #[test]
    fn recoverable_errors_keep_the_device() {
        for code in [
            DXGI_ERROR_ACCESS_LOST,
            E_ACCESSDENIED,
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
            DXGI_ERROR_SESSION_DISCONNECTED,
            DXGI_ERROR_INVALID_CALL,
        ] {
            assert_eq!(rebuild_for(code), Rebuild::Duplication, "{}", Hr(code));
        }
    }

    #[test]
    fn device_errors_rebuild_everything() {
        for code in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_UNSUPPORTED,
        ] {
            assert_eq!(rebuild_for(code), Rebuild::Everything, "{}", Hr(code));
        }
    }
}
