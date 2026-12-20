//! The frame consumer that runs on the capture thread: BGRA → NV12 on the
//! GPU, straight into the hardware encoder's sample pool.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use anyhow::{Context, Result};
use capture::cursor::CursorImage;
use capture::dxgi::{D3dDevice, DuplicationDesc};
use capture::frame::FrameInfo;
use capture::topology::Rotation as CapRotation;
use capture::{FrameSink, ID3D11Texture2D, SinkError};
use convert::{InputDesc, Region, Rotation, VideoConverter};
use encode::adaptive::RateGovernor;
use encode::{AudioStreamConfig, Codec, EncoderSession, Outputs, VideoSettings};

use crate::audio_thread::AudioTargets;
use crate::preview::{PreviewDrawer, PREVIEW_FPS};
use crate::recorder::Shared;
use std::sync::atomic::Ordering;
use tracing::{info, warn};

#[derive(Clone)]
pub struct RecordConfig {
    pub codec: Codec,
    pub quality: u32,
    pub fps: u32,
    pub low_latency: bool,
    pub gpu_priority: bool,
    pub adaptive_fps: bool,
    /// AAC tracks to create, and where to send their ports.
    pub audio: Option<(Vec<AudioStreamConfig>, Sender<AudioTargets>)>,
}

pub enum Mode {
    Record(RecordConfig),
    /// `--dump-frame`: convert one frame into a scratch texture, read it back, stop.
    Dump(PathBuf),
}

/// Benchmark aid: `KHRAYCORDER_DEBUG_STAGE=capture|convert` stops each frame
/// after that stage, to measure what each stage costs. Unset = full pipeline.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DebugStage {
    Full,
    Capture,
    Convert,
}

impl DebugStage {
    fn from_env() -> Self {
        let stage = match std::env::var("KHRAYCORDER_DEBUG_STAGE").as_deref() {
            Ok("capture") => Self::Capture,
            Ok("convert") => Self::Convert,
            _ => Self::Full,
        };
        if stage != Self::Full {
            tracing::warn!(?stage, "debug stage set: frames are not encoded");
        }
        stage
    }
}

/// Sum, count and maximum of one step's duration (no allocation).
#[derive(Clone, Copy, Debug, Default)]
pub struct Step {
    total: std::time::Duration,
    max: std::time::Duration,
    count: u32,
}

impl Step {
    fn add(&mut self, d: std::time::Duration) {
        self.total += d;
        self.max = self.max.max(d);
        self.count += 1;
    }

