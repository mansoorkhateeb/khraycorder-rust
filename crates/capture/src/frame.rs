use crate::cursor::CursorPos;

/// What Desktop Duplication told us about one acquired frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameInfo {
    /// QPC time of the last desktop present folded into this frame. 0 when
    /// only the mouse moved.
    pub last_present_qpc: i64,
    /// QPC time of the last pointer move/visibility change; 0 if none.
    pub last_mouse_update_qpc: i64,
    /// Number of desktop presents since the last acquire. 0 = mouse-only update.
    pub accumulated_frames: u32,
    pub rects_coalesced: bool,
    pub protected_content_masked: bool,
    /// Pointer position (valid only if `last_mouse_update_qpc != 0`).
    pub pointer: CursorPos,
    /// Non-zero when the pointer shape changed: bytes needed to fetch it.
    pub pointer_shape_size: u32,
    /// When this frame's content became current: the present time, or the
    /// mouse time for a pointer-only update. Set by the capture loop.
    pub time_qpc: i64,
    /// Where to draw the cursor in this frame (current state, set by the
    /// capture loop). `visible == false`: don't draw it.
    pub cursor: CursorPos,
}
