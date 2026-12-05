//! The writer thread's outputs: an optional MP4 file and an optional replay
//! ring, both fed from the same encoded packets. The file has its own time
//! base (zero at its start, paused spans removed) so a recording can start,
//! pause and stop while the encoder and the replay buffer keep running.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use mux::mp4::{Mp4Writer, MuxStats, TrackKind, TrackSpec};
use mux::replay::{Clip, ReplayConfig, ReplayRing};
use tracing::{info, warn};

use crate::timing::{hns_to_timescale, qpc_to_hns};
use crate::{EncMsg, EncodeError};

const HNS: i64 = 10_000_000;
/// A stopped file waits this long for in-flight video before closing.
const STOP_GRACE: Duration = Duration::from_millis(1500);

/// What a finished file (recording or saved replay) reports.
#[derive(Debug, Clone)]
pub struct FileSummary {
    pub path: PathBuf,
    pub stats: MuxStats,
    /// Media duration (video track).
    pub duration_hns: i64,
}

/// Called once when a file is complete (on the writer or saver thread).
pub type FileDone = Box<dyn FnOnce(Result<FileSummary, EncodeError>) + Send>;

pub(crate) enum WriterMsg {
    VideoConfig(Vec<u8>),
    Packet {
        track: usize,
        pts: i64,
        key: bool,
        data: Vec<u8>,
    },
    StartFile {
        file: File,
        path: PathBuf,
        at_hns: i64,
        done: Option<FileDone>,
    },
    PauseFile(i64),
    ResumeFile(i64),
    StopFile(i64),
    Replay(Option<ReplayConfig>),
    SaveReplay {
        seconds: u32,
        path: PathBuf,
        done: FileDone,
    },
    /// Session end. Payload: end of the video (100 ns), if known.
    Finish(Option<i64>),
}

// ---------------------------------------------------------------------------
// FileClock: which packets a file takes, and their offset (pure)
// ---------------------------------------------------------------------------

/// Maps session time (100 ns since the encoder's origin) to file time.
#[derive(Debug, Clone)]
pub(crate) struct FileClock {
    start: i64,
    /// Closed paused spans `[from, to)`.
    gaps: Vec<(i64, i64)>,
    paused_at: Option<i64>,
    stop_at: Option<i64>,
    /// Video from this time on must begin with a keyframe.
    key_from: Option<i64>,
    /// A video packet at or after the stop time arrived: nothing more to wait for.
    pub stop_reached: bool,
}

impl FileClock {
    pub fn new(start: i64) -> Self {
        Self {
            start,
            gaps: Vec::new(),
            paused_at: None,
            stop_at: None,
            key_from: Some(start),
            stop_reached: false,
        }
    }

    pub fn pause(&mut self, at: i64) {
        if self.paused_at.is_none() && self.stop_at.is_none() {
            self.paused_at = Some(at.max(self.start));
        }
    }

    /// `true` when a pause ended (the encoder should send a keyframe).
    pub fn resume(&mut self, at: i64) -> bool {
        let Some(p) = self.paused_at.take() else {
            return false;
        };
        let r = at.max(p);
        self.gaps.push((p, r));
        self.key_from = Some(r);
        true
    }

    pub fn stop(&mut self, at: i64) {
        if self.stop_at.is_none() {
            self.stop_at = Some(self.paused_at.unwrap_or(at).max(self.start));
        }
    }

    /// Session time minus file time at `t` (start plus paused spans before `t`).
    pub fn offset_at(&self, t: i64) -> i64 {
        self.start
            + self
                .gaps
                .iter()
                .filter(|g| g.1 <= t)
                .map(|g| g.1 - g.0)
                .sum::<i64>()
    }

    /// `Some(offset)` if the packet goes into the file.
    pub fn admit(&mut self, video: bool, key: bool, t: i64) -> Option<i64> {
        if t < self.start {
            return None;
        }
        if let Some(s) = self.stop_at {
            if t >= s {
                self.stop_reached |= video;
                return None;
            }
        }
        if self.paused_at.is_some_and(|p| t >= p) {
            return None;
        }
        if self.gaps.iter().any(|&(a, b)| t >= a && t < b) {
            return None;
        }
        if video {
            if let Some(k) = self.key_from {
                if t >= k {
                    if !key {
                        return None;
                    }
                    self.key_from = None;
                }
            }
        }
        Some(self.offset_at(t))
    }