    /// (average, maximum) in microseconds.
    pub fn avg_max_us(&self) -> (u128, u128) {
        let avg = self.total.as_micros() / u128::from(self.count.max(1));
        (avg, self.max.as_micros())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StepTiming {
    pub acquire: Step,
    pub convert: Step,
    pub submit: Step,
}

pub struct VideoSink {
    mode: Mode,
    debug_stage: DebugStage,
    crop: Option<Region>,
    origin_qpc: i64,
    qpc_freq: i64,
    shared: Arc<Shared>,
    /// Fixed at the first start; later desktop-size changes are letterboxed.
    output_size: Option<(u32, u32)>,
    converter: Option<VideoConverter>,
    device: Option<capture::ID3D11Device>,
    encoder: Option<EncoderSession>,
    /// Encoder starts (more than one after a device reset).
    segment: u32,
    scratch: Option<ID3D11Texture2D>,
    done: bool,
    pub converted: u64,
    /// Time spent per step of the frame path, for the end-of-run summary.
    pub timing: StepTiming,
    pub errors: u64,
    /// First fatal problem from inside a hot-path callback (reported at exit).
    pub failure: Option<anyhow::Error>,
    /// The main window's preview, drawn from these frames when asked.
    preview: Option<PreviewDrawer>,
    preview_gen: u64,
    /// Last preview frame or failed attempt (QPC).
    preview_last: i64,
    input: Option<InputDesc>,
    /// Adaptive frame-rate cap (config `recording.adaptive_fps`); the capture
    /// loop reads it through [`FrameSink::fps_cap`].
    governor: Option<RateGovernor>,
}

impl VideoSink {
    pub fn new(
        mode: Mode,
        crop: Option<Region>,
        origin_qpc: i64,
        qpc_freq: i64,
        shared: Arc<Shared>,
    ) -> Self {
        let governor = match &mode {
            Mode::Record(cfg) if cfg.adaptive_fps => Some(RateGovernor::new(cfg.fps, qpc_freq)),
            _ => None,
        };
        Self {
            governor,
            mode,
            debug_stage: DebugStage::from_env(),
            crop,
            origin_qpc,
            qpc_freq,
            shared,
            output_size: None,
            converter: None,
            device: None,
            encoder: None,
            segment: 0,
            scratch: None,
            done: false,
            converted: 0,
            timing: StepTiming::default(),
            errors: 0,
            failure: None,
            preview: None,
            preview_gen: 0,
            preview_last: 0,
            input: None,
        }
    }

    /// The main window's preview, at most [`PREVIEW_FPS`]: one atomic load
    /// per frame while it is off; a swap chain only while it is on.
    fn update_preview(&mut self, texture: &ID3D11Texture2D, now: i64) {
        let gen = self.shared.preview_gen.load(Ordering::Relaxed);
        if gen != self.preview_gen {
            self.preview_gen = gen;
            let target = *self
                .shared
                .preview
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(old) = self.preview.take() {
                // Releases the old swap chain before a new one.
                tracing::info!(frames = old.frames, "preview from the session off");
            }
            self.preview = target.map(|(t, size)| PreviewDrawer::new(t, size));
            self.preview_last = 0;
        }
        let Some(d) = self.preview.as_mut() else {
            return;
        };
        if now - self.preview_last < self.qpc_freq / i64::from(PREVIEW_FPS) {
            return;
        }
        self.preview_last = now;
        if !d.ready() {
            let (Some(dev), Some(input)) = (self.device.as_ref(), self.input) else {
                return;
            };
            // The window's standalone preview may still hold it: retried
            // at the next preview interval.
            if d.start(dev, input).is_err() {
                return;
            }
            tracing::info!("preview drawn from the session");
        }
        d.draw(texture);
        if d.dead {
            self.preview = None;
        }
    }

    /// Finalises the session's outputs. A file's last frame lasts until now.
    pub fn finish(&mut self) -> Result<()> {
        if let Some(mut enc) = self.encoder.take() {
            self.shared.lock().control = None;
            enc.finish_at(capture::sys::qpc_now(), 0)
                .context("finalising recording")?;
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
        // Held while the encoder starts, so a file or replay change made
        // meanwhile can't be missed.
        let shared = Arc::clone(&self.shared);
        let mut o = shared.lock();
        if let Some(mut old) = self.encoder.take() {
            // Device changed (driver reset): close this file, continue in a
            // new one. The replay buffer starts over.
            o.control = None;
            if let Err(e) = old.finish_at(capture::sys::qpc_now(), 0) {
                warn!(error = %e, "finalising previous segment failed");
            }
        }
        self.segment += 1;
        let file = o
            .file
            .as_ref()
            .map(|base| (Self::segment_path(base, self.segment), shared.file_done()));
        let settings = VideoSettings {
            codec: cfg.codec,
            width,
            height,
            fps: cfg.fps,
            quality: cfg.quality,
            gop_seconds: 2,
            low_latency: cfg.low_latency,
            gpu_priority: cfg.gpu_priority,
        };
        // Later segments start their own timeline at zero.
        let origin = if self.segment == 1 {
            self.origin_qpc
        } else {
            capture::sys::qpc_now()
        };
        let audio_configs = cfg.audio.as_ref().map_or(&[][..], |(c, _)| c.as_slice());
        let outputs = Outputs {
            file,
            replay: o.replay,
        };
        let mut enc = EncoderSession::start(
            device.device(),
            outputs,
            settings,
            audio_configs,
            origin,
            self.qpc_freq,
        )?;
        let control = enc.control();
        if o.file.is_some() && shared.pause.is_paused() {
            control.pause_file(capture::sys::qpc_now());
        }
        o.control = Some(control);
        if let Some((_, targets)) = &cfg.audio {
            let _ = targets.send(AudioTargets {
                ports: enc.take_audio_ports(),
            });
        }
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

pub(crate) fn rotation(r: CapRotation) -> Rotation {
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

        self.input = Some(input);
        if let Some(p) = self.preview.as_mut() {
            if p.start(device.device(), input).is_err() {
                self.preview_last = 0; // retried from on_frame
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
        self.update_preview(texture, info.time_qpc);
        let paused = self.paused();
        let Some(conv) = self.converter.as_mut() else {
            return;
        };
        match &self.mode {
            Mode::Record(_) => {
                let Some(enc) = self.encoder.as_mut() else {
                    return;
                };
                if paused || self.debug_stage == DebugStage::Capture {
                    return;
                }
                // Pool empty = encoder behind: drop this frame (counted).
                let t0 = std::time::Instant::now();
                let frame = enc.acquire_frame();
                let t1 = std::time::Instant::now();
                self.timing.acquire.add(t1 - t0);
                if let Some(g) = self.governor.as_mut() {
                    if let Some(c) = g.on_frame(info.time_qpc, frame.is_none()) {
                        // Rare (at most once a second), so a log line is fine.
                        let msg = if c.to < c.from {
                            "encoder behind: lowering the frame rate"
                        } else {
                            "encoder keeping up: raising the frame rate"
                        };
                        info!(
                            from = c.from,
                            to = c.to,
                            offered = c.offered,
                            dropped = c.dropped,
                            next_try_after_s = c.probe_wait,
                            "{msg}"
                        );
                    }
                }
                let Some(frame) = frame else {
                    self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                let cursor = info
                    .cursor
                    .visible
                    .then_some((info.cursor.x, info.cursor.y))
                    .filter(|_| self.shared.show_cursor.load(Ordering::Relaxed));
                let result = conv.convert(texture, &frame.texture, frame.subresource, cursor);
                let t2 = std::time::Instant::now();
                self.timing.convert.add(t2 - t1);
                match result {
                    Ok(()) => {
                        self.converted += 1;
                        if self.debug_stage == DebugStage::Full {
                            enc.submit(frame, info.time_qpc, 0);
                            self.shared.frames.fetch_add(1, Ordering::Relaxed);
                            self.timing.submit.add(t2.elapsed());
                        } // else: dropping the frame returns it to the pool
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
                let cursor = info
                    .cursor
                    .visible
                    .then_some((info.cursor.x, info.cursor.y))
                    .filter(|_| self.shared.show_cursor.load(Ordering::Relaxed));
                if let Err(e) = conv.convert(texture, &dst, 0, cursor) {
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

    fn on_cursor_shape(&mut self, image: &CursorImage) {
        if let Some(conv) = self.converter.as_mut() {
            if let Err(e) = conv.set_cursor_image(&image.bgra, image.width, image.height) {
                warn!(error = %e, "cursor image upload failed; cursor not drawn");
            }
        }
    }

    fn draws_cursor(&self) -> bool {
        self.shared.show_cursor.load(Ordering::Relaxed)
    }

    fn paused(&self) -> bool {
        // Capture idles while a file is paused, unless the replay buffer
        // still needs frames.
        matches!(self.mode, Mode::Record(_))
            && self.shared.pause.is_paused()
            && !self.shared.replay_on.load(Ordering::Relaxed)
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn fps_cap(&self) -> Option<u32> {
        self.governor.as_ref().map(RateGovernor::fps)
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
