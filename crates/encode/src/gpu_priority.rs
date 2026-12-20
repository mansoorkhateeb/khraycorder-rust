//! Optional GPU scheduling priority while an encoder session runs (config
//! `recording.gpu_priority`, off by default).
//!
//! Why it exists: with a game running, the Intel MFT's GPU work waited behind
//! everything else on the iGPU and encoded only ~24-36 of 60 fps (CLAUDE.md,
//! "Encoder throughput under a game"). OBS does the same two calls, but only
//! on non-Intel adapters. On Optimus the Intel GPU also composites the game's
//! frames, so this can cost game FPS: it is opt-in and must be measured.
//!
//! What it does, only for the session's lifetime:
//! - process GPU scheduling class HIGH (`D3DKMTSetProcessSchedulingPriorityClass`;
//!   covers every context of the process, including any the MFT creates).
//!   REALTIME would need admin and never yields, so we don't ask for it;
//! - `IDXGIDevice::SetGPUThreadPriority(7)` on the capture/encode device.
//!
//! Both are put back when the guard drops.

use tracing::{info, warn};
use windows::core::Interface;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMTGetProcessSchedulingPriorityClass, D3DKMTSetProcessSchedulingPriorityClass,
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
    D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::GetCurrentProcess;

/// Highest relative GPU thread priority (range -7..=7, 0 = normal).
const THREAD_PRIORITY: i32 = 7;

/// Restores the previous priorities on drop.
pub(crate) struct GpuPriority {
    /// The class before we raised it, if we did.
    previous_class: Option<D3DKMT_SCHEDULINGPRIORITYCLASS>,
    /// The device and its priority before we raised it, if we did.
    device: Option<(IDXGIDevice, i32)>,
}

impl GpuPriority {
    /// Raises both priorities as far as Windows allows; logs what took effect.
    /// Never fails the recording.
    pub(crate) fn raise(device: &ID3D11Device) -> Self {
        let previous_class = raise_class();
        let device = match device.cast::<IDXGIDevice>() {
            Ok(dxgi) => raise_thread(dxgi),
            Err(e) => {
                warn!(error = %e, "GPU priority: no IDXGIDevice");
                None
            }
        };
        info!(
            class_high = previous_class.is_some(),
            thread_priority = device.as_ref().map_or(0, |(d, _)| current_thread(d)),
            "GPU priority raised for this recording (experimental)"
        );
        Self {
            previous_class,
            device,
        }
    }
}

fn raise_class() -> Option<D3DKMT_SCHEDULINGPRIORITYCLASS> {
    let mut previous = D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL;
    // SAFETY: pseudo handle of this process; valid out-pointer.
    let got =
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut previous) };
    if got.is_err() {
        previous = D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL;
    }
    if previous.0 >= D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH.0 {
        return None; // already high or above: leave it alone
    }
    // SAFETY: pseudo handle of this process; plain enum value.
    let status = unsafe {
        D3DKMTSetProcessSchedulingPriorityClass(
            GetCurrentProcess(),
            D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
        )
    };
    if status.is_ok() {
        Some(previous)
    } else {
        warn!(
            status = format!("{:#010x}", status.0),
            "GPU priority: scheduling class HIGH refused"
        );
        None
    }
}

fn raise_thread(dxgi: IDXGIDevice) -> Option<(IDXGIDevice, i32)> {
    let before = current_thread(&dxgi);
    // SAFETY: valid device; value in the documented relative range.
    match unsafe { dxgi.SetGPUThreadPriority(THREAD_PRIORITY) } {
        Ok(()) => Some((dxgi, before)),
        Err(e) => {
            warn!(error = %e, "GPU priority: SetGPUThreadPriority refused");
            None
        }
    }
}

fn current_thread(dxgi: &IDXGIDevice) -> i32 {
    // SAFETY: valid device.
    unsafe { dxgi.GetGPUThreadPriority() }.unwrap_or(0)
}

impl Drop for GpuPriority {
    fn drop(&mut self) {
        if let Some((dxgi, before)) = self.device.take() {
            // SAFETY: valid device; value read from it earlier.
            let _ = unsafe { dxgi.SetGPUThreadPriority(before) };
        }
        if let Some(class) = self.previous_class.take() {
            // SAFETY: pseudo handle of this process; value read earlier.
            let _ = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) };
        }
        info!("GPU priority restored");
    }
}
