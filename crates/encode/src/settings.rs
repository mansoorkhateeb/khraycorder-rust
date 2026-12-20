//! Encoder settings and their derived values. Pure, unit-tested.

pub use mux::Codec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSettings {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// Nominal rate (the fps cap). Actual output is variable frame rate.
    pub fps: u32,
    /// 1–100, for quality-based rate control. Higher = better/larger.
    pub quality: u32,
    pub gop_seconds: u32,
    /// Quick Sync low-latency mode. Off by default: measured on HD 620 it
    /// keeps one frame in flight (~30 ms each), capping encoding at ~33 fps.
    pub low_latency: bool,
    /// Raise GPU scheduling priority while the session runs (experimental,
    /// off by default; see `gpu_priority.rs`).
    pub gpu_priority: bool,
}

impl VideoSettings {
    pub fn gop_frames(&self) -> u32 {
        (self.fps * self.gop_seconds).max(1)
    }

    /// Only used if the encoder rejects quality mode (fallback to VBR), and
    /// as the nominal MF_MT_AVG_BITRATE the sink writer insists on.
    pub fn fallback_bitrate(&self) -> u32 {
        // ~0.1 bit/pixel at the nominal rate for H.264, scaled by quality;
        // HEVC needs ~30% less for the same look.
        let pixels_per_sec = u64::from(self.width) * u64::from(self.height) * u64::from(self.fps);
        let base = pixels_per_sec / 10;
        let scaled = base * u64::from(self.quality.clamp(1, 100)) / 70;
        let scaled = match self.codec {
            Codec::H264 => scaled,
            Codec::Hevc => scaled * 7 / 10,
        };
        scaled.clamp(500_000, 50_000_000) as u32
    }

    /// Frame duration in 100 ns units at the nominal rate.
    pub fn frame_duration_hns(&self) -> i64 {
        10_000_000 / i64::from(self.fps.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(codec: Codec, quality: u32) -> VideoSettings {
        VideoSettings {
            codec,
            width: 1920,
            height: 1080,
            fps: 60,
            quality,
            gop_seconds: 2,
            low_latency: false,
            gpu_priority: false,
        }
    }

    #[test]
    fn gop_is_two_seconds() {
        assert_eq!(s(Codec::H264, 70).gop_frames(), 120);
    }

    #[test]
    fn bitrate_scales_and_clamps() {
        let h264 = s(Codec::H264, 70).fallback_bitrate();
        assert_eq!(h264, 12_441_600);
        assert!(s(Codec::Hevc, 70).fallback_bitrate() < h264);
        assert!(s(Codec::H264, 100).fallback_bitrate() > h264);
        let tiny = VideoSettings {
            width: 16,
            height: 16,
            fps: 1,
            ..s(Codec::H264, 1)
        };
        assert_eq!(tiny.fallback_bitrate(), 500_000);
    }

    #[test]
    fn frame_duration() {
        assert_eq!(s(Codec::H264, 70).frame_duration_hns(), 166_666);
    }
}
