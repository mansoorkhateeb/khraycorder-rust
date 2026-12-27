//! GPU check of the cursor pass, on synthetic images only (no screen
//! content): converts a gradient without and with a half-transparent cursor
//! and compares the NV12 results.
//!
//!     cargo run --release -p convert --example cursor_check -- [adapter number]
//!
//! Intel snaps the odd cursor position to even (NV12) edges, and its blending
//! path writes a pixel or two past the patch with +-1 rounding differences.
//! So the check is: outside the patch at most 1 level of difference; red well
//! inside the opaque half; the transparent half (away from edges) matching
//! the plain conversion within rounding; the full-picture state restored.
//! `CURSOR_CHECK_VERBOSE=1` lists differing pixels.

use convert::{create_nv12_texture, read_nv12, InputDesc, Rotation, VideoConverter};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};

const W: usize = 256;
const H: usize = 128;
const CW: usize = 32;
const CH: usize = 32;
const CX: usize = 101; // odd on purpose: the patch must grow to even edges
const CY: usize = 51;
/// The patch the cursor pass redraws: the cursor grown to even edges.
const PATCH: (usize, usize, usize, usize) = (100, 50, 134, 84);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut device = None;
    // Default: the display's adapter. A number picks another one, e.g. the
    // NVIDIA GPU of a laptop, to check its video processor.
    let adapter = match std::env::args().nth(1) {
        // SAFETY: plain factory calls; a bad index is an error.
        Some(n) => {
            Some(unsafe { CreateDXGIFactory1::<IDXGIFactory1>()?.EnumAdapters(n.parse::<u32>()?)? })
        }
        None => None,
    };
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    // SAFETY: valid adapter (or none) and out-pointers.
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    let device: ID3D11Device = device.ok_or("no device")?;
    // SAFETY: valid device.
    let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
    let name = String::from_utf16_lossy(&adapter.Description);
    println!(
        "adapter: {} (vendor 0x{:04x})",
        name.trim_end_matches('\0'),
        adapter.VendorId
    );

    // Gradient source: B = x, G = 2y, R = 128.
    let mut src = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let i = (y * W + x) * 4;
            src[i..i + 4].copy_from_slice(&[x as u8, (y * 2) as u8, 128, 255]);
        }
    }
    let source = texture(&device, &src)?;

    // Cursor: left half opaque red, right half fully transparent.
    let mut cur = vec![0u8; CW * CH * 4];
    for y in 0..CH {
        for x in 0..CW / 2 {
            let i = (y * CW + x) * 4;
            cur[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
        }
    }

    let input = InputDesc {
        width: W as u32,
        height: H as u32,
        rotation: Rotation::None,
        crop: None,
    };
    let mut conv = VideoConverter::new(&device, input, None)?;
    conv.set_cursor_image(&cur, CW as u32, CH as u32)?;
    let plain_tex = create_nv12_texture(&device, W as u32, H as u32)?;
    let with_tex = create_nv12_texture(&device, W as u32, H as u32)?;
    let again_tex = create_nv12_texture(&device, W as u32, H as u32)?;
    conv.convert(&source, &plain_tex, 0, None)?;
    conv.convert(&source, &with_tex, 0, Some((CX as i32, CY as i32)))?;
    // Without cursor again: the cursor pass must have restored the state.
    conv.convert(&source, &again_tex, 0, None)?;
    let plain = read_nv12(&device, &plain_tex, 0, W as u32, H as u32)?;
    let with = read_nv12(&device, &with_tex, 0, W as u32, H as u32)?;
    let again = read_nv12(&device, &again_tex, 0, W as u32, H as u32)?;

    let (px0, py0, px1, py1) = PATCH;
    let in_patch = |x: usize, y: usize| x >= px0 && x < px1 && y >= py0 && y < py1;
    let opaque = |x: usize, y: usize| x > CX && x < CX + CW / 2 - 2 && y > CY && y < CY + CH - 2;
    let clear =
        |x: usize, y: usize| x >= CX + CW / 2 + 2 && x < px1 - 2 && y >= py0 + 2 && y < py1 - 2;
    let verbose = std::env::var_os("CURSOR_CHECK_VERBOSE").is_some();

    let mut outside = (0usize, 0u8); // (pixels differing, max difference)
    let mut clear_max = 0u8;
    let (mut red_min, mut red_max) = (255u8, 0u8);
    for y in 0..H {
        for x in 0..W {
            let (a, b) = (plain[y * W + x], with[y * W + x]);
            if !in_patch(x, y) {
                outside.0 += usize::from(a != b);
                outside.1 = outside.1.max(a.abs_diff(b));
                if verbose && a != b {
                    println!("  outside ({x},{y}): {a} -> {b}");
                }
            } else if opaque(x, y) {
                red_min = red_min.min(b);
                red_max = red_max.max(b);
            } else if clear(x, y) {
                clear_max = clear_max.max(a.abs_diff(b));
            }
        }
    }
    // Chroma: interleaved UV after the luma plane, half resolution.
    let mut uv_outside = (0usize, 0u8);
    for y in 0..H / 2 {
        for x in 0..W / 2 {
            if !in_patch(x * 2, y * 2) {
                let i = W * H + y * W + x * 2;
                let d = plain[i]
                    .abs_diff(with[i])
                    .max(plain[i + 1].abs_diff(with[i + 1]));
                uv_outside.0 += usize::from(d != 0);
                uv_outside.1 = uv_outside.1.max(d);
            }
        }
    }
    let restored = plain == again;

    // BT.709 limited range: pure red has Y = 16 + 219 * 0.2126 = 62.6.
    println!(
        "luma outside the patch: {} pixels differ, max {} level(s)",
        outside.0, outside.1
    );
    println!(
        "chroma outside the patch: {} samples differ, max {} level(s)",
        uv_outside.0, uv_outside.1
    );
    println!("cursor (opaque red) luma: {red_min}..={red_max} (expected ~63)");
    println!("transparent cursor half: max luma difference {clear_max}");
    println!("full-picture state restored after the cursor pass: {restored}");
    println!("cursor pass errors: {}", conv.cursor_errors);
    let ok = outside.1 <= 1
        && uv_outside.1 <= 1
        && (60..=66).contains(&red_min)
        && (60..=66).contains(&red_max)
        && clear_max <= 2
        && restored
        && conv.cursor_errors == 0;
    println!("{}", if ok { "PASS" } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err("cursor check failed".into())
    }
}

fn texture(device: &ID3D11Device, bgra: &[u8]) -> windows::core::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: W as u32,
        Height: H as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: bgra.as_ptr().cast(),
        SysMemPitch: (W * 4) as u32,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor; `bgra` outlives the call and holds H rows.
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut tex))? };
    tex.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}