    /// File time of the end, given the session's end.
    pub fn end_time(&self, session_end: i64) -> i64 {
        let e = [self.stop_at, self.paused_at]
            .into_iter()
            .flatten()
            .fold(session_end, i64::min)
            .max(self.start);
        // An end inside a gap counts from the gap's start.
        let e = self
            .gaps
            .iter()
            .find(|&&(a, b)| e >= a && e < b)
            .map_or(e, |&(a, _)| a);
        e - self.offset_at(e)
    }
}

// ---------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------

struct FileOut {
    path: PathBuf,
    file: Option<File>,
    mux: Option<Mp4Writer<BufWriter<File>>>,
    clock: FileClock,
    /// Admitted packets that came before the video config: (track, pts, key, data).
    early: Vec<(usize, i64, bool, Vec<u8>)>,
    failure: Option<EncodeError>,
    done: Option<FileDone>,
    stop_requested: Option<Instant>,
}

pub(crate) struct Writer {
    specs: Vec<TrackSpec>,
    has_config: bool,
    file: Option<FileOut>,
    replay: Option<ReplayRing>,
    /// Video packet buffers go back to the encoder thread for reuse.
    recycle: Sender<Vec<u8>>,
    last_video_hns: i64,
}

impl Writer {
    pub fn new(specs: Vec<TrackSpec>, recycle: Sender<Vec<u8>>) -> Self {
        Self {
            specs,
            has_config: false,
            file: None,
            replay: None,
            recycle,
            last_video_hns: 0,
        }
    }

    fn timescale(&self, track: usize) -> u32 {
        self.specs.get(track).map_or(1, |s| s.timescale).max(1)
    }

    fn to_hns(&self, track: usize, pts: i64) -> i64 {
        (i128::from(pts) * i128::from(HNS) / i128::from(self.timescale(track))) as i64
    }

    fn open_mux(&mut self) {
        if !self.has_config {
            return;
        }
        let specs = self.specs.clone();
        let Some(f) = self.file.as_mut() else { return };
        if f.mux.is_some() || f.failure.is_some() {
            return;
        }
        let Some(file) = f.file.take() else { return };
        match Mp4Writer::new(BufWriter::with_capacity(1 << 20, file), specs) {
            Ok(mut m) => {
                for (track, pts, key, data) in f.early.drain(..) {
                    if let Err(e) = m.push(track, pts, &data, key) {
                        f.failure = Some(EncodeError::Io {
                            context: "writing the recording",
                            source: e,
                        });
                        break;
                    }
                }
                f.mux = Some(m);
            }
            Err(e) => {
                f.failure = Some(EncodeError::Io {
                    context: "writing the MP4 header",
                    source: e,
                })
            }
        }
    }

    fn packet(&mut self, track: usize, pts: i64, key: bool, data: Vec<u8>) {
        let t = self.to_hns(track, pts);
        if track == 0 {
            self.last_video_hns = t;
        }
        if let Some(ring) = self.replay.as_mut() {
            ring.push(track, pts, t, key, &data);
        }
        let ts = self.timescale(track);
        let mut failed_now = false;
        if let Some(f) = self.file.as_mut() {
            if let Some(offset) = f.clock.admit(track == 0, key, t) {
                let file_pts = pts - hns_to_timescale(offset, ts);
                match f.mux.as_mut() {
                    Some(m) if f.failure.is_none() => {
                        if let Err(e) = m.push(track, file_pts, &data, key) {
                            warn!(error = %e, "writing the recording failed; stopping the file");
                            f.failure = Some(EncodeError::Io {
                                context: "writing the recording",
                                source: e,
                            });
                            failed_now = true;
                        }
                    }
                    Some(_) => {}
                    None if f.early.len() < 10_000 => {
                        f.early.push((track, file_pts, key, data.clone()))
                    }
                    None => {}
                }
            }
        }
        // Close it now (disk full, drive gone...): its `done` tells the app at
        // once, instead of when the user presses Stop.
        if failed_now {
            let end = self.last_video_hns;
            self.close_file(end);
        }
        if track == 0 {
            let _ = self.recycle.send(data);
        }
    }

