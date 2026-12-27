//! The main window's live preview: a low-rate capture of the chosen source
//! drawn into a small swap chain on the window, scaled by the same
//! fixed-function video processor as recording (no shaders).
//!
//! It runs on its own thread and only while shown: the window stops it when
//! it is hidden, minimised or closed, and (by default) when recording
//! starts. Stopping never blocks the UI thread: the thread is told to stop
//! and the next preview waits for it before taking the swap chain, because
//! DXGI may send messages to the window while it works, and joining on the
//! UI thread could deadlock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use capture::dxgi::{D3dDevice, DuplicationDesc};
use capture::frame::FrameInfo;
use capture::topology::OutputSelector;
use capture::{CaptureConfig, FrameSink, SinkError, WindowCaptureConfig};
use convert::{InputDesc, VideoConverter};
use tracing::{info, warn};
use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

/// Preview frame rate: enough to frame a shot, light on DWM and the GPU.
pub const PREVIEW_FPS: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSource {
    /// The primary display (Desktop Duplication).
    Display,
    /// One window (`HWND` value; Windows.Graphics.Capture).
    Window(isize),
}

pub struct Preview {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Preview {
    /// Starts previewing `source` into the child window `target` (its client
    /// size, in pixels, is `size`). `previous`: a stopped preview whose
    /// thread may still be finishing.
    pub fn start(
        target: HWND,
        size: (u32, u32),
        source: PreviewSource,
        previous: Option<Preview>,
    ) -> Preview {
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let prev_thread = previous.and_then(|mut p| {
            p.stop.store(true, Ordering::SeqCst);
            p.thread.take()
        });
        let target = target.0 as isize;
        let thread = {
            let stop = Arc::clone(&stop);
            let failed = Arc::clone(&failed);
            thread::Builder::new()
                .name("preview".into())
                .spawn(move || {
                    if let Some(t) = prev_thread {
                        let _ = t.join(); // releases its swap chain first
                    }
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut sink = PreviewSink {
                        drawer: PreviewDrawer::new(target, size),
                        stop: Arc::clone(&stop),
                    };
                    let result = match source {
                        PreviewSource::Display => capture::run(
                            &CaptureConfig {
                                output: OutputSelector::Primary,
                                fps: PREVIEW_FPS,
                                cursor: false,
                                allow_nvidia: crate::hardware::nvenc_available(),
                            },
                            &stop,
                            &mut sink,
                        )
                        .map(|_| ()),
                        PreviewSource::Window(window) => capture::run_window(
                            &WindowCaptureConfig {
                                window,
                                fps: PREVIEW_FPS,
                                cursor: true,
                                allow_nvidia: crate::hardware::nvenc_available(),
                            },
                            &stop,
                            &mut sink,
                        )
                        .map(|_| ()),
                    };
                    if let Err(e) = result {
                        if !stop.load(Ordering::SeqCst) {
                            warn!(error = %e, "preview stopped");
                            failed.store(true, Ordering::SeqCst);
                        }
                    }
                    info!(frames = sink.drawer.frames, "preview thread done");
                })
                .ok()
        };
        if thread.is_none() {
            failed.store(true, Ordering::SeqCst);
        }
        info!(?source, width = size.0, height = size.1, "preview on");
        Preview {
            stop,
            failed,
            thread,
        }
    }

    /// Tells the thread to stop; doesn't wait (see the module notes). Pass
    /// the result to the next [`start`](Self::start).
    pub fn stop(self) -> Preview {
        self.stop.store(true, Ordering::SeqCst);
        info!("preview off");
        self
    }

    /// The thread has ended (after [`stop`](Self::stop), or by itself).
    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Capture could not start or ended by itself (e.g. the window closed).
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
            || self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }
}

/// Draws captured frames into a window's swap chain, scaled and letterboxed
/// by the video processor. Used by the standalone preview and, while a
/// recording or the replay buffer runs, by the recording sink itself (one
/// Desktop Duplication per process: a second one fails).
pub struct PreviewDrawer {
    target: isize,
    size: (u32, u32),
    device: Option<ID3D11Device>,
    swap: Option<IDXGISwapChain1>,
    conv: Option<VideoConverter>,
    pub frames: u64,
    /// The window is gone (Present failed).
    pub dead: bool,
}

impl PreviewDrawer {
    pub fn new(target: isize, size: (u32, u32)) -> Self {
        Self {
            target,
            size,
            device: None,
            swap: None,
            conv: None,
            frames: 0,
            dead: false,
        }
    }

