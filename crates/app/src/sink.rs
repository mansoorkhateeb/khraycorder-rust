//! The frame consumer that runs on the capture thread: BGRA → NV12 on the
//! GPU, then (milestone 3) hand-off to the encoder.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use capture::dxgi::{D3dDevice, DuplicationDesc};
use capture::frame::FrameInfo;
use capture::topology::Rotation as CapRotation;
use capture::{FrameSink, ID3D11Texture2D, SinkError};
use convert::{InputDesc, Region, Rotation, VideoConverter};
use tracing::{info, warn};

/// NV12 targets used round-robin until milestone 3 replaces this with the
/// encoder's tracked sample pool.
const NV12_POOL: usize = 4;

pub struct VideoSink {
    crop: Option<Region>,
    /// Fixed at the first start; later desktop-size changes are letterboxed.
    output_size: Option<(u32, u32)>,
    converter: Option<VideoConverter>,
    device: Option<capture::ID3D11Device>,
    pool: Vec<ID3D11Texture2D>,
    next: usize,
    dump: Option<PathBuf>,
    dumped: bool,
    pub converted: u64,
    pub errors: u64,
}

impl VideoSink {
    pub fn new(crop: Option<Region>, dump: Option<PathBuf>) -> Self {
        Self {
            crop,
            output_size: None,
            converter: None,
            device: None,
            pool: Vec::with_capacity(NV12_POOL),
            next: 0,
            dump,
            dumped: false,
            converted: 0,
            errors: 0,
        }
    }

    fn write_dump(&mut self, path: &Path, tex: &ID3D11Texture2D) -> Result<()> {
        let (Some(device), Some(conv)) = (&self.device, &self.converter) else {
            return Ok(());
        };
        let (w, h) = conv.output_size();
        let nv12 = convert::read_nv12(device, tex, 0, w, h).context("reading back NV12")?;
        let raw = path.with_extension("nv12");
        std::fs::write(&raw, &nv12).with_context(|| format!("writing {}", raw.display()))?;
        let png = path.with_extension("png");
        crate::debug_dump::write_png(&png, &nv12, w, h)?;
        info!(nv12 = %raw.display(), png = %png.display(), width = w, height = h, "frame dumped");
        Ok(())
    }
}

fn rotation(r: CapRotation) -> Rotation {
    match r {
        CapRotation::Rotate90 => Rotation::Rotate90,
        CapRotation::Rotate180 => Rotation::Rotate180,
        CapRotation::Rotate270 => Rotation::Rotate270,
        CapRotation::Identity | CapRotation::Unspecified => Rotation::None,
    }
}

impl FrameSink for VideoSink {
    fn on_start(&mut self, device: &D3dDevice, desc: &DuplicationDesc) -> Result<(), SinkError> {
        let input = InputDesc {
            width: desc.width,
            height: desc.height,
            rotation: rotation(desc.rotation),
            crop: self.crop,
        };
        let same_device = self.device.as_ref().is_some_and(|d| d == device.device());
        if same_device {
            if let Some(conv) = self.converter.as_mut() {
                let cur = conv.input();
                if (cur.width, cur.height, cur.rotation)
                    == (input.width, input.height, input.rotation)
                {
                    // Same device and size: only the duplication surfaces changed.
                    conv.forget_inputs();
                    return Ok(());
                }
            }
        }

        let conv = VideoConverter::new(device.device(), input, self.output_size)?;
        let (w, h) = conv.output_size();
        if !same_device || self.output_size.is_none() {
            self.pool.clear();
            for _ in 0..NV12_POOL {
                self.pool
                    .push(convert::create_nv12_texture(device.device(), w, h)?);
            }
        }
        self.output_size = Some((w, h));
        self.converter = Some(conv);
        self.device = Some(device.device().clone());
        Ok(())
    }

    fn on_frame(&mut self, texture: &ID3D11Texture2D, _info: &FrameInfo) {
        let Some(conv) = self.converter.as_mut() else {
            return;
        };
        let Some(dst) = self.pool.get(self.next).cloned() else {
            return;
        };
        self.next = (self.next + 1) % self.pool.len().max(1);
        match conv.convert(texture, &dst, 0) {
            Ok(()) => self.converted += 1,
            Err(e) => {
                self.errors += 1;
                if self.errors == 1 {
                    warn!(error = %e, "conversion failed (further failures only counted)");
                }
                return;
            }
        }
        if !self.dumped {
            if let Some(path) = self.dump.clone() {
                self.dumped = true;
                if let Err(e) = self.write_dump(&path, &dst) {
                    warn!(error = format!("{e:#}"), "frame dump failed");
                }
            }
        }
    }

    fn finished(&self) -> bool {
        self.dump.is_some() && self.dumped
    }
}
