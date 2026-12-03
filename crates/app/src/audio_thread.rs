//! The audio thread: drains WASAPI sources every ~10 ms, keeps each track
//! aligned to QPC time and sends ~40 ms PCM chunks to the encoder.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use audio::{Aligner, AudioSource, SourceKind};
use encode::timing::qpc_to_hns;
use encode::{AudioPort, AudioStreamConfig};
use tracing::{info, warn};

use crate::pause::PauseClock;

/// Sent by the video sink whenever a file (segment) starts.
pub struct AudioTargets {
    /// One per source, same order as the configs returned by [`spawn`].
    pub ports: Vec<AudioPort>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AudioStats {
    pub packets: u64,
    pub silence_frames: u64,
    pub skipped_frames: u64,
    pub discontinuities: u64,
}

const POLL: Duration = Duration::from_millis(10);
const CHUNK_MS: u64 = 40;
/// How far behind "now" idle silence-filling stays, so a late packet still fits.
const IDLE_LAG_MS: u32 = 100;

struct Track {
    source: AudioSource,
    port: Option<AudioPort>,
    aligner: Option<Aligner>,
    chunk: Vec<i16>,
    chunk_start: u64,
    chunk_frames: u64,
}

impl Track {
    fn channels(&self) -> usize {
        usize::from(self.source.format().channels)
    }

    /// Appends `silence` frames of zeros then `samples` (interleaved).
    fn append(&mut self, start_frame: u64, silence: u64, samples: &[i16]) {
        if self.chunk.is_empty() {
            self.chunk_start = start_frame;
        }
        let ch = self.channels();
        self.chunk
            .resize(self.chunk.len() + silence as usize * ch, 0);
        self.chunk.extend_from_slice(samples);
        self.chunk_frames += silence + (samples.len() / ch) as u64;
    }

    fn flush(&mut self, force: bool) {
        let rate = u64::from(self.source.format().sample_rate);
        if self.chunk.is_empty() || (!force && self.chunk_frames * 1000 < rate * CHUNK_MS) {
            return;
        }
        if let Some(port) = &mut self.port {
            if !port.send(&self.chunk, self.chunk_start) {
                self.port = None; // file finished; wait for the next target
            }
        }
        self.chunk.clear();
        self.chunk_frames = 0;
    }
}

pub struct AudioHandle {
    pub configs: Vec<AudioStreamConfig>,
    pub targets: Sender<AudioTargets>,
    pub thread: JoinHandle<AudioStats>,
}

/// Opens the sources on a new thread and returns their stream formats once
/// they are open. The thread runs until `stop` is set.
pub fn spawn(
    kinds: Vec<SourceKind>,
    qpc_freq: i64,
    pause: Arc<PauseClock>,
    stop: Arc<AtomicBool>,
) -> Result<AudioHandle> {
    let (cfg_tx, cfg_rx) = mpsc::channel();
    let (targets_tx, targets_rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || run(kinds, qpc_freq, pause, stop, cfg_tx, targets_rx))
        .context("spawning audio thread")?;
    let configs = cfg_rx
        .recv()
        .map_err(|_| anyhow!("audio thread exited during start-up"))?
        .context("opening audio devices")?;
    Ok(AudioHandle {
        configs,
        targets: targets_tx,
        thread,
    })
}

fn run(
    kinds: Vec<SourceKind>,
    qpc_freq: i64,
    pause: Arc<PauseClock>,
    stop: Arc<AtomicBool>,
    cfg_tx: Sender<Result<Vec<AudioStreamConfig>>>,
    targets_rx: Receiver<AudioTargets>,
) -> AudioStats {
    encode::com_init_mta();
    let _mmcss = capture::sys::MmcssGuard::register_audio_thread()
        .map_err(|e| warn!(error = %e, "MMCSS registration failed for the audio thread"))
        .ok();

    let mut tracks = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let opened = AudioSource::open(kind).and_then(|s| s.start().map(|()| s));
        match opened {
            Ok(source) => tracks.push(Track {
                source,
                port: None,
                aligner: None,
                chunk: Vec::new(),
                chunk_start: 0,
                chunk_frames: 0,
            }),
            Err(e) => {
                let _ = cfg_tx.send(Err(anyhow!(e).context(format!("{} source", kind.name()))));
                return AudioStats::default();
            }
        }
    }
    let configs = tracks
        .iter()
        .map(|t| {
            let f = t.source.format();
            AudioStreamConfig {
                sample_rate: f.sample_rate,
                channels: f.channels,
            }
        })
        .collect();
    let _ = cfg_tx.send(Ok(configs));

    let mut stats = AudioStats::default();
    while !stop.load(Ordering::Relaxed) {
        // A new file started: point every track at its new stream.
        while let Ok(t) = targets_rx.try_recv() {
            for (track, port) in tracks.iter_mut().zip(t.ports) {
                track.flush(true);
                let rate = port.config().sample_rate;
                track.aligner = Some(Aligner::new(rate, qpc_to_hns(port.origin_qpc, qpc_freq)));
                track.port = Some(port);
            }
        }

        let now_qpc = capture::sys::qpc_now();
        let paused_hns = qpc_to_hns(pause.paused_ticks(now_qpc), qpc_freq);
        let is_paused = pause.is_paused();
        for track in &mut tracks {
            let mut got_packet = false;
            // Split borrows: the source drains into the rest of the track.
            let Track {
                source,
                aligner,
                chunk,
                chunk_start,
                chunk_frames,
                ..
            } = track;
            let ch = usize::from(source.format().channels);
            let drained = source.drain(|p| {
                stats.packets += 1;
                got_packet = true;
                stats.discontinuities += u64::from(p.discontinuity);
                let Some(al) = aligner.as_mut() else { return };
                if is_paused {
                    return; // dropped; the pause clock removes this time from the file
                }
                let before = al.written();
                let fix = al.on_packet(p.qpc_hns, u64::from(p.frames), paused_hns);
                stats.silence_frames += fix.silence;
                stats.skipped_frames += fix.skip;
                if chunk.is_empty() {
                    *chunk_start = before;
                }
                chunk.resize(chunk.len() + fix.silence as usize * ch, 0);
                chunk
                    .extend_from_slice(&p.samples[(fix.skip as usize * ch).min(p.samples.len())..]);
                *chunk_frames += fix.silence + u64::from(p.frames) - fix.skip;
            });
            if let Err(e) = drained {
                // Device unplugged/changed: keep the timeline going with silence.
                if stats.packets > 0 || stats.silence_frames == 0 {
                    warn!(source = track.source.kind().name(), error = %e, "audio capture error; filling silence");
                }
            }
            if !got_packet && !is_paused {
                if let Some(al) = track.aligner.as_mut() {
                    let before = al.written();
                    let fill = al.idle(qpc_to_hns(now_qpc, qpc_freq), paused_hns, IDLE_LAG_MS);
                    if fill > 0 {
                        stats.silence_frames += fill;
                        track.append(before, fill, &[]);
                    }
                }
            }
            track.flush(false);
        }
        std::thread::sleep(POLL);
    }
    for track in &mut tracks {
        track.flush(true);
    }
    info!(
        packets = stats.packets,
        silence_ms = stats.silence_frames / 48,
        skipped_ms = stats.skipped_frames / 48,
        discontinuities = stats.discontinuities,
        "audio summary"
    );
    stats
}
