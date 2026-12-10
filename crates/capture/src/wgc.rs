//! Windows.Graphics.Capture (single-window capture) and window enumeration.
//! Every `unsafe` call for these lives here; `window_session` is the loop.
//!
//! Frames arrive in a free-threaded frame pool. Its `FrameArrived` handler
//! only flips a flag and wakes the capture thread, which then takes the
//! newest frame itself. Frames stay in GPU memory (pool textures, B8G8R8A8).

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::core::{factory, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE, GW_OWNER,
    WS_EX_TOOLWINDOW,
};

use crate::error::WinContext;
use crate::window::WindowInfo;
use crate::CaptureError;

/// Pool buffers. We hold one (until the next frame, so the GPU has finished
/// reading it); the others take new frames meanwhile.
const BUFFERS: i32 = 3;
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

fn hwnd(handle: isize) -> HWND {
    HWND(handle as *mut core::ffi::c_void)
}

// ---------------------------------------------------------------------------
// Window enumeration
// ---------------------------------------------------------------------------

/// Visible, uncloaked, titled top-level windows (what a window picker shows).
pub fn list_windows() -> Vec<WindowInfo> {
    let mut handles: Vec<isize> = Vec::new();
    // SAFETY: the callback only runs during this call, and lparam points at
    // `handles`, which outlives it.
    let _ = unsafe {
        EnumWindows(
            Some(collect_window),
            LPARAM(&mut handles as *mut Vec<isize> as isize),
        )
    };
    handles.into_iter().filter_map(window_info).collect()
}

unsafe extern "system" fn collect_window(h: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the `&mut Vec<isize>` passed by `list_windows`.
    let handles = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
    handles.push(h.0 as isize);
    TRUE
}

fn window_info(handle: isize) -> Option<WindowInfo> {
    let h = hwnd(handle);
    // SAFETY: plain queries on a window handle; they fail harmlessly if the
    // window has gone. Out-pointers live for each call.
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            return None;
        }
        if GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid()) {
            return None; // owned popups/dialogs
        }
        if GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None; // e.g. UWP apps suspended on another virtual desktop
        }
        let len = GetWindowTextLengthW(h);
        if len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(h, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut r = RECT::default();
        let _ = GetClientRect(h, &mut r);
        Some(WindowInfo {
            handle,
            title,
            process_id: pid,
            exe: exe_name(pid).unwrap_or_default(),
            width: (r.right - r.left).max(0) as u32,
            height: (r.bottom - r.top).max(0) as u32,
            minimized: IsIconic(h).as_bool(),
        })
    }
}

/// File name of a process's executable (`RDR2.exe`), if it can be queried.
fn exe_name(pid: u32) -> Option<String> {
    // SAFETY: limited-information access only; the handle is closed below,
    // and the buffer and length outlive the call.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        path.rsplit('\\').next().map(str::to_string)
    }
}

/// Whether the handle still names a window.
pub fn window_exists(handle: isize) -> bool {
    // SAFETY: IsWindow accepts any value.
    unsafe { IsWindow(hwnd(handle)) }.as_bool()
}