    /// (Re)binds to the capture device and input. Makes the swap chain if
    /// needed; that fails while another one (a preview still finishing)
    /// owns the window.
    pub fn start(&mut self, device: &ID3D11Device, input: InputDesc) -> Result<(), SinkError> {
        if self.device.as_ref() != Some(device) || self.swap.is_none() {
            self.conv = None;
            self.swap = None; // release before making a new one for the window
            self.swap = Some(create_swap_chain(device, self.target, self.size)?);
            self.device = Some(device.clone());
        }
        self.conv = Some(VideoConverter::new_preview(device, input, self.size)?);
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.swap.is_some() && self.conv.is_some()
    }

    pub fn draw(&mut self, texture: &ID3D11Texture2D) {
        let (Some(swap), Some(conv)) = (self.swap.as_ref(), self.conv.as_mut()) else {
            return;
        };
        // SAFETY: valid swap chain; buffer 0 is the current back buffer.
        let buffer: windows::core::Result<ID3D11Texture2D> = unsafe { swap.GetBuffer(0) };
        let Ok(buffer) = buffer else {
            self.dead = true;
            return;
        };
        if conv.convert(texture, &buffer, 0, None).is_err() {
            return;
        }
        // SAFETY: valid swap chain; no sync interval (DWM composes it).
        if unsafe { swap.Present(0, DXGI_PRESENT(0)) }.is_err() {
            self.dead = true;
            return;
        }
        self.frames += 1;
    }
}

impl Drop for PreviewDrawer {
    /// Leaves the box black instead of frozen on the last frame (the
    /// window keeps showing the last presented picture otherwise). Runs once
    /// per preview stop, never per frame.
    fn drop(&mut self) {
        if self.dead {
            return;
        }
        let (Some(swap), Some(device)) = (self.swap.as_ref(), self.device.as_ref()) else {
            return;
        };
        // SAFETY: valid device and swap chain; the view is created on and
        // used with the same device, and released before the swap chain.
        unsafe {
            let Ok(buffer) = swap.GetBuffer::<ID3D11Texture2D>(0) else {
                return;
            };
            let mut rtv = None;
            if device
                .CreateRenderTargetView(&buffer, None, Some(&mut rtv))
                .is_err()
            {
                return;
            }
            let (Some(rtv), Ok(ctx)) = (rtv, device.GetImmediateContext()) else {
                return;
            };
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            let _ = swap.Present(0, DXGI_PRESENT(0));
        }
    }
}

/// The standalone preview's sink: draws every frame (the capture loop caps
/// them at [`PREVIEW_FPS`]).
struct PreviewSink {
    drawer: PreviewDrawer,
    stop: Arc<AtomicBool>,
}

impl FrameSink for PreviewSink {
    fn on_start(&mut self, device: &D3dDevice, desc: &DuplicationDesc) -> Result<(), SinkError> {
        let input = InputDesc {
            width: desc.width,
            height: desc.height,
            rotation: crate::sink::rotation(desc.rotation),
            crop: None,
        };
        // A recording that just ended may still hold the window's swap
        // chain for a moment: retry for up to 2 s.
        let mut tries = 0;
        loop {
            match self.drawer.start(device.device(), input) {
                Ok(()) => return Ok(()),
                Err(e) if tries < 20 && !self.stop.load(Ordering::SeqCst) => {
                    tries += 1;
                    if tries == 1 {
                        info!(error = %e, "preview waiting for the window");
                    }
                    thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn on_frame(&mut self, texture: &ID3D11Texture2D, _info: &FrameInfo) {
        self.drawer.draw(texture);
    }

    fn draws_cursor(&self) -> bool {
        false
    }

    fn finished(&self) -> bool {
        self.drawer.dead
    }
}

/// A flip-model swap chain for the child window `target`.
fn create_swap_chain(
    device: &ID3D11Device,
    target: isize,
    (width, height): (u32, u32),
) -> windows::core::Result<IDXGISwapChain1> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: valid DXGI device and adapter; desc lives for the call; the
    // window handle is checked by DXGI (fails if it is gone).
    unsafe {
        let adapter: IDXGIAdapter = dxgi.GetAdapter()?;
        let factory: IDXGIFactory2 = adapter.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let hwnd = HWND(target as *mut core::ffi::c_void);
        let swap = factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None)?;
        let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        Ok(swap)
    }
}
