//! Thin wrappers over DXGI and Direct3D 11. Every `unsafe` call into those
//! APIs in this crate lives in this module.

use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, E_ACCESSDENIED, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_IDENTITY,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
};

use crate::cursor::{CursorImage, CursorPos, ShapeKind};
use crate::error::WinContext;
use crate::frame::FrameInfo;
use crate::topology::{AdapterInfo, OutputInfo, OutputSelector, Rect, Rotation, Selection};
use crate::CaptureError;

/// `DXGI_ADAPTER_FLAG_SOFTWARE` from dxgi.h.
const ADAPTER_FLAG_SOFTWARE: u32 = 2;

// ---------------------------------------------------------------------------
// Topology
// ---------------------------------------------------------------------------

/// A snapshot of adapters and outputs, with the COM handles kept alongside
/// the plain-data description. Re-enumerate (new factory) after any display
/// topology change: a DXGI factory caches what it saw at creation.
pub struct Topology {
    info: Vec<AdapterInfo>,
    com: Vec<(IDXGIAdapter1, Vec<IDXGIOutput>)>,
}

impl Topology {
    pub fn enumerate() -> Result<Self, CaptureError> {
        // SAFETY: no preconditions; returns an owned COM pointer.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.win_context("CreateDXGIFactory1")?;

        let mut info = Vec::new();
        let mut com = Vec::new();
        for ai in 0u32.. {
            // SAFETY: valid factory; an index past the end returns DXGI_ERROR_NOT_FOUND.
            let adapter = match unsafe { factory.EnumAdapters1(ai) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(source) => {
                    return Err(CaptureError::Windows {
                        context: "IDXGIFactory1::EnumAdapters1",
                        source,
                    })
                }
            };
            // SAFETY: valid adapter.
            let desc = unsafe { adapter.GetDesc1() }.win_context("IDXGIAdapter1::GetDesc1")?;

            let mut outputs = Vec::new();
            let mut output_handles = Vec::new();
            for oi in 0u32.. {
                // SAFETY: valid adapter; an index past the end returns DXGI_ERROR_NOT_FOUND.
                let output = match unsafe { adapter.EnumOutputs(oi) } {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(source) => {
                        return Err(CaptureError::Windows {
                            context: "IDXGIAdapter::EnumOutputs",
                            source,
                        })
                    }
                };
                // SAFETY: valid output.
                let od = unsafe { output.GetDesc() }.win_context("IDXGIOutput::GetDesc")?;
                outputs.push(OutputInfo {
                    name: wide_to_string(&od.DeviceName),
                    rect: rect(od.DesktopCoordinates),
                    attached: od.AttachedToDesktop.as_bool(),
                    rotation: rotation(od.Rotation),
                });
                output_handles.push(output);
            }

            let luid = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                | u64::from(desc.AdapterLuid.LowPart);
            info.push(AdapterInfo {
                name: wide_to_string(&desc.Description),
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                luid,
                dedicated_video_memory: desc.DedicatedVideoMemory as u64,
                shared_system_memory: desc.SharedSystemMemory as u64,
                software: desc.Flags & ADAPTER_FLAG_SOFTWARE != 0,
                outputs,
            });
            com.push((adapter, output_handles));
        }
        Ok(Self { info, com })
    }

    pub fn adapters(&self) -> &[AdapterInfo] {
        &self.info
    }

    pub fn select(
        &self,
        selector: OutputSelector,
        allow_nvidia: bool,
    ) -> Result<Selection, CaptureError> {
        crate::topology::select(&self.info, selector, allow_nvidia)
    }

    /// A device on the selected adapter without capturing (encoder self-test).
    pub fn create_device(&self, s: Selection) -> Result<D3dDevice, CaptureError> {
        let (adapter, _) = self.com.get(s.adapter).ok_or(CaptureError::Unexpected(
            "selection does not match enumerated handles",
        ))?;
        D3dDevice::create_on(adapter)
    }

    pub(crate) fn handles(&self, s: Selection) -> Option<(&IDXGIAdapter1, &IDXGIOutput)> {
        let (adapter, outputs) = self.com.get(s.adapter)?;
        Some((adapter, outputs.get(s.output)?))
    }
}

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

