//! Container writing and the replay buffer. Pure Rust, no Windows APIs:
//! the fragmented-MP4 writer and the in-RAM ring of encoded packets.

pub mod mp4;
pub mod replay;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    /// HEVC Main (8-bit 4:2:0): the most Kaby Lake Quick Sync can encode.
    Hevc,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }
}
