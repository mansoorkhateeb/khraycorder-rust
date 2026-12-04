//! Mouse cursor state and shape conversion. Pure, unit-tested; the DXGI
//! calls that fill it are in `dxgi`.
//!
//! Desktop Duplication reports the pointer separately from the desktop image
//! (which never contains it). Shapes come in three formats; all are turned
//! into straight-alpha BGRA so the video processor can blend them. XOR
//! ("invert the screen") pixels can't be expressed as alpha blending: they
//! become white with a dark outline, which stays visible on any background.

/// Where the pointer is, in pixels of the captured output (top-left of the
/// shape, not the hot spot). Copied into every frame; no allocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorPos {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeKind {
    /// 1 bpp AND mask over 1 bpp XOR mask (height is doubled).
    Monochrome,
    /// 32 bpp BGRA with alpha.
    Color,
    /// 32 bpp BGR; alpha 0 = opaque colour, 0xFF = XOR with the screen.
    MaskedColor,
}

impl ShapeKind {
    pub fn from_dxgi(t: u32) -> Option<Self> {
        match t {
            1 => Some(Self::Monochrome),
            2 => Some(Self::Color),
            4 => Some(Self::MaskedColor),
            _ => None,
        }
    }
}

/// A converted cursor image: straight-alpha BGRA, rows packed (`width * 4`).
#[derive(Debug, Default)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

const INVERT_OUTLINE_ALPHA: u8 = 160;

/// Converts a DXGI pointer shape into `out`. `height` and `pitch` are as
/// DXGI reports them. Reuses `out`'s buffer; called only when the shape
/// changes. `false` if the input is malformed.
pub fn convert_shape(
    kind: ShapeKind,
    width: u32,
    height: u32,
    pitch: u32,
    src: &[u8],
    out: &mut CursorImage,
) -> bool {
    let h = match kind {
        ShapeKind::Monochrome => height / 2,
        _ => height,
    };
    let (w, h, pitch) = (width as usize, h as usize, pitch as usize);
    let needed = match kind {
        ShapeKind::Monochrome => pitch * h * 2,
        _ => pitch * h,
    };
    let row_ok = match kind {
        ShapeKind::Monochrome => pitch * 8 >= w,
        _ => pitch >= w * 4,
    };
    if w == 0 || h == 0 || !row_ok || src.len() < needed {
        return false;
    }
    out.width = w as u32;
    out.height = h as u32;
    out.bgra.clear();
    out.bgra.resize(w * h * 4, 0);
    // Pixels that should invert the screen; outlined in a second pass.
    let mut invert = vec![false; w * h];

    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            let px: [u8; 4] = match kind {
                ShapeKind::Monochrome => {
                    let bit = 0x80 >> (x % 8);
                    let and = src[y * pitch + x / 8] & bit != 0;
                    let xor = src[(y + h) * pitch + x / 8] & bit != 0;
                    match (and, xor) {
                        (false, false) => [0, 0, 0, 255],
                        (false, true) => [255, 255, 255, 255],
                        (true, false) => [0, 0, 0, 0],
                        (true, true) => {
                            invert[y * w + x] = true;
                            [255, 255, 255, 255]
                        }
                    }
                }
                ShapeKind::Color => {
                    let s = y * pitch + x * 4;
                    [src[s], src[s + 1], src[s + 2], src[s + 3]]
                }
                ShapeKind::MaskedColor => {
                    let s = y * pitch + x * 4;
                    let (b, g, r, m) = (src[s], src[s + 1], src[s + 2], src[s + 3]);
                    if m == 0 {
                        [b, g, r, 255]
                    } else if (b, g, r) == (0, 0, 0) {
                        [0, 0, 0, 0] // XOR with 0: no change
                    } else {
                        invert[y * w + x] = true;
                        [255, 255, 255, 255]
                    }
                }
            };
            out.bgra[o..o + 4].copy_from_slice(&px);
        }
    }

    // Dark outline around inverting pixels, on transparent neighbours only.
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            if out.bgra[o + 3] != 0 {
                continue;
            }
            let near = (y.saturating_sub(1)..=(y + 1).min(h - 1))
                .any(|ny| (x.saturating_sub(1)..=(x + 1).min(w - 1)).any(|nx| invert[ny * w + nx]));
            if near {
                out.bgra[o..o + 4].copy_from_slice(&[0, 0, 0, INVERT_OUTLINE_ALPHA]);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(img: &CursorImage, x: usize, y: usize) -> [u8; 4] {
        let o = (y * img.width as usize + x) * 4;
        img.bgra[o..o + 4].try_into().unwrap()
    }

    #[test]
    fn monochrome_truth_table() {
        // 8x1 cursor, pitch 1. AND row then XOR row.
        // x0: AND0 XOR0 black, x1: AND0 XOR1 white, x2: AND1 XOR0 clear, x3: AND1 XOR1 invert.
        let and = 0b0011_1111u8;
        let xor = 0b0101_0000u8;
        let mut img = CursorImage::default();
        assert!(convert_shape(
            ShapeKind::Monochrome,
            8,
            2,
            1,
            &[and, xor],
            &mut img
        ));
        assert_eq!((img.width, img.height), (8, 1));
        assert_eq!(px(&img, 0, 0), [0, 0, 0, 255]);
        assert_eq!(px(&img, 1, 0), [255, 255, 255, 255]);
        assert_eq!(px(&img, 3, 0), [255, 255, 255, 255]); // inverted → white
        assert_eq!(px(&img, 4, 0), [0, 0, 0, INVERT_OUTLINE_ALPHA]); // next to invert
        assert_eq!(px(&img, 6, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn color_is_copied_with_pitch() {
        let src = [1, 2, 3, 4, 9, 9, 9, 9, 5, 6, 7, 8, 9, 9, 9, 9];
        let mut img = CursorImage::default();
        assert!(convert_shape(ShapeKind::Color, 1, 2, 8, &src, &mut img));
        assert_eq!(img.bgra, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn masked_color() {
        let src = [10, 20, 30, 0, 0, 0, 0, 255, 0, 0, 0, 0, 40, 50, 60, 255];
        let mut img = CursorImage::default();
        assert!(convert_shape(
            ShapeKind::MaskedColor,
            4,
            1,
            16,
            &src,
            &mut img
        ));
        assert_eq!(px(&img, 0, 0), [10, 20, 30, 255]); // opaque colour
        assert_eq!(px(&img, 1, 0), [0, 0, 0, 0]); // XOR 0: transparent
        assert_eq!(px(&img, 2, 0), [0, 0, 0, 255]); // opaque black
        assert_eq!(px(&img, 3, 0), [255, 255, 255, 255]); // XOR colour → white
    }

    #[test]
    fn rejects_short_buffers() {
        let mut img = CursorImage::default();
        assert!(!convert_shape(
            ShapeKind::Color,
            4,
            4,
            16,
            &[0; 10],
            &mut img
        ));
        assert!(!convert_shape(
            ShapeKind::Color,
            4,
            4,
            8,
            &[0; 64],
            &mut img
        ));
        assert!(!convert_shape(
            ShapeKind::Monochrome,
            8,
            0,
            1,
            &[],
            &mut img
        ));
    }
}