    /// Closes the file; the video lasts until `session_end`.
    fn close_file(&mut self, session_end: i64) -> Option<Result<MuxStats, EncodeError>> {
        let f = self.file.take()?;
        let end_file = f.clock.end_time(session_end);
        let mut ends = vec![None; self.specs.len()];
        ends[0] = Some(hns_to_timescale(end_file, self.timescale(0)));
        let result = match (f.failure, f.mux) {
            (Some(e), _) => Err(e),
            (None, Some(m)) => m
                .finish(&ends)
                .map(|(_, s)| s)
                .map_err(|source| EncodeError::Io {
                    context: "finalising the recording",
                    source,
                }),
            (None, None) => {
                // Stopped before the first keyframe: nothing to keep. Remove
                // the empty placeholder rather than leave a 0-byte file.
                warn!(path = %f.path.display(), "no video reached the file; removing it");
                if std::fs::metadata(&f.path).is_ok_and(|m| m.len() == 0) {
                    let _ = std::fs::remove_file(&f.path);
                }
                Err(EncodeError::Io {
                    context: "the recording was too short (stopped before the first frame)",
                    source: std::io::Error::other("nothing recorded"),
                })
            }
        };
        match &result {
            Ok(s) => info!(
                path = %f.path.display(),
                duration_s = end_file as f64 / HNS as f64,
                fragments = s.fragments,
                samples = s.samples,
                bytes = s.bytes,
                "file closed"
            ),
            Err(e) => warn!(path = %f.path.display(), error = %e, "file failed"),
        }
        if let Some(done) = f.done {
            done(match &result {
                Ok(stats) => Ok(FileSummary {
                    path: f.path.clone(),
                    stats: *stats,
                    duration_hns: end_file,
                }),
                Err(e) => Err(EncodeError::Thread("mp4-writer", e.to_string())),
            });
        }
        Some(result)
    }

    fn save_replay(&self, seconds: u32, path: PathBuf, done: FileDone) {
        let clip = self
            .replay
            .as_ref()
            .filter(|_| self.has_config)
            .and_then(|r| r.snapshot(i64::from(seconds) * HNS));
        let Some(clip) = clip else {
            done(Err(EncodeError::Thread(
                "replay-save",
                "the replay buffer is empty".into(),
            )));
            return;
        };
        let specs = self.specs.clone();
        let spawned = std::thread::Builder::new()
            .name("replay-save".into())
            .spawn(move || {
                let r = write_clip(&path, specs, &clip);
                if let Ok(s) = &r {
                    info!(path = %s.path.display(), duration_s = s.duration_hns as f64 / HNS as f64, bytes = s.stats.bytes, "replay saved");
                }
                done(r);
            });
        if let Err(e) = spawned {
            warn!(error = %e, "could not start the replay save thread");
        }
    }
}

/// Writes a replay clip as its own MP4, starting at 0.
fn write_clip(path: &Path, specs: Vec<TrackSpec>, clip: &Clip) -> Result<FileSummary, EncodeError> {
    let io = |context: &'static str| move |source| EncodeError::Io { context, source };
    let file = File::create(path).map_err(io("creating the replay file"))?;
    let scales: Vec<u32> = specs.iter().map(|s| s.timescale.max(1)).collect();
    let mut m = Mp4Writer::new(BufWriter::with_capacity(1 << 20, file), specs)
        .map_err(io("writing the replay header"))?;
    for p in &clip.packets {
        let pts = clip.rebased_pts(p, scales[p.track]);
        m.push(p.track, pts, &clip.data[p.range.clone()], p.key)
            .map_err(io("writing the replay"))?;
    }
    let mut ends = vec![None; scales.len()];
    ends[0] = Some(hns_to_timescale(clip.duration_hns() + 1, scales[0]));
    let (_, stats) = m.finish(&ends).map_err(io("finalising the replay"))?;
    Ok(FileSummary {
        path: path.to_path_buf(),
        stats,
        duration_hns: clip.duration_hns(),
    })
}

