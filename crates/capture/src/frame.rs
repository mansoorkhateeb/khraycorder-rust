/// What Desktop Duplication told us about one acquired frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameInfo {
    /// QPC time of the last desktop present folded into this frame. 0 when
    /// only the mouse moved.
    pub last_present_qpc: i64,
    /// Number of desktop presents since the last acquire. 0 = mouse-only update.
    pub accumulated_frames: u32,
    pub rects_coalesced: bool,
    pub protected_content_masked: bool,
}
