//! Tray icon pictures: the khraycorder mark with a status badge, rendered
//! ahead of time at the usual small-icon sizes (`assets/icons/tray-*.png`,
//! made from `assets/brand/logo-source.png`) and embedded in the exe.
//! Decoded once at start-up into straight-alpha BGRA; `tray` turns them into
//! HICONs. Pure.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    /// The bare mark: running, not recording.
    Idle,
    /// Cyan replay badge: the replay buffer is running.
    Replay,
    /// Red badge: recording.
    Recording,
    /// Amber pause badge: recording, paused.
    Paused,
}

/// Sizes rendered in `assets/icons` (small-icon size at 100%-400% scaling).
const SIZES: [u32; 7] = [16, 20, 24, 32, 40, 48, 64];

macro_rules! tray_pngs {
    ($kind:literal) => {
        [
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-16.png")).as_slice(),
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-20.png")).as_slice(),
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-24.png")).as_slice(),
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-32.png")).as_slice(),
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-40.png")).as_slice(),
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-48.png")).as_slice(),
            include_bytes!(concat!("../../../assets/icons/tray-", $kind, "-64.png")).as_slice(),
        ]
    };
}

const IDLE: [&[u8]; 7] = tray_pngs!("idle");
const REPLAY: [&[u8]; 7] = tray_pngs!("replay");
const RECORDING: [&[u8]; 7] = tray_pngs!("recording");
const PAUSED: [&[u8]; 7] = tray_pngs!("paused");

/// RGBA8 pixels of an embedded PNG, with its size.
fn decode(png_bytes: &[u8]) -> Option<(u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(png_bytes);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.width != info.height {
        return None;
    }
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => buf[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        _ => return None,
    };
    Some((info.width, rgba))
}

/// Area-average downscale of square RGBA `src` (`from`×`from`) to `to`×`to`,
/// with alpha-weighted colour (no dark fringes).
fn downscale(src: &[u8], from: u32, to: u32) -> Vec<u8> {
    if from == to {
        return src.to_vec();
    }
    let mut out = vec![0u8; (to * to * 4) as usize];
    let ratio = from as f32 / to as f32;
    for oy in 0..to {
        for ox in 0..to {
            let (x0, x1) = (ox as f32 * ratio, (ox + 1) as f32 * ratio);
            let (y0, y1) = (oy as f32 * ratio, (oy + 1) as f32 * ratio);
            let mut acc = [0f32; 4];
            let mut area = 0f32;
            for sy in y0.floor() as u32..(y1.ceil() as u32).min(from) {
                let wy = (y1.min(sy as f32 + 1.0) - y0.max(sy as f32)).max(0.0);
                for sx in x0.floor() as u32..(x1.ceil() as u32).min(from) {
                    let wx = (x1.min(sx as f32 + 1.0) - x0.max(sx as f32)).max(0.0);
                    let w = wx * wy;
                    let i = ((sy * from + sx) * 4) as usize;
                    let a = src[i + 3] as f32;
                    for c in 0..3 {
                        acc[c] += src[i + c] as f32 * a * w;
                    }
                    acc[3] += a * w;
                    area += w;
                }
            }
            let o = ((oy * to + ox) * 4) as usize;
            if acc[3] > 0.0 {
                for c in 0..3 {
                    out[o + c] = (acc[c] / acc[3]).round().clamp(0.0, 255.0) as u8;
                }
                out[o + 3] = (acc[3] / area.max(1e-6)).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// `size`×`size` straight-alpha BGRA pixels, rows top to bottom: the
/// rendered picture of that size, or the next larger one scaled down.
pub fn pixels(kind: IconKind, size: u32) -> Vec<u8> {
    let set = match kind {
        IconKind::Idle => &IDLE,
        IconKind::Replay => &REPLAY,
        IconKind::Recording => &RECORDING,
        IconKind::Paused => &PAUSED,
    };
    let i = SIZES
        .iter()
        .position(|&s| s >= size)
        .unwrap_or(SIZES.len() - 1);
    let Some((from, rgba)) = decode(set[i]) else {
        return vec![0; (size * size * 4) as usize];
    };
    let mut px = downscale(&rgba, from, size);
    for p in px.as_chunks_mut::<4>().0 {
        p.swap(0, 2); // RGBA -> BGRA
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(p: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [p[i], p[i + 1], p[i + 2], p[i + 3]]
    }

    #[test]
    fn every_icon_decodes_at_every_size() {
        for kind in [
            IconKind::Idle,
            IconKind::Replay,
            IconKind::Recording,
            IconKind::Paused,
        ] {
            for size in [16, 18, 20, 24, 30, 32, 48, 64, 96] {
                let p = pixels(kind, size);
                assert_eq!(p.len(), (size * size * 4) as usize);
                let opaque = p.as_chunks::<4>().0.iter().filter(|c| c[3] > 200).count();
                assert!(
                    opaque > (size * size / 8) as usize,
                    "{kind:?} {size}: {opaque}"
                );
            }
        }
    }

    #[test]
    fn badges_have_their_colours() {
        let s = 32;
        // Badge: bottom-right circle centred at (23, 23); sample below its
        // white symbol, inside the coloured disc.
        let at = |k| px(&pixels(k, s), s, 23, 29);
        let [b, g, r, a] = at(IconKind::Recording);
        assert!(
            a > 200 && r > 200 && g < 120 && b < 120,
            "recording {b} {g} {r}"
        );
        let [b, g, r, _] = at(IconKind::Replay);
        assert!(b > 180 && g > 150 && r < 120, "replay {b} {g} {r}");
        let [b, g, r, a] = at(IconKind::Paused);
        assert!(
            a > 200 && r > 200 && g > 120 && b < 100,
            "paused {b} {g} {r}"
        );
    }

    #[test]
    fn downscale_keeps_flat_colour_and_alpha() {
        let src: Vec<u8> = (0..64 * 64).flat_map(|_| [200, 40, 160, 255]).collect();
        let out = downscale(&src, 64, 18);
        assert!(out
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [200, 40, 160, 255]));
    }
}