fn rect(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn rotation(r: DXGI_MODE_ROTATION) -> Rotation {
    match r {
        DXGI_MODE_ROTATION_IDENTITY => Rotation::Identity,
        DXGI_MODE_ROTATION_ROTATE90 => Rotation::Rotate90,
        DXGI_MODE_ROTATION_ROTATE180 => Rotation::Rotate180,
        DXGI_MODE_ROTATION_ROTATE270 => Rotation::Rotate270,
        _ => Rotation::Unspecified,
    }
}

fn format_name(f: DXGI_FORMAT) -> &'static str {
    match f {
        DXGI_FORMAT_B8G8R8A8_UNORM => "B8G8R8A8_UNORM",
        DXGI_FORMAT_R10G10B10A2_UNORM => "R10G10B10A2_UNORM",
        DXGI_FORMAT_R16G16B16A16_FLOAT => "R16G16B16A16_FLOAT",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// Device
// ---------------------------------------------------------------------------

/// D3D11 device created on one explicit adapter (never the default adapter).
pub struct D3dDevice {
    device: ID3D11Device,
    // Kept for milestone 2 (video processor) and 3 (MF device manager).
    #[allow(dead_code)]
    context: ID3D11DeviceContext,
    feature_level: D3D_FEATURE_LEVEL,
}

impl D3dDevice {
    pub(crate) fn create_on(adapter: &IDXGIAdapter1) -> Result<Self, CaptureError> {
        const LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        // SAFETY: adapter is a valid COM pointer; the driver type must be
        // UNKNOWN when an adapter is passed; out-pointers live for the call.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                // VIDEO_SUPPORT: needed by ID3D11VideoDevice (M2) and the MF hardware MFT (M3).
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&LEVELS),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut feature_level),
                Some(&mut context),
            )
        }
        .win_context("D3D11CreateDevice")?;
        let (Some(device), Some(context)) = (device, context) else {
            return Err(CaptureError::Unexpected(
                "D3D11CreateDevice succeeded but returned no device",
            ));
        };

        // Media Foundation (M3) uses the device from its own threads.
        let mt: ID3D11Multithread = context.cast().win_context("query ID3D11Multithread")?;
        // SAFETY: valid interface; only flips an internal flag.
        let _previous = unsafe { mt.SetMultithreadProtected(BOOL::from(true)) };

        Ok(Self {
            device,
            context,
            feature_level,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn feature_level_name(&self) -> &'static str {
        match self.feature_level {
            D3D_FEATURE_LEVEL_11_1 => "11_1",
            D3D_FEATURE_LEVEL_11_0 => "11_0",
            _ => "other",
        }
    }
}

// ---------------------------------------------------------------------------
// Desktop Duplication
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct DuplicationDesc {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub format: &'static str,
    pub rotation: Rotation,
    /// True means DWM hands us a CPU-side image: a slow path we must not be on.
    pub image_in_system_memory: bool,
    /// Which API created it: `DuplicateOutput1` or `DuplicateOutput`.
    pub api: &'static str,
}

pub enum Acquired {
    Frame(FrameInfo),
    /// Nothing changed within the timeout. Normal for VFR, not an error.
    Timeout,
}

/// One Desktop Duplication session. Follows Microsoft's recommended pattern:
/// hold the acquired frame and release it just before the next acquire.
pub struct Duplication {
    dup: IDXGIOutputDuplication,
    desc: DuplicationDesc,
    holding: bool,
    texture: Option<ID3D11Texture2D>,
}

impl Duplication {
    pub(crate) fn new(output: &IDXGIOutput, device: &ID3D11Device) -> windows::core::Result<Self> {
        let (dup, api) = match output.cast::<IDXGIOutput5>() {
            Ok(output5) => {
                // SAFETY: valid output and device; the format slice outlives the call.
                // Requires per-monitor DPI awareness (set in sys::enable_per_monitor_dpi_awareness).
                match unsafe { output5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) }
                {
                    Ok(d) => (d, "DuplicateOutput1"),
                    // Secure desktop / UAC: a real state, not an API mismatch. Don't mask it.
                    Err(e) if e.code() == E_ACCESSDENIED => return Err(e),
                    Err(_) => (duplicate_legacy(output, device)?, "DuplicateOutput"),
                }
            }
            Err(_) => (duplicate_legacy(output, device)?, "DuplicateOutput"),
        };

