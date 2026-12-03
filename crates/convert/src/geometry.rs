//! Pure size/rect arithmetic for the video processor. No FFI.

/// Pixel rectangle: origin plus size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    None,
    Rotate90,
    Rotate180,
    Rotate270,
}

impl Rotation {
    pub fn swaps_axes(self) -> bool {
        matches!(self, Self::Rotate90 | Self::Rotate270)
    }
}

fn even_down(v: u32) -> u32 {
    v & !1
}

/// Clamps a crop region to the input and makes every edge even (NV12 needs
/// even sizes; even origins keep chroma siting aligned). `None` if nothing
/// usable is left.
pub fn align_crop(crop: Region, input_width: u32, input_height: u32) -> Option<Region> {
    let x = even_down(crop.x.min(input_width));
    let y = even_down(crop.y.min(input_height));
    let width = even_down(crop.width.min(input_width - x));
    let height = even_down(crop.height.min(input_height - y));
    (width >= 2 && height >= 2).then_some(Region {
        x,
        y,
        width,
        height,
    })
}

/// Encoded frame size: the crop (or full input), rotated, rounded down to even.
pub fn output_size(
    input_width: u32,
    input_height: u32,
    crop: Option<Region>,
    rotation: Rotation,
) -> (u32, u32) {
    let (w, h) = match crop {
        Some(c) => (c.width, c.height),
        None => (input_width, input_height),
    };
    let (w, h) = if rotation.swaps_axes() {
        (h, w)
    } else {
        (w, h)
    };
    (even_down(w), even_down(h))
}

/// Largest rect with the source's aspect ratio that fits in the target,
/// centred, with even edges. Used when the desktop size changes mid-recording
/// and the encoder size must stay fixed (letterbox/pillarbox).
pub fn fit_rect(src_width: u32, src_height: u32, dst_width: u32, dst_height: u32) -> Region {
    if src_width == 0 || src_height == 0 {
        return Region {
            x: 0,
            y: 0,
            width: dst_width,
            height: dst_height,
        };
    }
    let (sw, sh, dw, dh) = (
        u64::from(src_width),
        u64::from(src_height),
        u64::from(dst_width),
        u64::from(dst_height),
    );
    // Compare aspect ratios without floats: sw/sh vs dw/dh.
    let (w, h) = if sw * dh >= dw * sh {
        (dw, dw * sh / sw) // source wider: full width
    } else {
        (dh * sw / sh, dh) // source taller: full height
    };
    let width = even_down(w as u32).max(2);
    let height = even_down(h as u32).max(2);
    Region {
        x: even_down((dst_width - width) / 2),
        y: even_down((dst_height - height) / 2),
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: u32, y: u32, width: u32, height: u32) -> Region {
        Region {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn crop_is_made_even_and_clamped() {
        assert_eq!(
            align_crop(r(101, 51, 641, 481), 1366, 768),
            Some(r(100, 50, 640, 480))
        );
        assert_eq!(
            align_crop(r(1000, 700, 1000, 1000), 1366, 768),
            Some(r(1000, 700, 366, 68))
        );
        assert_eq!(align_crop(r(1366, 0, 10, 10), 1366, 768), None);
        assert_eq!(align_crop(r(0, 0, 1, 1), 1366, 768), None);
    }

    #[test]
    fn output_size_variants() {
        assert_eq!(output_size(1366, 768, None, Rotation::None), (1366, 768));
        assert_eq!(output_size(1367, 769, None, Rotation::None), (1366, 768));
        assert_eq!(
            output_size(1920, 1080, None, Rotation::Rotate90),
            (1080, 1920)
        );
        assert_eq!(
            output_size(1920, 1080, Some(r(0, 0, 640, 480)), Rotation::None),
            (640, 480)
        );
    }

    #[test]
    fn fit_same_size_is_identity() {
        assert_eq!(fit_rect(1366, 768, 1366, 768), r(0, 0, 1366, 768));
    }

    #[test]
    fn fit_wider_source_letterboxes() {
        // 1920x1080 is a hair narrower than 1366x768 → full height, ~full width.
        let f = fit_rect(1920, 1080, 1366, 768);
        assert_eq!((f.x, f.y, f.width, f.height), (0, 0, 1364, 768));
        // 21:9 into 16:9 → bars top and bottom.
        let f = fit_rect(2560, 1080, 1920, 1080);
        assert_eq!(f.width, 1920);
        assert_eq!(f.height, 810);
        assert_eq!(f.y, 134);
    }

    #[test]
    fn fit_taller_source_pillarboxes() {
        let f = fit_rect(1024, 768, 1366, 768);
        assert_eq!((f.width, f.height), (1024, 768));
        assert_eq!(f.x, 170);
    }
}
