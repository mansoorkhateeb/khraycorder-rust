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

/// The output patch to redraw with the cursor on top: `cursor_dst` (output
/// pixels, from [`cursor_rects`]) grown to even edges (NV12 chroma is 2x2)
/// and clipped to `picture`, plus the part of the input (`view`) that maps
/// onto it. Returns (input rect, output rect). Without scaling the mapping
/// is exact; with letterboxing it is rounded outward to whole pixels.
pub fn cursor_patch(cursor_dst: Edges, view: Region, picture: Region) -> Option<(Edges, Edges)> {
    if picture.width == 0 || picture.height == 0 {
        return None;
    }
    let (px, py) = (i64::from(picture.x), i64::from(picture.y));
    let (pw, ph) = (i64::from(picture.width), i64::from(picture.height));
    let even_down = |v: i64| v & !1;
    let even_up = |v: i64| (v + 1) & !1;
    let out = (
        even_down(i64::from(cursor_dst.left)).max(px),
        even_down(i64::from(cursor_dst.top)).max(py),
        even_up(i64::from(cursor_dst.right)).min(px + pw),
        even_up(i64::from(cursor_dst.bottom)).min(py + ph),
    );
    if out.2 <= out.0 || out.3 <= out.1 {
        return None;
    }
    let (vx, vy) = (i64::from(view.x), i64::from(view.y));
    let (vw, vh) = (i64::from(view.width), i64::from(view.height));
    let floor = |n: i64, d: i64| n.div_euclid(d);
    let ceil = |n: i64, d: i64| -(-n).div_euclid(d);
    let input = Edges {
        left: (vx + floor((out.0 - px) * vw, pw)) as i32,
        top: (vy + floor((out.1 - py) * vh, ph)) as i32,
        right: (vx + ceil((out.2 - px) * vw, pw)).min(vx + vw) as i32,
        bottom: (vy + ceil((out.3 - py) * vh, ph)).min(vy + vh) as i32,
    };
    if input.right <= input.left || input.bottom <= input.top {
        return None;
    }
    let output = Edges {
        left: out.0 as i32,
        top: out.1 as i32,
        right: out.2 as i32,
        bottom: out.3 as i32,
    };
    Some((input, output))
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

/// Signed pixel rectangle (edges), as the video processor takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edges {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Where to blend a `cw`×`ch` cursor whose top-left is at (`x`, `y`) in
/// input pixels. `view` is the part of the input being recorded (crop or
/// whole input) and `picture` where it lands in the output. Returns the
/// part of the cursor image to use and its destination, clipped to the
/// picture; `None` if the cursor is outside it.
pub fn cursor_rects(
    x: i32,
    y: i32,
    cw: u32,
    ch: u32,
    view: Region,
    picture: Region,
) -> Option<(Edges, Edges)> {
    if view.width == 0 || view.height == 0 {
        return None;
    }
    let (x, y) = (i64::from(x), i64::from(y));
    let (vx, vy) = (i64::from(view.x), i64::from(view.y));
    let (vw, vh) = (i64::from(view.width), i64::from(view.height));
    let ix0 = x.max(vx);
    let iy0 = y.max(vy);
    let ix1 = (x + i64::from(cw)).min(vx + vw);
    let iy1 = (y + i64::from(ch)).min(vy + vh);
    if ix1 <= ix0 || iy1 <= iy0 {
        return None;
    }
    let (px, py) = (i64::from(picture.x), i64::from(picture.y));
    let (pw, ph) = (i64::from(picture.width), i64::from(picture.height));
    let dst = Edges {
        left: (px + (ix0 - vx) * pw / vw) as i32,
        top: (py + (iy0 - vy) * ph / vh) as i32,
        right: (px + (ix1 - vx) * pw / vw) as i32,
        bottom: (py + (iy1 - vy) * ph / vh) as i32,
    };
    if dst.right <= dst.left || dst.bottom <= dst.top {
        return None;
    }
    let src = Edges {
        left: (ix0 - x) as i32,
        top: (iy0 - y) as i32,
        right: (ix1 - x) as i32,
        bottom: (iy1 - y) as i32,
    };
    Some((src, dst))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(left: i32, top: i32, right: i32, bottom: i32) -> Edges {
        Edges {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn cursor_unscaled() {
        let full = r(0, 0, 1366, 768);
        assert_eq!(
            cursor_rects(100, 200, 32, 32, full, full),
            Some((e(0, 0, 32, 32), e(100, 200, 132, 232)))
        );
    }

    #[test]
    fn cursor_clipped_at_edges() {
        let full = r(0, 0, 1366, 768);
        // Hanging off the right/bottom edge.
        assert_eq!(
            cursor_rects(1350, 760, 32, 32, full, full),
            Some((e(0, 0, 16, 8), e(1350, 760, 1366, 768)))
        );
        // Negative position (shape's top-left above/left of the screen).
        assert_eq!(
            cursor_rects(-5, -3, 32, 32, full, full),
            Some((e(5, 3, 32, 32), e(0, 0, 27, 29)))
        );
        assert_eq!(cursor_rects(1366, 0, 32, 32, full, full), None);
    }

    #[test]
    fn cursor_in_crop() {
        let crop = r(100, 50, 640, 480);
        let out = r(0, 0, 640, 480);
        assert_eq!(
            cursor_rects(110, 60, 32, 32, crop, out),
            Some((e(0, 0, 32, 32), e(10, 10, 42, 42)))
        );
        assert_eq!(cursor_rects(10, 10, 32, 32, crop, out), None);
    }

    #[test]
    fn cursor_scaled_into_letterbox() {
        // 2732x1536 desktop shown at half size in a 1366x768 output.
        let view = r(0, 0, 2732, 1536);
        let pic = r(0, 0, 1366, 768);
        assert_eq!(
            cursor_rects(200, 100, 64, 64, view, pic),
            Some((e(0, 0, 64, 64), e(100, 50, 132, 82)))
        );
    }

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

    #[test]
    fn cursor_patch_unscaled_is_even_and_exact() {
        let full = r(0, 0, 1366, 768);
        // Odd cursor edges grow outward to even ones; input == output.
        let (i, o) = cursor_patch(e(101, 51, 133, 83), full, full).unwrap();
        assert_eq!(o, e(100, 50, 134, 84));
        assert_eq!(i, o);
    }

    #[test]
    fn cursor_patch_clipped_to_picture() {
        let full = r(0, 0, 1366, 768);
        let (i, o) = cursor_patch(e(1350, 760, 1366, 768), full, full).unwrap();
        assert_eq!(o, e(1350, 760, 1366, 768));
        assert_eq!(i, o);
        assert_eq!(cursor_patch(e(1400, 10, 1420, 20), full, full), None);
    }

    #[test]
    fn cursor_patch_maps_through_crop() {
        // Recording the region (200,100) 640x480 into a 640x480 output.
        let (i, o) =
            cursor_patch(e(10, 20, 42, 52), r(200, 100, 640, 480), r(0, 0, 640, 480)).unwrap();
        assert_eq!(o, e(10, 20, 42, 52));
        assert_eq!(i, e(210, 120, 242, 152));
    }

    #[test]
    fn cursor_patch_letterbox_rounds_outward() {
        // 1024x768 input pillarboxed at x=170 into 1366x768: scale 1:1 here,
        // so test a 2x downscale instead: 2732x1536 input into 1366x768.
        let (i, o) =
            cursor_patch(e(11, 11, 27, 27), r(0, 0, 2732, 1536), r(0, 0, 1366, 768)).unwrap();
        assert_eq!(o, e(10, 10, 28, 28));
        assert_eq!(i, e(20, 20, 56, 56));
    }
}
