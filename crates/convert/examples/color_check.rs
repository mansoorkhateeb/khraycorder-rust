//! GPU check of the colour conversion, on synthetic images only: flat
//! colours in, BT.709 limited-range NV12 out, compared with the standard's
//! values. Checks the plain conversion and the pass that draws the pointer.
//!
//!     cargo run --release -p convert --example color_check -- [adapter number]

use convert::{create_nv12_texture, read_nv12, InputDesc, Rotation, VideoConverter};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

const W: usize = 256;
const H: usize = 128;
const CURSOR: usize = 32;
/// Largest accepted difference per channel (rounding).
const TOLERANCE: i32 = 2;

const COLORS: [(&str, [u8; 3]); 7] = [
    ("black", [0, 0, 0]),
    ("white", [255, 255, 255]),
    ("grey", [128, 128, 128]),
    ("red", [255, 0, 0]),
    ("green", [0, 255, 0]),
    ("blue", [0, 0, 255]),
    ("skin", [224, 172, 140]),
];

/// RGB -> (Y, Cb, Cr), BT.709 limited range.
fn expected([r, g, b]: [u8; 3]) -> [i32; 3] {
    let (r, g, b) = (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    );
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        (16.0 + 219.0 * y).round() as i32,
        (128.0 + 224.0 * (b - y) / 1.8556).round() as i32,
        (128.0 + 224.0 * (r - y) / 1.5748).round() as i32,
    ]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let index: u32 = std::env::args().nth(1).map_or(Ok(0), |n| n.parse())?;
    // SAFETY: plain factory calls; a bad index is an error.
    let adapter = unsafe { CreateDXGIFactory1::<IDXGIFactory1>()?.EnumAdapters(index)? };
    // SAFETY: valid adapter.
    let desc = unsafe { adapter.GetDesc()? };
    let name = String::from_utf16_lossy(&desc.Description);
    println!("adapter: {}", name.trim_end_matches('\0'));
    let mut device = None;
    // SAFETY: valid adapter and out-pointers.
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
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
    let input = InputDesc {
        width: W as u32,
        height: H as u32,
        rotation: Rotation::None,
        crop: None,
    };
    let out = create_nv12_texture(&device, W as u32, H as u32)?;
    let mut ok = true;
    for (name, rgb) in COLORS {
        let want = expected(rgb);
        // Plain: the colour fills the picture.
        let mut conv = VideoConverter::new(&device, input, None)?;
        conv.convert(&fill(&device, rgb)?, &out, 0, None)?;
        let plain = sample(&read_nv12(&device, &out, 0, W as u32, H as u32)?);
        // Pointer pass: an opaque pointer of that colour over mid grey, and
        // the grey next to it inside the redrawn patch (right half clear).
        let mut cursor = vec![0u8; CURSOR * CURSOR * 4];
        for (i, px) in cursor.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if i % CURSOR < CURSOR / 2 {
                px.copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            }
        }
        conv.set_cursor_image(&cursor, CURSOR as u32, CURSOR as u32)?;
        let at = ((W / 2 - 8) as i32, (H / 2 - 16) as i32);
        conv.convert(&fill(&device, [128; 3])?, &out, 0, Some(at))?;
        let nv12 = read_nv12(&device, &out, 0, W as u32, H as u32)?;
        let pointer = sample(&nv12);
        let beside = i32::from(nv12[H / 2 * W + W / 2 + 16]);

        let close = |got: [i32; 3]| (0..3).all(|i| (got[i] - want[i]).abs() <= TOLERANCE);
        let grey_ok = (beside - expected([128; 3])[0]).abs() <= TOLERANCE;
        let good = close(plain) && close(pointer) && grey_ok;
        ok &= good;
        println!(
            "{name:<6} want {want:?}  plain {plain:?}  pointer {pointer:?}  grey beside it {beside}  {}",
            if good { "ok" } else { "WRONG" }
        );
    }
    println!("{}", if ok { "PASS" } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err("colours are off".into())
    }
}

/// (Y, Cb, Cr) at the centre of the picture.
fn sample(nv12: &[u8]) -> [i32; 3] {
    let uv = W * H + H / 4 * W + W / 2;
    [
        i32::from(nv12[H / 2 * W + W / 2]),
        i32::from(nv12[uv]),
        i32::from(nv12[uv + 1]),
    ]
}

fn fill(device: &ID3D11Device, [r, g, b]: [u8; 3]) -> windows::core::Result<ID3D11Texture2D> {
    let pixels = [b, g, r, 255].repeat(W * H);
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
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: (W * 4) as u32,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor; `pixels` outlives the call and holds H rows.
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut tex))? };
    tex.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}
