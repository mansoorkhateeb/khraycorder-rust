//! One capture session: capture thread (+ audio thread) and one encoder whose
//! packets go to an optional file and an optional replay buffer. The file
//! and the replay buffer can be started and stopped while the session runs,
//! so recording and the replay buffer share a single encode. Used by the
//! command line and the tray alike.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use capture::{CaptureConfig, Report, WindowCaptureConfig};
use encode::{EncodeError, FileDone, FileSummary, OutputControl, ReplayConfig};
use tracing::info;

use crate::audio_thread::{self, AudioHandle};
use crate::pause::{FileTimer, PauseClock};
use crate::sink;

pub enum Source {
    Display(CaptureConfig),
    Window(WindowCaptureConfig),
}

pub enum Output {
    /// Encode. `path`: a file from the start (else only the replay buffer).
    Encode {
        path: Option<PathBuf>,
        codec: encode::Codec,
        quality: u32,
        fps: u32,
        /// Encoder low-latency mode (config `recording.low_latency`).
        low_latency: bool,
        /// Raised GPU priority while recording (config `recording.gpu_priority`).
        gpu_priority: bool,
        /// Adaptive frame-rate cap (config `recording.adaptive_fps`).
        adaptive_fps: bool,
    },
    /// `--dump-frame`: convert one frame, write it out, stop.
    Dump(PathBuf),
}

/// Told about every finished recording file (on a writer thread).
pub type FileCallback = Arc<dyn Fn(Result<FileSummary, EncodeError>) + Send + Sync>;

pub struct Request {
    pub source: Source,
    pub output: Output,
    pub region: Option<convert::Region>,
    pub system_audio: bool,
    pub mic: bool,
    pub replay: Option<ReplayConfig>,
    pub on_file_done: Option<FileCallback>,
    /// Draw the mouse pointer (changeable while recording; needs the
    /// capture source's `cursor` on for the pointer to be tracked).
    pub show_cursor: bool,
}

/// What the session's outputs should be. The sink applies it when it
/// (re)starts the encoder; the methods below apply changes to the running one.
#[derive(Default)]
pub struct OutputState {
    pub control: Option<OutputControl>,
    pub file: Option<PathBuf>,
    pub replay: Option<ReplayConfig>,
}

