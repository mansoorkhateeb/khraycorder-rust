//! `--test-encoder`: runs the real convert + encode + MP4 path on the
//! display's GPU with generated pictures. Nothing on screen is captured. It
//! answers "does recording work on this PC, and how fast" in a few seconds.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use capture::dxgi::Topology;
use capture::topology::OutputSelector;
use capture::ID3D11Texture2D;
use convert::{InputDesc, Rotation, VideoConverter};
use encode::{Codec, EncoderSession, Outputs, VideoSettings};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::hardware;

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FPS: u32 = 60;
/// Ten seconds of video, encoded as fast as the GPU can.
const FRAMES: u32 = 600;
/// Different pictures cycled through, so the encoder has motion to code.
const PICTURES: u32 = 8;
const GIVE_UP: Duration = Duration::from_secs(60);

/// Tests both codecs; an error if H.264 (the default) doesn't work.
pub fn run(output: OutputSelector, quality: u32) -> Result<()> {
    let topo = Topology::enumerate().context("enumerating adapters")?;
    let selection = topo.select(output, hardware::nvenc_available())?;
    let gpu = &topo.adapters()[selection.adapter];
    println!("GPU:     {} ({})", gpu.name, gpu.vendor_name());
    println!("Encoder: {}", hardware::encoder_name(gpu.vendor_id));

    let device = topo.create_device(selection)?;
    let _mf = encode::MfRuntime::start()?;
    let h264 = test_codec(device.device(), Codec::H264, quality);
    report("H.264", &h264);
    let hevc = test_codec(device.device(), Codec::Hevc, quality);
    report("HEVC", &hevc);
    h264.map(|_| ()).context("H.264 test failed")
}

fn report(name: &str, result: &Result<String>) {
    match result {
        Ok(line) => println!("{name:<6} PASS  {line}"),
        Err(e) => println!("{name:<6} FAIL  {e:#}"),
    }
}

fn test_codec(device: &ID3D11Device, codec: Codec, quality: u32) -> Result<String> {
    let name = match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
    };
    let path = std::env::temp_dir().join(format!("khraycorder-test-{name}.mp4"));
    let pictures = (0..PICTURES)
        .map(|i| picture(device, i))
        .collect::<windows::core::Result<Vec<_>>>()
        .context("creating test pictures")?;
    let input = InputDesc {
        width: WIDTH,
        height: HEIGHT,
        rotation: Rotation::None,
        crop: None,
    };
    let mut converter = VideoConverter::new(device, input, None).context("video processor")?;
    let settings = VideoSettings {
        codec,
        width: WIDTH,
        height: HEIGHT,
        fps: FPS,
        quality,
        gop_seconds: 2,
        low_latency: false,
        gpu_priority: false,
    };
    let freq = capture::sys::qpc_frequency()?;
    let origin = capture::sys::qpc_now();
    let outputs = Outputs {
        file: Some((path.clone(), None)),
        replay: None,
    };
    let mut enc = EncoderSession::start(device, outputs, settings, &[], origin, freq)?;
    let info = enc.info().clone();

    let t0 = Instant::now();
    let mut frame = 0;
    while frame < FRAMES {
        if t0.elapsed() > GIVE_UP {
            bail!("the encoder took only {frame} of {FRAMES} frames in 60 s");
        }
        let Some(slot) = enc.acquire_frame() else {
            std::thread::sleep(Duration::from_millis(1)); // all textures in use
            continue;
        };
        let source = &pictures[(frame % PICTURES) as usize];
        converter
            .convert(source, &slot.texture, slot.subresource, None)
            .context("colour conversion")?;
        let at = origin + i64::from(frame) * freq / i64::from(FPS);
        enc.submit(slot, at, 0);
        frame += 1;
    }
    let stats = enc.finish()?;
    let seconds = t0.elapsed().as_secs_f64();
    if stats.samples != u64::from(FRAMES) {
        bail!("{} of {FRAMES} frames reached the file", stats.samples);
    }
    Ok(format!(
        "{:.0} fps at 1080p, {:.1} MB, rate control: {}, not supported: {:?}\n             {}",
        f64::from(FRAMES) / seconds,
        stats.bytes as f64 / 1e6,
        info.rate_control,
        info.rejected,
        path.display()
    ))
}

/// A colour gradient with a bright bar whose position depends on `index`.
fn picture(device: &ID3D11Device, index: u32) -> windows::core::Result<ID3D11Texture2D> {
    let bar = index * WIDTH / PICTURES;
    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let inside = x >= bar && x < bar + 120;
            pixels.extend_from_slice(&if inside {
                [240, 240, 240, 255]
            } else {
                [(x / 8) as u8, (y / 5) as u8, ((x + y) / 12) as u8, 255]
            });
        }
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: WIDTH,
        Height: HEIGHT,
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
        SysMemPitch: WIDTH * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    // SAFETY: valid descriptor; `pixels` outlives the call and holds every row.
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture))? };
    texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}
