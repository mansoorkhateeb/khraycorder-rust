//! The frame consumer that runs on the capture thread: BGRA → NV12 on the
//! GPU, straight into the hardware encoder's sample pool.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use capture::dxgi::{D3dDevice, DuplicationDesc};
use capture::frame::FrameInfo;
use capture::topology::Rotation as CapRotation;
use capture::{FrameSink, ID3D11Texture2D, SinkError};
use convert::{InputDesc, Region, Rotation, VideoConverter};
use encode::{Codec, EncoderSession, VideoSettings};
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct RecordConfig {
    pub path: PathBuf,
    pub codec: Codec,
    pub quality: u32,
    pub fps: u32,
}

pub enum Mode {
    Record(RecordConfig),
    /// `--dump-frame`: convert one frame into a scratch texture, read it back, stop.
    Dump(PathBuf),
}

pub struct VideoSink {
    mode: Mode,
    crop: Option<Region>,
    origin_qpc: i64,
    qpc_freq: i64,
    /// Fixed at the first start; later desktop-size changes are letterboxed.
    output_size: Option<(u32, u32)>,
    converter: Option<VideoConverter>,
    device: Option<capture::ID3D11Device>,
    encoder: Option<EncoderSession>,
    segment: u32,
    scratch: Option<ID3D11Texture2D>,
    done: bool,
    pub converted: u64,
    pub errors: u64,
    /// First fatal problem from inside a hot-path callback (reported at exit).
    pub failure: Option<anyhow::Error>,
}

impl VideoSink {
    pub fn new(mode: Mode, crop: Option<Region>, origin_qpc: i64, qpc_freq: i64) -> Self {
        Self {
            mode,
            crop,
            origin_qpc,
            qpc_freq,
            output_size: None,
            converter: None,
            device: None,
            encoder: None,
            segment: 0,
            scratch: None,
            done: false,
            converted: 0,
            errors: 0,
            failure: None,
        }
    }

    /// Finalises the current file (if recording).
    pub fn finish(&mut self) -> Result<()> {
        if let Some(mut enc) = self.encoder.take() {
            enc.finish().context("finalising recording")?;
        }
        Ok(())
    }

    fn segment_path(base: &Path, segment: u32) -> PathBuf {
        if segment <= 1 {
            return base.to_path_buf();
        }
        let stem = base
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("recording");
        let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
        base.with_file_name(format!("{stem}_part{segment}.{ext}"))
    }

    fn start_encoder(&mut self, device: &D3dDevice, cfg: &RecordConfig) -> Result<(), SinkError> {
        let Some((width, height)) = self.output_size else {
            return Ok(());
        };
        if let Some(mut old) = self.encoder.take() {
            // Device changed (driver reset): close this file, continue in a new one.
            if let Err(e) = old.finish() {
                warn!(error = %e, "finalising previous segment failed");
            }
        }
        self.segment += 1;
        let path = Self::segment_path(&cfg.path, self.segment);
        let settings = VideoSettings {
            codec: cfg.codec,
            width,
            height,
            fps: cfg.fps,
            quality: cfg.quality,
            gop_seconds: 2,
        };
        let enc = EncoderSession::start(
            device.device(),
            &path,
            settings,
            self.origin_qpc,
            self.qpc_freq,
        )?;
        self.encoder = Some(enc);
        Ok(())
    }

    fn write_dump(&self, path: &Path, tex: &ID3D11Texture2D) -> Result<()> {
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

    fn note_error(&mut self, e: &dyn std::fmt::Display) {
        self.errors += 1;
        if self.errors == 1 {
            warn!(error = %e, "frame processing failed (further failures only counted)");
        }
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
        self.output_size = Some(conv.output_size());
        self.converter = Some(conv);
        self.device = Some(device.device().clone());

        match &self.mode {
            Mode::Record(cfg) => {
                if !same_device || self.encoder.is_none() {
                    let cfg = cfg.clone();
                    self.start_encoder(device, &cfg)?;
                }
            }
            Mode::Dump(_) => {
                let (w, h) = self.output_size.unwrap_or((2, 2));
                self.scratch = Some(convert::create_nv12_texture(device.device(), w, h)?);
            }
        }
        Ok(())
    }

    fn on_frame(&mut self, texture: &ID3D11Texture2D, info: &FrameInfo) {
        let Some(conv) = self.converter.as_mut() else {
            return;
        };
        match &self.mode {
            Mode::Record(_) => {
                let Some(enc) = self.encoder.as_mut() else {
                    return;
                };
                // Pool empty = encoder behind: drop this frame (counted).
                let Some(frame) = enc.acquire_frame() else {
                    return;
                };
                match conv.convert(texture, &frame.texture, frame.subresource) {
                    Ok(()) => {
                        self.converted += 1;
                        enc.submit(frame, info.last_present_qpc, 0);
                    }
                    Err(e) => self.note_error(&e),
                }
            }
            Mode::Dump(path) => {
                if self.done {
                    return;
                }
                let Some(dst) = self.scratch.clone() else {
                    return;
                };
                let path = path.clone();
                if let Err(e) = conv.convert(texture, &dst, 0) {
                    self.note_error(&e);
                    return;
                }
                self.converted += 1;
                self.done = true;
                if let Err(e) = self.write_dump(&path, &dst) {
                    self.failure = Some(e.context("frame dump"));
                }
            }
        }
    }

    fn on_idle(&mut self, now_qpc: i64) {
        if let Some(enc) = self.encoder.as_mut() {
            enc.idle(now_qpc, 0);
        }
    }

    fn finished(&self) -> bool {
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names() {
        let base = Path::new(r"C:\v\rec.mp4");
        assert_eq!(
            VideoSink::segment_path(base, 1),
            PathBuf::from(r"C:\v\rec.mp4")
        );
        assert_eq!(
            VideoSink::segment_path(base, 2),
            PathBuf::from(r"C:\v\rec_part2.mp4")
        );
    }
}
