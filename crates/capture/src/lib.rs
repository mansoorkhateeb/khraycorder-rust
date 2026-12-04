//! Screen capture: adapter/output selection and DXGI Desktop Duplication.
//!
//! Layout:
//! - `dxgi` and `sys` hold every `unsafe` call (DXGI/D3D11, QPC, MMCSS, DPI).
//! - `topology`, `limiter`, `stats`, `backoff` are pure logic with unit tests.
//! - `session` is the capture loop, written against the safe wrappers.

mod backoff;
pub mod cursor;
pub mod dxgi;
mod error;
pub mod frame;
mod limiter;
mod session;
pub mod stats;
pub mod sys;
pub mod topology;

pub use error::CaptureError;
pub use session::{run, CaptureConfig, FrameSink, SinkError};
pub use stats::Report;
/// Re-exported so consumers name the same type the sink receives.
pub use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
