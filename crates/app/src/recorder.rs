//! One recording: capture thread (+ audio thread) from start to finalised
//! file. Used by the command line and the tray alike.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, Context, Result};
use capture::{CaptureConfig, Report, WindowCaptureConfig};
use tracing::info;

use crate::audio_thread::{self, AudioHandle};
use crate::pause::PauseClock;
use crate::sink;

pub enum Source {
    Display(CaptureConfig),
    Window(WindowCaptureConfig),
}

pub enum Output {
    /// Record to this file.
    File {
        path: PathBuf,
        codec: encode::Codec,
        quality: u32,
        fps: u32,
    },
    /// `--dump-frame`: convert one frame, write it out, stop.
    Dump(PathBuf),
}

pub struct Request {
    pub source: Source,
    pub output: Output,
    pub region: Option<convert::Region>,
    pub system_audio: bool,
    pub mic: bool,
}

pub struct Recording {
    stop: Arc<AtomicBool>,
    pause: Arc<PauseClock>,
    capture: Option<JoinHandle<Result<Report>>>,
    audio: Option<AudioHandle>,
    path: Option<PathBuf>,
}

impl Recording {
    /// Starts recording. `on_end` runs on the capture thread when capture
    /// ends for any reason (stop requested, window closed, failure, dump
    /// done), so the owner can wake up and call [`stop`](Self::stop).
    pub fn start(req: Request, on_end: impl FnOnce() + Send + 'static) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(PauseClock::default());
        let freq = capture::sys::qpc_frequency()?;

        // Audio first: the encoder needs the track formats when it starts.
        let mut audio = None;
        let recording = matches!(req.output, Output::File { .. });
        if recording && (req.system_audio || req.mic) {
            let mut kinds = Vec::new();
            if req.system_audio {
                kinds.push(audio::SourceKind::System);
            }
            if req.mic {
                kinds.push(audio::SourceKind::Microphone);
            }
            audio = Some(audio_thread::spawn(
                kinds,
                freq,
                Arc::clone(&pause),
                Arc::clone(&stop),
            )?);
        }

        let (mode, path) = match req.output {
            Output::Dump(p) => (sink::Mode::Dump(p), None),
            Output::File {
                path,
                codec,
                quality,
                fps,
            } => {
                info!(path = %path.display(), "output file");
                let mode = sink::Mode::Record(sink::RecordConfig {
                    path: path.clone(),
                    codec,
                    quality,
                    fps,
                    audio: audio
                        .as_ref()
                        .map(|a| (a.configs.clone(), a.targets.clone())),
                });
                (mode, Some(path))
            }
        };

        let source = req.source;
        let region = req.region;
        let spawned = {
            let stop = Arc::clone(&stop);
            let pause = Arc::clone(&pause);
            thread::Builder::new()
                .name("capture".into())
                .spawn(move || {
                    let result = capture_thread_main(&source, mode, region, &stop, freq, pause);
                    // Also stops the audio thread if capture ended by itself.
                    stop.store(true, Ordering::SeqCst);
                    on_end();
                    result
                })
        };
        let capture = match spawned {
            Ok(t) => t,
            Err(e) => {
                stop.store(true, Ordering::SeqCst);
                if let Some(a) = audio {
                    let _ = a.thread.join();
                }
                return Err(e).context("spawning capture thread");
            }
        };

        Ok(Self {
            stop,
            pause,
            capture: Some(capture),
            audio,
            path,
        })
    }

    /// The file being written (`None` for a frame dump).
    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    pub fn pause_clock(&self) -> Arc<PauseClock> {
        Arc::clone(&self.pause)
    }

    /// Returns the new state (true = paused).
    pub fn toggle_pause(&self) -> bool {
        self.pause.toggle(capture::sys::qpc_now())
    }

    pub fn is_paused(&self) -> bool {
        self.pause.is_paused()
    }

    /// Capture has ended (or was asked to); [`stop`](Self::stop) won't block long.
    pub fn is_finished(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// A clonable stop flag, for handlers that can't hold the recording.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Stops, waits for the file to be finalised, and returns capture totals.
    pub fn stop(mut self) -> Result<Report> {
        self.finish()
    }

    fn finish(&mut self) -> Result<Report> {
        self.stop.store(true, Ordering::SeqCst);
        let totals = match self.capture.take() {
            Some(t) => t.join().map_err(|_| anyhow!("capture thread panicked"))?,
            None => Err(anyhow!("recording already stopped")),
        };
        if let Some(a) = self.audio.take() {
            let _ = a.thread.join();
        }
        totals
    }
}

impl Drop for Recording {
    /// Never leave threads writing a file behind.
    fn drop(&mut self) {
        if self.capture.is_some() {
            let _ = self.finish();
        }
    }
}

/// Body of the capture thread: MF runtime, sink, capture loop, finalise.
fn capture_thread_main(
    source: &Source,
    mode: sink::Mode,
    region: Option<convert::Region>,
    stop: &AtomicBool,
    freq: i64,
    pause: Arc<PauseClock>,
) -> Result<Report> {
    // MF (and COM MTA) live on this thread, so the caller's thread keeps
    // whatever COM apartment it needs (the tray UI is STA).
    let _mf = encode::MfRuntime::start().context("starting Media Foundation")?;
    let origin = capture::sys::qpc_now();
    let mut sink = sink::VideoSink::new(mode, region, origin, freq, pause);
    let result = match source {
        Source::Display(cfg) => capture::run(cfg, stop, &mut sink),
        Source::Window(cfg) => capture::run_window(cfg, stop, &mut sink),
    };
    // Finalise the file even if capture failed, so what was recorded is kept.
    let finished = sink.finish();
    info!(
        converted = sink.converted,
        errors = sink.errors,
        "video pipeline summary"
    );
    let totals = result.context("capture failed")?;
    finished?;
    if let Some(e) = sink.failure.take() {
        return Err(e);
    }
    Ok(totals)
}

/// The recordings folder: `dir`, or the user's Videos folder. Created if missing.
pub fn recordings_dir(dir: Option<&Path>) -> Result<PathBuf> {
    let dir = match dir {
        Some(d) => d.to_path_buf(),
        None => {
            let profile = std::env::var_os("USERPROFILE").context("USERPROFILE is not set")?;
            PathBuf::from(profile).join("Videos")
        }
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// `<recordings dir>/khraycorder-<time>.mp4`.
pub fn default_output_path(dir: Option<&Path>) -> Result<PathBuf> {
    Ok(recordings_dir(dir)?.join(format!("khraycorder-{}.mp4", encode::local_timestamp())))
}

pub fn codec(c: config::Codec) -> encode::Codec {
    match c {
        config::Codec::H264 => encode::Codec::H264,
        config::Codec::Hevc => encode::Codec::Hevc,
    }
}
