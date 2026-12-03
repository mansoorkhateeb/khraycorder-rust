//! Small Win32 wrappers: QPC clock, MMCSS thread registration, DPI awareness.

use windows::core::w;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::error::WinContext;
use crate::CaptureError;

/// QPC ticks per second. Fixed at boot.
pub fn qpc_frequency() -> Result<i64, CaptureError> {
    let mut freq = 0i64;
    // SAFETY: valid out-pointer.
    unsafe { QueryPerformanceFrequency(&mut freq) }.win_context("QueryPerformanceFrequency")?;
    Ok(freq)
}

/// Current QPC time, the same clock DXGI uses for `LastPresentTime`.
#[inline]
pub fn qpc_now() -> i64 {
    let mut t = 0i64;
    // SAFETY: valid out-pointer. QPC cannot fail on Windows XP and later.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    t
}

/// Registers the current thread with MMCSS as a "Capture" task; reverts on drop.
pub struct MmcssGuard(HANDLE);

impl MmcssGuard {
    pub fn register_capture_thread() -> Result<Self, CaptureError> {
        let mut task_index = 0u32;
        // SAFETY: static wide string; valid out-pointer.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task_index) }
            .win_context("AvSetMmThreadCharacteristicsW(\"Capture\")")?;
        Ok(Self(handle))
    }

    pub fn register_audio_thread() -> Result<Self, CaptureError> {
        let mut task_index = 0u32;
        // SAFETY: static wide string; valid out-pointer.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index) }
            .win_context("AvSetMmThreadCharacteristicsW(\"Audio\")")?;
        Ok(Self(handle))
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        // SAFETY: handle came from AvSetMmThreadCharacteristicsW on this thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// Must run before any window or DXGI call. `DuplicateOutput1` requires it.
pub fn enable_per_monitor_dpi_awareness() -> Result<(), CaptureError> {
    // SAFETY: no preconditions; fails harmlessly if awareness was already set.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
        .win_context("SetProcessDpiAwarenessContext")
}