        // SAFETY: valid duplication interface; GetDesc only reads its state.
        let d: DXGI_OUTDUPL_DESC = unsafe { dup.GetDesc() };
        let rr = d.ModeDesc.RefreshRate;
        let desc = DuplicationDesc {
            width: d.ModeDesc.Width,
            height: d.ModeDesc.Height,
            refresh_hz: if rr.Denominator == 0 {
                0.0
            } else {
                f64::from(rr.Numerator) / f64::from(rr.Denominator)
            },
            format: format_name(d.ModeDesc.Format),
            rotation: rotation(d.Rotation),
            image_in_system_memory: d.DesktopImageInSystemMemory.as_bool(),
            api,
        };
        Ok(Self {
            dup,
            desc,
            holding: false,
            texture: None,
        })
    }

    pub fn desc(&self) -> &DuplicationDesc {
        &self.desc
    }

    /// Releases the previously held frame (if any), then waits up to
    /// `timeout_ms` for the next one. Hot path: no allocations.
    pub(crate) fn acquire(&mut self, timeout_ms: u32) -> windows::core::Result<Acquired> {
        self.release()?;

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: no frame is held (released above); out-pointers live for the call.
        match unsafe {
            self.dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquired::Timeout),
            Err(e) => return Err(e),
        }
        self.holding = true;
        // QueryInterface only: no allocation. Valid until the next acquire/release.
        self.texture = resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok());

        let p = info.PointerPosition;
        Ok(Acquired::Frame(FrameInfo {
            last_present_qpc: info.LastPresentTime,
            last_mouse_update_qpc: info.LastMouseUpdateTime,
            accumulated_frames: info.AccumulatedFrames,
            rects_coalesced: info.RectsCoalesced.as_bool(),
            protected_content_masked: info.ProtectedContentMaskedOut.as_bool(),
            pointer: CursorPos {
                visible: p.Visible.as_bool(),
                x: p.Position.x,
                y: p.Position.y,
            },
            pointer_shape_size: info.PointerShapeBufferSize,
            time_qpc: info.LastPresentTime,
            cursor: CursorPos::default(),
        }))
    }

    /// Fetches the new pointer shape of the held frame into `out`, using
    /// `raw` as scratch. Only call when the frame reported a shape change
    /// (rare: not per frame). `Ok(false)`: unknown or malformed shape.
    pub(crate) fn pointer_shape(
        &self,
        size: u32,
        raw: &mut Vec<u8>,
        out: &mut CursorImage,
    ) -> windows::core::Result<bool> {
        if raw.len() < size as usize {
            raw.resize(size as usize, 0);
        }
        let mut required = 0u32;
        let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: a frame is held (shape data belongs to it); `raw` has at
        // least `size` writable bytes; out-pointers live for the call.
        unsafe {
            self.dup
                .GetFramePointerShape(size, raw.as_mut_ptr().cast(), &mut required, &mut si)
        }?;
        let Some(kind) = ShapeKind::from_dxgi(si.Type) else {
            return Ok(false);
        };
        let len = (required as usize).min(raw.len());
        Ok(crate::cursor::convert_shape(
            kind,
            si.Width,
            si.Height,
            si.Pitch,
            &raw[..len],
            out,
        ))
    }

    /// The desktop image of the frame currently held (BGRA, GPU memory).
    pub fn texture(&self) -> Option<&ID3D11Texture2D> {
        self.texture.as_ref()
    }

    pub(crate) fn release(&mut self) -> windows::core::Result<()> {
        self.texture = None;
        if self.holding {
            self.holding = false;
            // SAFETY: a frame is held by this duplication.
            unsafe { self.dup.ReleaseFrame() }?;
        }
        Ok(())
    }
}

impl Drop for Duplication {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn duplicate_legacy(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> windows::core::Result<IDXGIOutputDuplication> {
    let output1: IDXGIOutput1 = output.cast()?;
    // SAFETY: valid output and device.
    unsafe { output1.DuplicateOutput(device) }
}
