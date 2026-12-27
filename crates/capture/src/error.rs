use std::fmt;

use windows::core::HRESULT;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("no attached display output matches {0} (run with --list)")]
    OutputNotFound(String),

    #[error(
        "the selected display is driven by {name} (vendor {vendor_id:#06x}), which has no \
         hardware video encoder (NVENC) Windows can use. On a desktop: install or update the \
         NVIDIA driver. On a laptop with two GPUs: Windows Settings > Display > Graphics settings, add khraycorder.exe, choose Power saving, \
         then restart khraycorder"
    )]
    WrongAdapter { name: String, vendor_id: u32 },

    #[error("{context} failed: {source} ({hresult})", hresult = Hr(.source.code()))]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },

    #[error("no window matches \"{0}\" (run with --list-windows)")]
    WindowNotFound(String),

    #[error("\"{query}\" matches several windows: \"{titles}\". Use more of the title or #N from --list-windows")]
    AmbiguousWindow { query: String, titles: String },

    #[error("window capture (Windows.Graphics.Capture) is not available: {0}")]
    WindowCaptureUnsupported(&'static str),

    #[error("{0}")]
    Unexpected(&'static str),

    #[error("frame consumer failed: {0}")]
    Sink(#[source] crate::session::SinkError),
}

pub(crate) trait WinContext<T> {
    fn win_context(self, context: &'static str) -> Result<T, CaptureError>;
}

impl<T> WinContext<T> for windows::core::Result<T> {
    fn win_context(self, context: &'static str) -> Result<T, CaptureError> {
        self.map_err(|source| CaptureError::Windows { context, source })
    }
}

/// Displays an HRESULT as `0x887a0026`.
pub(crate) struct Hr(pub HRESULT);

impl fmt::Display for Hr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#010x}", self.0 .0)
    }
}