/// The writer thread. Returns the stats of the file closed at session end.
pub(crate) fn writer_loop(mut w: Writer, rx: Receiver<WriterMsg>) -> Result<MuxStats, EncodeError> {
    let mut end: Option<i64> = None;
    loop {
        let stopping = w.file.as_ref().and_then(|f| f.stop_requested);
        let msg = match stopping {
            Some(_) => match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };
        match msg {
            None => {}
            Some(WriterMsg::VideoConfig(cfg)) => {
                if !w.has_config {
                    if let TrackKind::Video { config, .. } = &mut w.specs[0].kind {
                        *config = cfg;
                    }
                    w.has_config = true;
                    w.open_mux();
                }
            }
            Some(WriterMsg::Packet {
                track,
                pts,
                key,
                data,
            }) => w.packet(track, pts, key, data),
            Some(WriterMsg::StartFile {
                file,
                path,
                at_hns,
                done,
            }) => {
                if let Some(old) = &w.file {
                    warn!(path = %old.path.display(), "a file is already open; closing it first");
                    let at = w.last_video_hns.max(at_hns);
                    w.close_file(at);
                }
                info!(path = %path.display(), "file started");
                w.file = Some(FileOut {
                    path,
                    file: Some(file),
                    mux: None,
                    clock: FileClock::new(at_hns),
                    early: Vec::new(),
                    failure: None,
                    done,
                    stop_requested: None,
                });
                w.open_mux();
            }
            Some(WriterMsg::PauseFile(at)) => {
                if let Some(f) = w.file.as_mut() {
                    f.clock.pause(at);
                }
            }
            Some(WriterMsg::ResumeFile(at)) => {
                if let Some(f) = w.file.as_mut() {
                    f.clock.resume(at);
                }
            }
            Some(WriterMsg::StopFile(at)) => {
                if let Some(f) = w.file.as_mut() {
                    f.clock.stop(at);
                    f.stop_requested.get_or_insert_with(Instant::now);
                }
            }
            Some(WriterMsg::Replay(cfg)) => match cfg {
                Some(c) => {
                    if w.replay.as_ref().map(|r| r.config()) != Some(c) {
                        info!(
                            seconds = c.window_hns / HNS,
                            max_mb = c.max_bytes >> 20,
                            "replay buffer on"
                        );
                        // Starts at the next keyframe (at most one GOP away).
                        w.replay = Some(ReplayRing::new(c));
                    }
                }
                None => {
                    if w.replay.take().is_some() {
                        info!("replay buffer off");
                    }
                }
            },
            Some(WriterMsg::SaveReplay {
                seconds,
                path,
                done,
            }) => w.save_replay(seconds, path, done),
            Some(WriterMsg::Finish(video_end)) => {
                end = video_end;
                break;
            }
        }
        // A stopped file closes once its last video has arrived (or after the grace).
        let close = w.file.as_ref().and_then(|f| {
            let since = f.stop_requested?;
            (f.clock.stop_reached || since.elapsed() >= STOP_GRACE).then_some(())
        });
        if close.is_some() {
            let at = w.file.as_ref().and_then(|f| f.clock.stop_at).unwrap_or(0);
            w.close_file(at);
        }
    }
    let session_end = end.unwrap_or(w.last_video_hns + 1);
    match w.close_file(session_end) {
        Some(r) => r,
        None => Ok(MuxStats::default()),
    }
}

// ---------------------------------------------------------------------------
// Control handle
// ---------------------------------------------------------------------------

/// Controls a running encoder's outputs from any thread. Times are QPC
/// values; the handle converts them to the session's time base.
#[derive(Clone)]
pub struct OutputControl {
    pub(crate) writer: Sender<WriterMsg>,
    pub(crate) enc: Sender<EncMsg>,
    pub(crate) origin_qpc: i64,
    pub(crate) freq: i64,
}

fn closed() -> EncodeError {
    EncodeError::Thread("mp4-writer", "the encoder has stopped".into())
}

impl OutputControl {
    fn hns(&self, qpc: i64) -> i64 {
        qpc_to_hns((qpc - self.origin_qpc).max(0), self.freq)
    }

    /// Starts writing a new file from `now_qpc` (at the next keyframe, which
    /// is requested now).
    pub fn start_file(
        &self,
        path: &Path,
        now_qpc: i64,
        done: Option<FileDone>,
    ) -> Result<(), EncodeError> {
        let file = File::create(path).map_err(|source| EncodeError::Io {
            context: "creating the output file",
            source,
        })?;
        self.writer
            .send(WriterMsg::StartFile {
                file,
                path: path.to_path_buf(),
                at_hns: self.hns(now_qpc),
                done,
            })
            .map_err(|_| closed())?;
        let _ = self.enc.send(EncMsg::ForceKey(self.hns(now_qpc)));
        Ok(())
    }