pub struct Shared {
    pub pause: PauseClock,
    /// Mirrors `outputs.replay.is_some()` for the capture loop (no lock).
    pub replay_on: AtomicBool,
    pub outputs: Mutex<OutputState>,
    pub on_file_done: Option<FileCallback>,
    /// Draw the mouse pointer; read by the capture thread every frame.
    pub show_cursor: AtomicBool,
    /// Recorded time of the current file (UI status).
    pub timer: Mutex<FileTimer>,
    /// Frames handed to the encoder, and frames dropped because it was
    /// behind (UI status; counted by the capture thread).
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    /// Preview drawn from this session's frames: (window, size in pixels).
    /// `preview_gen` changes with it, so the capture thread only looks at
    /// the lock when something changed.
    pub preview: Mutex<Option<(isize, (u32, u32))>>,
    pub preview_gen: AtomicU64,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, OutputState> {
        // A panic elsewhere aborts the process (panic = "abort"), so poison
        // can't be observed in release; in debug, carry on with the data.
        self.outputs.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn timer(&self) -> MutexGuard<'_, FileTimer> {
        self.timer.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn file_done(&self) -> Option<FileDone> {
        self.on_file_done
            .clone()
            .map(|f| Box::new(move |r| f(r)) as FileDone)
    }

    /// Pauses or resumes the file. Returns the new state (true = paused);
    /// `None` when no file is being written.
    pub fn toggle_pause(&self) -> Option<bool> {
        let o = self.lock();
        o.file.as_ref()?;
        let now = capture::sys::qpc_now();
        let paused = self.pause.toggle();
        self.timer().set_paused(paused, Instant::now());
        if let Some(c) = &o.control {
            if paused {
                c.pause_file(now);
            } else {
                c.resume_file(now);
            }
        }
        Some(paused)
    }
}

pub struct Recording {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    capture: Option<JoinHandle<Result<Report>>>,
    audio: Option<AudioHandle>,
    /// The file the session started with, to tidy up if it fails at once.
    first_file: Option<PathBuf>,
}

impl Recording {
    /// Starts a session. `on_end` runs on the capture thread when capture
    /// ends for any reason (stop requested, window closed, failure, dump
    /// done), so the owner can wake up and call [`stop`](Self::stop).
    pub fn start(req: Request, on_end: impl FnOnce() + Send + 'static) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let freq = capture::sys::qpc_frequency()?;
        let encoding = matches!(req.output, Output::Encode { .. });

        let file = match &req.output {
            Output::Encode { path, .. } => path.clone(),
            Output::Dump(_) => None,
        };
        if let Some(p) = &file {
            info!(path = %p.display(), "output file");
        }
        let first_file = file.clone();
        let shared = Arc::new(Shared {
            pause: PauseClock::default(),
            replay_on: AtomicBool::new(req.replay.is_some()),
            outputs: Mutex::new(OutputState {
                control: None,
                file,
                replay: req.replay.filter(|_| encoding),
            }),
            on_file_done: req.on_file_done,
            show_cursor: AtomicBool::new(req.show_cursor),
            timer: Mutex::new(FileTimer::default()),
            frames: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            preview: Mutex::new(None),
            preview_gen: AtomicU64::new(0),
        });
        if shared.lock().file.is_some() {
            shared.timer().start(Instant::now());
        }

        // Audio first: the encoder needs the track formats when it starts.
        let mut audio = None;
        if encoding && (req.system_audio || req.mic) {
            let mut kinds = Vec::new();
            if req.system_audio {
                kinds.push(audio::SourceKind::System);
            }
            if req.mic {
                kinds.push(audio::SourceKind::Microphone);
            }
            audio = Some(audio_thread::spawn(kinds, freq, Arc::clone(&stop))?);
        }

        let mode = match req.output {
            Output::Dump(p) => sink::Mode::Dump(p),
            Output::Encode {
                codec,
                quality,
                fps,
                low_latency,
                gpu_priority,
                adaptive_fps,
                ..
            } => sink::Mode::Record(sink::RecordConfig {
                codec,
                quality,
                fps,
                low_latency,
                gpu_priority,
                adaptive_fps,
                audio: audio
                    .as_ref()
                    .map(|a| (a.configs.clone(), a.targets.clone())),
            }),
        };

        let source = req.source;
        let region = req.region;
        let spawned = {
            let stop = Arc::clone(&stop);
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("capture".into())
                .spawn(move || {
                    let result = capture_thread_main(&source, mode, region, &stop, freq, shared);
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
            shared,
            capture: Some(capture),
            audio,
            first_file,
        })
    }

    pub fn has_file(&self) -> bool {
        self.shared.lock().file.is_some()
    }

    pub fn replay(&self) -> Option<ReplayConfig> {
        self.shared.lock().replay
    }

    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Starts writing `path` from now (the encoder keeps running).
    pub fn start_file(&self, path: &Path) -> Result<()> {
        let mut o = self.shared.lock();
        if o.file.is_some() {
            bail!("already recording");
        }
        if let Some(c) = &o.control {
            c.start_file(path, capture::sys::qpc_now(), self.shared.file_done())
                .context("starting the file")?;
        }
        // Without a control the encoder isn't up yet; it opens the file itself.
        o.file = Some(path.to_path_buf());
        if self.shared.pause.is_paused() {
            self.shared.pause.toggle();
        }
        self.shared.timer().start(Instant::now());
        info!(path = %path.display(), "recording started");
        Ok(())
    }

    /// Ends the file now; the session keeps running. The file-done callback
    /// reports when it is complete.
    pub fn stop_file(&self) {
        let mut o = self.shared.lock();
        if o.file.take().is_none() {
            return;
        }
        let now = capture::sys::qpc_now();
        if let Some(c) = &o.control {
            c.stop_file(now);
        }
        if self.shared.pause.is_paused() {
            self.shared.pause.toggle();
        }
        self.shared.timer().stop();
    }

    /// Returns the new state (true = paused); `None`: no file.
    pub fn toggle_pause(&self) -> Option<bool> {
        self.shared.toggle_pause()
    }

    pub fn is_paused(&self) -> bool {
        self.shared.pause.is_paused()
    }

    /// For the UI: (recorded time of the file, file being written, frames
    /// encoded, frames dropped). Cheap: one short lock each.
    pub fn status(&self) -> (Option<Duration>, Option<PathBuf>, u64, u64) {
        let file = self.shared.lock().file.clone();
        (
            self.shared.timer().elapsed(Instant::now()),
            file,
            self.shared.frames.load(Ordering::Relaxed),
            self.shared.dropped.load(Ordering::Relaxed),
        )
    }

    /// Draws a preview of this session's frames into `target` (a child window
    /// and its size in pixels), or stops.
    pub fn set_preview(&self, target: Option<(isize, (u32, u32))>) {
        *self
            .shared
            .preview
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = target;
        self.shared.preview_gen.fetch_add(1, Ordering::SeqCst);
    }

    /// Shows or hides the mouse pointer from the next frame on.
    pub fn set_show_cursor(&self, on: bool) {
        self.shared.show_cursor.store(on, Ordering::Relaxed);
    }

    /// Turns the replay buffer on (or changes its size: it restarts) or off.
    pub fn set_replay(&self, cfg: Option<ReplayConfig>) -> Result<()> {
        let mut o = self.shared.lock();
        o.replay = cfg;
        self.shared.replay_on.store(cfg.is_some(), Ordering::SeqCst);
        if let Some(c) = &o.control {
            c.set_replay(cfg).context("changing the replay buffer")?;
        }
        Ok(())
    }

    /// Saves the last `seconds` of the replay buffer to `path` (on another
    /// thread); `done` reports the result.
    pub fn save_replay(&self, seconds: u32, path: &Path, done: FileDone) {
        let o = self.shared.lock();
        match &o.control {
            Some(c) if o.replay.is_some() => c.save_replay(seconds, path, done),
            _ => done(Err(EncodeError::Thread(
                "replay-save",
                "the replay buffer is not running".into(),
            ))),
        }
    }

    /// Capture has ended (or was asked to); [`stop`](Self::stop) won't block long.
    pub fn is_finished(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// A clonable stop flag, for handlers that can't hold the recording.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Stops the session, waits for the file (if any) to be finalised, and
    /// returns capture totals.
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
        // Failed before the encoder took over the file (e.g. Windows refuses
        // capture while the display is off): don't leave it behind, empty.
        if let (Err(_), Some(p)) = (&totals, &self.first_file) {
            remove_if_empty(p);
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
    shared: Arc<Shared>,
) -> Result<Report> {
    // MF (and COM MTA) live on this thread, so the caller's thread keeps
    // whatever COM apartment it needs (the tray UI is STA).
    let _mf = encode::MfRuntime::start().context("starting Media Foundation")?;
    let origin = capture::sys::qpc_now();
    let mut sink = sink::VideoSink::new(mode, region, origin, freq, shared);
    let result = match source {
        Source::Display(cfg) => capture::run(cfg, stop, &mut sink),
        Source::Window(cfg) => capture::run_window(cfg, stop, &mut sink),
    };
    // Finalise the file even if capture failed, so what was recorded is kept.
    let finished = sink.finish();
    let (acq, acq_max) = sink.timing.acquire.avg_max_us();
    let (conv, conv_max) = sink.timing.convert.avg_max_us();
    let (sub, sub_max) = sink.timing.submit.avg_max_us();
    info!(
        converted = sink.converted,
        errors = sink.errors,
        pool_acquire_avg_us = acq,
        pool_acquire_max_us = acq_max,
        convert_avg_us = conv,
        convert_max_us = conv_max,
        submit_avg_us = sub,
        submit_max_us = sub_max,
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

/// `<recordings dir>/khraycorder-<time>.mp4` (see [`reserve_path`]).
pub fn default_output_path(dir: Option<&Path>) -> Result<PathBuf> {
    reserve_path(
        &recordings_dir(dir)?,
        "khraycorder",
        &encode::local_timestamp(),
    )
}

/// `<recordings dir>/replay-<time>.mp4` (see [`reserve_path`]).
pub fn replay_output_path(dir: Option<&Path>) -> Result<PathBuf> {
    reserve_path(&recordings_dir(dir)?, "replay", &encode::local_timestamp())
}

/// `<dir>/<prefix>-<stamp>.mp4`, or `-2`, `-3`... when taken. The time
/// stamp has one-second steps, so two saves in the same second would
/// otherwise overwrite each other. The name is reserved by creating the
/// (empty) file atomically; the writer then fills it.
pub fn reserve_path(dir: &Path, prefix: &str, stamp: &str) -> Result<PathBuf> {
    for n in 1..=999 {
        let name = if n == 1 {
            format!("{prefix}-{stamp}.mp4")
        } else {
            format!("{prefix}-{stamp}-{n}.mp4")
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
    bail!(
        "no free file name for {prefix}-{stamp} in {}",
        dir.display()
    )
}

/// Deletes a reserved output file that never got any data (the recording or
/// save failed before writing).
pub fn remove_if_empty(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() == 0) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn codec(c: config::Codec) -> encode::Codec {
    match c {
        config::Codec::H264 => encode::Codec::H264,
        config::Codec::Hevc => encode::Codec::Hevc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names_never_collide() {
        let dir = std::env::temp_dir().join(format!("khraycorder-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = reserve_path(&dir, "replay", "20261205-120000").unwrap();
        let b = reserve_path(&dir, "replay", "20261205-120000").unwrap();
        let c = reserve_path(&dir, "replay", "20261205-120000").unwrap();
        assert!(a.ends_with("replay-20261205-120000.mp4"), "{a:?}");
        assert!(b.ends_with("replay-20261205-120000-2.mp4"), "{b:?}");
        assert!(c.ends_with("replay-20261205-120000-3.mp4"), "{c:?}");
        // A file with data is kept; an empty reservation is removed.
        std::fs::write(&a, b"data").unwrap();
        remove_if_empty(&a);
        remove_if_empty(&b);
        assert!(a.exists() && !b.exists());
        // The freed name is reused.
        let d = reserve_path(&dir, "replay", "20261205-120000").unwrap();
        assert_eq!(d, b);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
