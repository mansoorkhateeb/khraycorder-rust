//! `--dump-frame` helpers. Debug only: never on the recording path.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, Result};

/// BT.709 limited-range NV12 → 8-bit RGB (what the video processor was told to produce).
pub fn nv12_to_rgb(nv12: &[u8], width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (y_plane, uv_plane) = nv12.split_at(w * h);
    let mut rgb = vec![0u8; w * h * 3];
    for row in 0..h {
        for col in 0..w {
            let y = f32::from(y_plane[row * w + col]) - 16.0;
            let uv = (row / 2) * w + (col / 2) * 2;
            let u = f32::from(uv_plane[uv]) - 128.0;
            let v = f32::from(uv_plane[uv + 1]) - 128.0;
            let y = 1.164_383 * y;
            let r = y + 1.792_741 * v;
            let g = y - 0.213_249 * u - 0.532_909 * v;
            let b = y + 2.112_402 * u;
            let px = (row * w + col) * 3;
            rgb[px] = r.round().clamp(0.0, 255.0) as u8;
            rgb[px + 1] = g.round().clamp(0.0, 255.0) as u8;
            rgb[px + 2] = b.round().clamp(0.0, 255.0) as u8;
        }
    }
    rgb
}

pub fn write_png(path: &Path, nv12: &[u8], width: u32, height: u32) -> Result<()> {
    let rgb = nv12_to_rgb(nv12, width, height);
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().context("PNG header")?;
    writer.write_image_data(&rgb).context("PNG data")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limited_range_extremes() {
        // 2x2 frame: Y=16 (black) and Y=235 (white), neutral chroma.
        let nv12 = [16, 235, 16, 235, 128, 128];
        let rgb = nv12_to_rgb(&nv12, 2, 2);
        assert_eq!(&rgb[0..3], &[0, 0, 0]);
        assert_eq!(&rgb[3..6], &[255, 255, 255]);
    }
}
