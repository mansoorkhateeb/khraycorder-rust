//! Tray icon pictures, drawn in code (no image files): straight-alpha BGRA,
//! anti-aliased by 4x4 supersampling. Pure; `tray` turns them into HICONs.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    /// Grey ring: running, not recording.
    Idle,
    /// Green ring: the replay buffer is running (capturing, not recording).
    Replay,
    /// Red dot: recording.
    Recording,
    /// Amber pause bars: recording, paused.
    Paused,
}

const GREY: [u8; 3] = [0xB0, 0xB0, 0xB0]; // BGR
const GREEN: [u8; 3] = [0x50, 0xC8, 0x3C];
const RED: [u8; 3] = [0x35, 0x39, 0xE5];
const AMBER: [u8; 3] = [0x00, 0xB3, 0xFF];

/// `size`×`size` BGRA pixels, rows top to bottom.
pub fn pixels(kind: IconKind, size: u32) -> Vec<u8> {
    let s = size as f32;
    let (cx, cy) = (s / 2.0, s / 2.0);
    let r = s * 0.42;
    let inside = |x: f32, y: f32| -> Option<[u8; 3]> {
        let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        match kind {
            IconKind::Idle | IconKind::Replay => {
                let colour = if kind == IconKind::Idle { GREY } else { GREEN };
                (d <= r && d >= r - (s * 0.14).max(1.5)).then_some(colour)
            }
            IconKind::Recording => (d <= r).then_some(RED),
            IconKind::Paused => {
                let (bw, gap, h) = (s * 0.22, s * 0.16, s * 0.70);
                let top = cy - h / 2.0;
                let left1 = cx - gap / 2.0 - bw;
                let left2 = cx + gap / 2.0;
                let in_y = y >= top && y <= top + h;
                let in_x = (x >= left1 && x <= left1 + bw) || (x >= left2 && x <= left2 + bw);
                (in_x && in_y).then_some(AMBER)
            }
        }
    };

    const SUB: u32 = 4;
    let n = size as usize;
    let mut out = vec![0u8; n * n * 4];
    for py in 0..size {
        for px in 0..size {
            let mut hits = 0u32;
            let mut colour = [0u8; 3];
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = px as f32 + (sx as f32 + 0.5) / SUB as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SUB as f32;
                    if let Some(c) = inside(x, y) {
                        hits += 1;
                        colour = c;
                    }
                }
            }
            if hits > 0 {
                let o = (py as usize * n + px as usize) * 4;
                out[o..o + 3].copy_from_slice(&colour);
                out[o + 3] = (hits * 255 / (SUB * SUB)) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(p: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let o = ((y * size + x) * 4) as usize;
        p[o..o + 4].try_into().unwrap()
    }

    #[test]
    fn recording_is_a_red_dot() {
        let p = pixels(IconKind::Recording, 16);
        assert_eq!(p.len(), 16 * 16 * 4);
        assert_eq!(px(&p, 16, 8, 8), [0x35, 0x39, 0xE5, 255]);
        // Corners transparent; anti-aliased edge has partial alpha.
        assert_eq!(px(&p, 16, 0, 0)[3], 0);
        assert!(p.chunks(4).any(|c| c[3] > 0 && c[3] < 255));
    }

    #[test]
    fn replay_ring_is_green() {
        let p = pixels(IconKind::Replay, 20);
        assert_eq!(px(&p, 20, 10, 10)[3], 0);
        assert_eq!(px(&p, 20, 10, 2), [0x50, 0xC8, 0x3C, 255]);
    }

    #[test]
    fn idle_ring_has_a_hole() {
        let p = pixels(IconKind::Idle, 20);
        assert_eq!(px(&p, 20, 10, 10)[3], 0);
        assert_eq!(px(&p, 20, 10, 2)[3], 255);
    }

    #[test]
    fn paused_bars_have_a_gap() {
        let p = pixels(IconKind::Paused, 16);
        assert_eq!(px(&p, 16, 8, 8)[3], 0); // gap between the bars
        assert_eq!(px(&p, 16, 5, 8), [0x00, 0xB3, 0xFF, 255]);
        assert_eq!(px(&p, 16, 8, 0)[3], 0);
    }
}