/// The window's on-screen size in physical pixels (DWM frame bounds, the
/// area Windows.Graphics.Capture delivers), or `None` while it is minimised.
pub fn window_visible_size(handle: isize) -> Option<(u32, u32)> {
    // SAFETY: IsIconic accepts any value.
    if unsafe { IsIconic(hwnd(handle)) }.as_bool() {
        return None;
    }
    let mut r = RECT::default();
    // SAFETY: `r` is a RECT and the size passed is its size, as
    // DWMWA_EXTENDED_FRAME_BOUNDS requires.
    unsafe {
        DwmGetWindowAttribute(
            hwnd(handle),
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .ok()?;
    let w = u32::try_from(r.right - r.left).ok()?;
    let h = u32::try_from(r.bottom - r.top).ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// GDI device name (`\\.\DISPLAY1`) of the monitor showing most of the window.
pub fn window_monitor_name(handle: isize) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: valid flags; `info` is a MONITORINFOEXW with cbSize set, so
    // GetMonitorInfoW may write the extended struct.
    let ok = unsafe {
        let mon = MonitorFromWindow(hwnd(handle), MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(mon, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO)
    };
    if !ok.as_bool() {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    Some(String::from_utf16_lossy(&info.szDevice[..len]))
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SignalState {
    frame: bool,
    closed: bool,
}

/// Set by WinRT callbacks (other threads), waited on by the capture thread.
#[derive(Default)]
struct Signal {
    state: Mutex<SignalState>,
    cv: Condvar,
}

impl Signal {
    fn set(&self, f: impl FnOnce(&mut SignalState)) {
        if let Ok(mut s) = self.state.lock() {
            f(&mut s);
            self.cv.notify_one();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WgcFrame {
    /// QPC-based time in 100 ns units (`SystemRelativeTime`).
    pub time_hns: i64,
    /// The window's size in this frame; the texture may be larger.
    pub content_width: u32,
    pub content_height: u32,
    pub texture_width: u32,
    pub texture_height: u32,
}

pub(crate) enum WgcNext {
    Frame(WgcFrame),
    Timeout,
    /// The window was closed.
    Closed,
}

pub(crate) struct WindowCapture {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    signal: Arc<Signal>,
    pool_size: SizeInt32,
    held: Option<Direct3D11CaptureFrame>,
    texture: Option<ID3D11Texture2D>,
}

pub fn is_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

impl WindowCapture {
    /// Starts capturing `handle` with `device` (which must be on the adapter
    /// that owns the window's monitor). `cursor`: let WGC draw the pointer.
    pub(crate) fn new(
        device: &ID3D11Device,
        handle: isize,
        cursor: bool,
    ) -> Result<Self, CaptureError> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .win_context("GraphicsCaptureItem interop factory")?;
        // SAFETY: plain interop call; fails cleanly for an invalid handle.
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(hwnd(handle)) }.win_context("CreateForWindow")?;

        let dxgi: IDXGIDevice = device.cast().win_context("ID3D11Device -> IDXGIDevice")?;
        // SAFETY: valid DXGI device; returns a WinRT wrapper around it.
        let winrt = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .win_context("CreateDirect3D11DeviceFromDXGIDevice")?;
        let rt_device: IDirect3DDevice = winrt.cast().win_context("IDirect3DDevice")?;

        let size = item.Size().win_context("GraphicsCaptureItem.Size")?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&rt_device, FORMAT, BUFFERS, size)
                .win_context("Direct3D11CaptureFramePool.CreateFreeThreaded")?;
        let signal = Arc::new(Signal::default());

        let s = Arc::clone(&signal);
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            s.set(|st| st.frame = true);
            Ok(())
        }))
        .win_context("FrameArrived")?;
        let s = Arc::clone(&signal);
        item.Closed(&TypedEventHandler::new(move |_, _| {
            s.set(|st| st.closed = true);
            Ok(())
        }))
        .win_context("GraphicsCaptureItem.Closed")?;

        let session = pool
            .CreateCaptureSession(&item)
            .win_context("CreateCaptureSession")?;
        // Windows 10 2004+; older builds always draw the pointer.
        if let Err(e) = session.SetIsCursorCaptureEnabled(cursor) {
            tracing::debug!(error = %e, "IsCursorCaptureEnabled not supported");
        }
        // Windows 11 only: hides the yellow capture border. On Windows 10 it
        // fails and the border stays (it is not recorded).
        if let Err(e) = session.SetIsBorderRequired(false) {
            tracing::debug!(error = %e, "IsBorderRequired not supported (border stays)");
        }
        session.StartCapture().win_context("StartCapture")?;

        Ok(Self {
            _item: item,
            pool,
            session,
            device: rt_device,
            signal,
            pool_size: size,
            held: None,
            texture: None,
        })
    }

    /// Waits up to `timeout_ms` for a frame and holds the newest one (older
    /// queued frames are returned to the pool). The previously held frame is
    /// released only when a newer one is taken.
    ///
    /// The pool is also checked every `POLL_MS` without waiting for the
    /// signal: `FrameArrived` runs on a normal-priority system thread, and
    /// with a game using every core it fired up to 2.2 s late (measured
    /// 2026-12-09, Valorant). This thread has the MMCSS boost; that one doesn't.
    pub(crate) fn next(&mut self, timeout_ms: u64) -> windows::core::Result<WgcNext> {
        const POLL_MS: u64 = 4;
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        let frame = loop {
            {
                let Ok(guard) = self.signal.state.lock() else {
                    return Ok(WgcNext::Timeout);
                };
                let wait = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(POLL_MS));
                let Ok((mut st, _)) = self
                    .signal
                    .cv
                    .wait_timeout_while(guard, wait, |s| !s.frame && !s.closed)
                else {
                    return Ok(WgcNext::Timeout);
                };
                if st.closed {
                    return Ok(WgcNext::Closed);
                }
                // Cleared before draining, so a frame arriving mid-drain re-signals.
                st.frame = false;
            }

            let mut newest: Option<Direct3D11CaptureFrame> = None;
            loop {
                match self.pool.TryGetNextFrame() {
                    Ok(f) => {
                        if let Some(old) = newest.replace(f) {
                            let _ = old.Close();
                        }
                    }
                    // Null result (nothing queued) maps to an empty error.
                    Err(e) if e.code().is_ok() => break,
                    Err(e) => return Err(e),
                }
            }
            if let Some(f) = newest {
                break f;
            }
            if std::time::Instant::now() >= deadline {
                return Ok(WgcNext::Timeout);
            }
        };

        let time_hns = frame.SystemRelativeTime()?.Duration;
        let content = frame.ContentSize()?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: the surface is a D3D11 texture on our device.
        let tex: ID3D11Texture2D = unsafe { access.GetInterface() }?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture; desc is a valid out-pointer.
        unsafe { tex.GetDesc(&mut desc) };

        self.release();
        self.held = Some(frame);
        self.texture = Some(tex);

        if content != self.pool_size && content.Width > 0 && content.Height > 0 {
            // Window resized: later frames come at the new size. This frame
            // is still used (its content is clipped to the texture).
            self.pool.Recreate(&self.device, FORMAT, BUFFERS, content)?;
            self.pool_size = content;
        }

        Ok(WgcNext::Frame(WgcFrame {
            time_hns,
            content_width: content.Width.max(0) as u32,
            content_height: content.Height.max(0) as u32,
            texture_width: desc.Width,
            texture_height: desc.Height,
        }))
    }

    /// The held frame's texture (BGRA, GPU memory).
    pub(crate) fn texture(&self) -> Option<&ID3D11Texture2D> {
        self.texture.as_ref()
    }

    /// Returns the held frame to the pool.
    pub(crate) fn release(&mut self) {
        self.texture = None;
        if let Some(f) = self.held.take() {
            let _ = f.Close();
        }
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        self.release();
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
