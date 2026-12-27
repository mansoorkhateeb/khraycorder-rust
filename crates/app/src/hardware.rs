//! What the GPU driving the primary display can encode with, looked up once.

use std::sync::OnceLock;

use capture::dxgi::Topology;
use capture::topology::OutputSelector;
use encode::{Codec, VENDOR_INTEL, VENDOR_NVIDIA};

#[derive(Debug, Clone, Default)]
pub struct Hardware {
    /// GPU name; empty when no usable display was found.
    pub gpu: String,
    pub vendor_id: u32,
    pub h264: bool,
    pub hevc: bool,
}

/// The primary display's GPU and its encoders. Slow the first time (~100 ms).
pub fn detect() -> &'static Hardware {
    static HARDWARE: OnceLock<Hardware> = OnceLock::new();
    HARDWARE.get_or_init(|| {
        let Ok(topo) = Topology::enumerate() else {
            return Hardware::default();
        };
        // Any vendor here: the point is to describe what is there.
        let Ok(s) = topo.select(OutputSelector::Primary, true) else {
            return Hardware::default();
        };
        let a = &topo.adapters()[s.adapter];
        Hardware {
            gpu: a.name.clone(),
            vendor_id: a.vendor_id,
            h264: encode::has_hardware_encoder(a.vendor_id, Codec::H264),
            hevc: encode::has_hardware_encoder(a.vendor_id, Codec::Hevc),
        }
    })
}

/// Whether NVIDIA's driver registered an NVENC encoder. The 940MX has none,
/// so there a display that shows up under NVIDIA is still refused.
pub fn nvenc_available() -> bool {
    static NVENC: OnceLock<bool> = OnceLock::new();
    *NVENC.get_or_init(|| encode::has_hardware_encoder(VENDOR_NVIDIA, Codec::H264))
}

/// The vendor's name for its encoder.
pub fn encoder_name(vendor_id: u32) -> &'static str {
    match vendor_id {
        VENDOR_NVIDIA => "NVENC",
        VENDOR_INTEL => "Quick Sync",
        capture::topology::VENDOR_AMD => "AMD AMF",
        _ => "Hardware encoder",
    }
}

impl Hardware {
    /// One line for the window, e.g. `NVENC on NVIDIA GeForce RTX 2060`.
    pub fn summary(&self) -> String {
        if self.gpu.is_empty() {
            "No display found".into()
        } else if self.h264 {
            format!("{} on {}", encoder_name(self.vendor_id), self.gpu)
        } else {
            format!("No hardware encoder on {}", self.gpu)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_names_the_encoder() {
        let mut h = Hardware {
            gpu: "NVIDIA GeForce RTX 2060".into(),
            vendor_id: VENDOR_NVIDIA,
            h264: true,
            hevc: true,
        };
        assert_eq!(h.summary(), "NVENC on NVIDIA GeForce RTX 2060");
        h.h264 = false;
        assert_eq!(
            h.summary(),
            "No hardware encoder on NVIDIA GeForce RTX 2060"
        );
        assert_eq!(Hardware::default().summary(), "No display found");
    }
}