    pub fn pause_file(&self, now_qpc: i64) {
        let _ = self.writer.send(WriterMsg::PauseFile(self.hns(now_qpc)));
    }

    pub fn resume_file(&self, now_qpc: i64) {
        let at = self.hns(now_qpc);
        let _ = self.writer.send(WriterMsg::ResumeFile(at));
        let _ = self.enc.send(EncMsg::ForceKey(at));
    }

    /// Ends the file at `now_qpc`; it closes (and its `done` runs) once the
    /// video in flight has arrived.
    pub fn stop_file(&self, now_qpc: i64) {
        let _ = self.writer.send(WriterMsg::StopFile(self.hns(now_qpc)));
    }

    pub fn set_replay(&self, cfg: Option<ReplayConfig>) -> Result<(), EncodeError> {
        self.writer
            .send(WriterMsg::Replay(cfg))
            .map_err(|_| closed())
    }

    /// Saves the last `seconds` of the replay buffer to `path` on a separate
    /// thread; `done` reports the result.
    pub fn save_replay(&self, seconds: u32, path: &Path, done: FileDone) {
        let msg = WriterMsg::SaveReplay {
            seconds,
            path: path.to_path_buf(),
            done,
        };
        if let Err(e) = self.writer.send(msg) {
            if let WriterMsg::SaveReplay { done, .. } = e.0 {
                done(Err(closed()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    #[test]
    fn file_starts_at_its_start_time_and_first_key() {
        let mut c = FileClock::new(1000 * MS);
        assert_eq!(c.admit(false, true, 999 * MS), None); // audio before start
        assert_eq!(c.admit(false, true, 1000 * MS), Some(1000 * MS));
        assert_eq!(c.admit(true, false, 1010 * MS), None); // waiting for a key
        assert_eq!(c.admit(true, true, 1050 * MS), Some(1000 * MS));
        assert_eq!(c.admit(true, false, 1080 * MS), Some(1000 * MS));
    }

    #[test]
    fn pause_removes_the_span_and_waits_for_a_key() {
        let mut c = FileClock::new(0);
        assert!(c.admit(true, true, 0).is_some());
        c.pause(2000 * MS);
        // Late packets from before the pause still go in.
        assert_eq!(c.admit(true, false, 1990 * MS), Some(0));
        assert_eq!(c.admit(false, true, 2100 * MS), None);
        assert!(c.resume(5000 * MS));
        assert!(!c.resume(6000 * MS)); // not paused
                                       // Pre-pause stragglers keep the old offset; gap packets are dropped.
        assert_eq!(c.admit(false, true, 1995 * MS), Some(0));
        assert_eq!(c.admit(false, true, 4990 * MS), None);
        // After resume: audio shifted by 3 s, video waits for a key.
        assert_eq!(c.admit(false, true, 5000 * MS), Some(3000 * MS));
        assert_eq!(c.admit(true, false, 5010 * MS), None);
        assert_eq!(c.admit(true, true, 5020 * MS), Some(3000 * MS));
        assert_eq!(c.end_time(8000 * MS), 5000 * MS);
    }

    #[test]
    fn stop_ends_the_file_and_notices_later_video() {
        let mut c = FileClock::new(0);
        c.admit(true, true, 0);
        c.stop(4000 * MS);
        assert!(c.admit(true, false, 3990 * MS).is_some());
        assert!(!c.stop_reached);
        assert_eq!(c.admit(false, true, 4000 * MS), None);
        assert!(
            !c.stop_reached,
            "audio alone doesn't prove the video arrived"
        );
        assert_eq!(c.admit(true, false, 4010 * MS), None);
        assert!(c.stop_reached);
        assert_eq!(c.end_time(9000 * MS), 4000 * MS);
    }

    #[test]
    fn stop_while_paused_ends_at_the_pause() {
        let mut c = FileClock::new(500 * MS);
        c.pause(1500 * MS);
        c.stop(3000 * MS);
        assert_eq!(c.end_time(3000 * MS), 1000 * MS);
        // A session ending inside a closed gap ends at the gap's start.
        let mut c = FileClock::new(0);
        c.pause(1000 * MS);
        c.resume(2000 * MS);
        assert_eq!(c.end_time(1500 * MS), 1000 * MS);
        assert_eq!(c.end_time(2500 * MS), 1500 * MS);
    }
}
