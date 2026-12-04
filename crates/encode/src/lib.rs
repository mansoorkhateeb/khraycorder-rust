//! Hardware video + AAC audio encoding into fragmented MP4.
//!
//! Frames arrive as D3D11 textures from Media Foundation's sample pool
//! (written by the video processor) and go straight to the hardware encoder
//! MFT, so nothing leaves the GPU until it is compressed. We drive the MFT
//! ourselves (no Sink Writer) and write the MP4 with our own muxer, because
//! Windows' fragmented-MP4 sink loses time with variable frame rate (see
//! CLAUDE.md gotchas), and the replay buffer needs the encoded packets.
//!
//! Threads:
//! - capture thread: allocates pool samples, converts into them, submits;
//! - `encoder`: feeds the asynchronous MFT and collects its output;
//! - `mft-events`: blocks on the MFT's event queue, forwards events;
//! - `mp4-writer`: muxes packets and does all file I/O;
//! - audio thread (app): encodes AAC through its [`AudioPort`]s.

pub mod bitstream;
mod mft;
pub use mux::mp4;
pub mod settings;
pub mod timing;

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use tracing::{info, warn};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;

use bitstream::ParamSets;
use mft::{AacEncoder, EncoderEvent, HwVideoEncoder};
use mux::mp4::{Mp4Writer, MuxStats, TrackKind, TrackSpec};
pub use settings::{Codec, VideoSettings};
use timing::hns_to_timescale;
use timing::KeyframeClock;
pub use timing::Timeline;

/// MP4 timescale of the video track.
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// AAC-LC frame length in samples per channel.
const AAC_FRAME: u32 = 1024;

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("{context} failed: {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error(
        "no hardware encoder available ({0}). Refusing a software encoder: on this CPU it \
         would cost far more than the performance budget. Check the Intel graphics driver."
    )]
    SoftwareEncoder(String),
    #[error("could not find the {0} encoder")]
    EncoderUnknown(&'static str),
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("{0} thread: {1}")]
    Thread(&'static str, String),
}

pub(crate) trait Ctx<T> {
    fn ctx(self, context: &'static str) -> Result<T, EncodeError>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, context: &'static str) -> Result<T, EncodeError> {
        self.map_err(|source| EncodeError::Windows { context, source })
    }
}

/// Moves an MF/COM object to another thread.
struct Sendable<T>(T);
// SAFETY: only used for Media Foundation samples, which are free-threaded;
// every thread touching them joins the MTA first.
unsafe impl<T> Send for Sendable<T> {}

/// Joins the calling thread to the multithreaded COM apartment. Idempotent.
pub fn com_init_mta() {
    // SAFETY: no preconditions. S_FALSE (already initialised) is fine; we
    // never uninitialise, the threads live as long as the recording.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// Media Foundation started for the lifetime of this guard.
pub struct MfRuntime(());

impl MfRuntime {
    pub fn start() -> Result<Self, EncodeError> {
        com_init_mta();
        // SAFETY: paired with MFShutdown in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.ctx("MFStartup")?;
        Ok(Self(()))
    }
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        // SAFETY: paired with MFStartup.
        let _ = unsafe { MFShutdown() };
    }
}

/// `YYYYMMDD-HHMMSS` in local time, for default file names.
pub fn local_timestamp() -> String {
    // SAFETY: no preconditions.
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// Which encoder was loaded and which settings it accepted.
#[derive(Debug, Clone, Default)]
pub struct EncoderInfo {
    pub name: String,
    pub hardware: bool,
    pub rate_control: &'static str,
    pub applied: Vec<&'static str>,
    pub rejected: Vec<&'static str>,
}

/// A pool texture to convert into, then pass to [`EncoderSession::submit`].
pub struct VideoFrame {
    sample: IMFSample,
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SubmitStats {
    pub submitted: u64,
    /// Encoder pool exhausted: the encoder is behind. Frame dropped.
    pub pool_empty: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct EncoderStats {
    pub frames_in: u64,
    pub packets_out: u64,
    pub keyframes: u64,
    pub forced_keyframes: u64,
    pub errors: u64,
}

/// One AAC track, fed with 16-bit interleaved PCM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStreamConfig {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioStreamConfig {
    /// AAC-LC bytes/s the MS encoder accepts: 12000/16000/20000/24000.
    fn aac_bytes_per_sec(&self) -> u32 {
        if self.channels >= 2 {
            24_000 // 192 kbit/s
        } else {
            16_000 // 128 kbit/s
        }
    }
}

enum EncMsg {
    Frame(Sendable<IMFSample>),
    Event(EncoderEvent),
    EventsClosed,
    /// Drain and stop. Payload: end of the video track (100 ns), if known.
    Finish(Option<i64>),
}

enum WriterMsg {
    VideoConfig(Vec<u8>),
    Packet {
        track: usize,
        pts: i64,
        key: bool,
        data: Vec<u8>,
    },
    /// Payload: end of the video track in [`VIDEO_TIMESCALE`] units.
    Finish(Option<i64>),
}

/// Encoder sample pool. It bounds frames in flight: when the encoder falls
/// behind, the pool runs dry and frames are dropped (counted) instead of
/// queueing up latency and memory.
const POOL_INITIAL: u32 = 4;
const POOL_MAX: u32 = 10;
/// How long finishing waits for the encoder to drain.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Encodes PCM for one audio track and sends AAC frames to the file.
pub struct AudioPort {
    encoder: AacEncoder,
    tx: Sender<WriterMsg>,
    track: usize,
    config: AudioStreamConfig,
    /// Track time (samples) of the next AAC frame.
    next_pts: Option<i64>,
    errors: u64,
    /// QPC of time zero for this file (shared with video).
    pub origin_qpc: i64,
}

impl AudioPort {
    pub fn config(&self) -> AudioStreamConfig {
        self.config
    }

    /// Encodes `pcm` (interleaved i16), which starts at frame `start_frame`
    /// of the track's continuous timeline. Returns false once the file is
    /// finished.
    pub fn send(&mut self, pcm: &[i16], start_frame: u64) -> bool {
        if pcm.is_empty() {
            return true;
        }
        let rate = i128::from(self.config.sample_rate.max(1));
        let frames = (pcm.len() / usize::from(self.config.channels.max(1))) as i128;
        let time = (i128::from(start_frame) * 10_000_000 / rate) as i64;
        let duration = (frames * 10_000_000 / rate) as i64;
        let next = self.next_pts.get_or_insert(start_frame as i64);
        let (tx, track) = (&self.tx, self.track);
        let mut open = true;
        let result = self.encoder.encode(pcm, time, duration, |frame| {
            let msg = WriterMsg::Packet {
                track,
                pts: *next,
                key: true,
                data: frame.to_vec(),
            };
            open &= tx.send(msg).is_ok();
            *next += i64::from(AAC_FRAME);
        });
        if let Err(e) = result {
            self.errors += 1;
            if self.errors == 1 {
                warn!(error = %e, "AAC encoding failed; dropping audio (further failures only counted)");
            }
        }
        open
    }
}

pub struct EncoderSession {
    path: PathBuf,
    info: EncoderInfo,
    allocator: IMFVideoSampleAllocatorEx,
    _manager: IMFDXGIDeviceManager,
    enc_tx: Sender<EncMsg>,
    enc_thread: Option<JoinHandle<EncoderStats>>,
    writer_thread: Option<JoinHandle<Result<MuxStats, EncodeError>>>,
    timeline: Timeline,
    ports: Vec<AudioPort>,
    origin_qpc: i64,
    pub stats: SubmitStats,
}

impl EncoderSession {
    /// Creates the file, configures the hardware encoder (and an AAC encoder
    /// per audio track) and starts the threads. `origin_qpc` is time zero.
    pub fn start(
        device: &ID3D11Device,
        path: &Path,
        settings: VideoSettings,
        audio: &[AudioStreamConfig],
        origin_qpc: i64,
        qpc_freq: i64,
    ) -> Result<Self, EncodeError> {
        // --- device manager -------------------------------------------------
        let mut token = 0u32;
        let mut manager = None;
        // SAFETY: valid out-pointers.
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
            .ctx("MFCreateDXGIDeviceManager")?;
        let manager = manager.ok_or(EncodeError::EncoderUnknown("device manager"))?;
        // SAFETY: valid manager and device; token from creation.
        unsafe { manager.ResetDevice(device, token) }.ctx("IMFDXGIDeviceManager::ResetDevice")?;

        // --- encoders -------------------------------------------------------
        let (encoder, events) = HwVideoEncoder::create(&manager, &settings)?;
        let info = encoder.info.clone();
        info!(
            encoder = %info.name,
            hardware = info.hardware,
            codec = settings.codec.name(),
            size = %format_args!("{}x{}", settings.width, settings.height),
            rate_control = info.rate_control,
            quality = settings.quality,
            applied = ?info.applied,
            rejected = ?info.rejected,
            "video encoder configured"
        );
        let aac: Vec<AacEncoder> = audio
            .iter()
            .map(AacEncoder::create)
            .collect::<Result<_, _>>()?;

        // --- sample pool ----------------------------------------------------
        let allocator = create_pool(&manager, &settings)?;

        // --- file + threads -------------------------------------------------
        let file = File::create(path).map_err(|source| EncodeError::Io {
            context: "creating the output file",
            source,
        })?;
        let mut specs = vec![TrackSpec {
            kind: TrackKind::Video {
                codec: settings.codec,
                width: settings.width,
                height: settings.height,
                config: Vec::new(), // filled from the first keyframe
            },
            timescale: VIDEO_TIMESCALE,
            default_duration: VIDEO_TIMESCALE / settings.fps.max(1),
        }];
        for a in audio {
            specs.push(TrackSpec {
                kind: TrackKind::Audio {
                    sample_rate: a.sample_rate,
                    channels: a.channels,
                    asc: bitstream::aac_audio_specific_config(a.sample_rate, a.channels).to_vec(),
                    bitrate: a.aac_bytes_per_sec() * 8,
                },
                timescale: a.sample_rate,
                default_duration: AAC_FRAME,
            });
        }

        let (writer_tx, writer_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::channel();
        let writer_thread = std::thread::Builder::new()
            .name("mp4-writer".into())
            .spawn(move || writer_loop(file, specs, writer_rx, recycle_tx))
            .map_err(|e| EncodeError::Thread("mp4-writer", e.to_string()))?;

        let (enc_tx, enc_rx) = mpsc::channel();
        let pump_tx = enc_tx.clone();
        std::thread::Builder::new()
            .name("mft-events".into())
            .spawn(move || {
                com_init_mta();
                // Ends when the MFT shuts down or the encoder thread is gone.
                while let Some(ev) = events.next() {
                    if pump_tx.send(EncMsg::Event(ev)).is_err() {
                        return;
                    }
                }
                let _ = pump_tx.send(EncMsg::EventsClosed);
            })
            .map_err(|e| EncodeError::Thread("mft-events", e.to_string()))?;

        let codec = settings.codec;
        let key_interval = i64::from(settings.gop_seconds.max(1)) * 10_000_000;
        let enc_writer = writer_tx.clone();
        let enc_thread = std::thread::Builder::new()
            .name("encoder".into())
            .spawn(move || {
                encoder_loop(encoder, codec, key_interval, enc_rx, enc_writer, recycle_rx)
            })
            .map_err(|e| EncodeError::Thread("encoder", e.to_string()))?;

        let ports = aac
            .into_iter()
            .zip(audio)
            .enumerate()
            .map(|(i, (encoder, &config))| AudioPort {
                encoder,
                tx: writer_tx.clone(),
                track: i + 1,
                config,
                next_pts: None,
                errors: 0,
                origin_qpc,
            })
            .collect();

        info!(path = %path.display(), "recording started");
        Ok(Self {
            path: path.to_path_buf(),
            info,
            allocator,
            _manager: manager,
            enc_tx,
            enc_thread: Some(enc_thread),
            writer_thread: Some(writer_thread),
            timeline: Timeline::new(origin_qpc, qpc_freq),
            ports,
            origin_qpc,
            stats: SubmitStats::default(),
        })
    }

    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    pub fn origin_qpc(&self) -> i64 {
        self.origin_qpc
    }

    /// The audio ports, one per configured track, in order. Hand them to
    /// the audio thread; callable once.
    pub fn take_audio_ports(&mut self) -> Vec<AudioPort> {
        std::mem::take(&mut self.ports)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Takes a texture from the encoder's pool. `None` (counted) when the
    /// encoder hasn't released enough frames yet: drop this frame.
    #[inline]
    pub fn acquire_frame(&mut self) -> Option<VideoFrame> {
        // SAFETY: valid allocator.
        let sample = match unsafe { self.allocator.AllocateSample() } {
            Ok(s) => s,
            Err(_) => {
                self.stats.pool_empty += 1;
                return None;
            }
        };
        // SAFETY: allocator samples have one IMFDXGIBuffer wrapping a texture.
        unsafe {
            let buffer = sample.GetBufferByIndex(0).ok()?;
            // Pool buffers start with a current length of 0, which encoders
            // may reject. The texture is always full.
            if buffer.GetCurrentLength().ok()? == 0 {
                buffer.SetCurrentLength(buffer.GetMaxLength().ok()?).ok()?;
            }
            let dxgi: IMFDXGIBuffer = buffer.cast().ok()?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).ok()?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let subresource = dxgi.GetSubresourceIndex().ok()?;
            Some(VideoFrame {
                sample,
                texture,
                subresource,
            })
        }
    }

    /// Stamps the frame with its present time and hands it to the encoder
    /// thread. Never blocks.
    #[inline]
    pub fn submit(&mut self, frame: VideoFrame, present_qpc: i64, paused_ticks: i64) {
        let hns = self.timeline.to_hns(present_qpc, paused_ticks);
        if mft::set_sample_time(&frame.sample, hns, 1)
            && self
                .enc_tx
                .send(EncMsg::Frame(Sendable(frame.sample)))
                .is_ok()
        {
            self.stats.submitted += 1;
        }
    }

    /// Drains the encoder and finalises the file; the last frame lasts until
    /// `end_qpc` (the stop time). Blocks until the file is complete.
    pub fn finish_at(&mut self, end_qpc: i64, paused_ticks: i64) -> Result<MuxStats, EncodeError> {
        let end = self.timeline.peek_hns(end_qpc, paused_ticks);
        let end = self.timeline.last_hns().map(|last| end.max(last + 1));
        self.finish_inner(end)
    }

    /// Like [`finish_at`](Self::finish_at) without a stop time: the last
    /// frame gets the nominal frame duration.
    pub fn finish(&mut self) -> Result<MuxStats, EncodeError> {
        self.finish_inner(None)
    }

    fn finish_inner(&mut self, end_hns: Option<i64>) -> Result<MuxStats, EncodeError> {
        let (Some(enc), Some(writer)) = (self.enc_thread.take(), self.writer_thread.take()) else {
            return Ok(MuxStats::default());
        };
        let _ = self.enc_tx.send(EncMsg::Finish(end_hns));
        let enc_stats = enc
            .join()
            .map_err(|_| EncodeError::Thread("encoder", "panicked".into()))?;
        self.ports.clear();
        let mux = writer
            .join()
            .map_err(|_| EncodeError::Thread("mp4-writer", "panicked".into()))??;
        info!(
            path = %self.path.display(),
            frames_submitted = self.stats.submitted,
            pool_empty_drops = self.stats.pool_empty,
            frames_encoded = enc_stats.frames_in,
            video_packets = enc_stats.packets_out,
            keyframes = enc_stats.keyframes,
            forced_keyframes = enc_stats.forced_keyframes,
            encoder_errors = enc_stats.errors,
            fragments = mux.fragments,
            samples = mux.samples,
            bytes = mux.bytes,
            "recording finalised"
        );
        Ok(mux)
    }
}

impl Drop for EncoderSession {
    fn drop(&mut self) {
        if self.enc_thread.is_some() {
            if let Err(e) = self.finish() {
                warn!(error = %e, "finalising recording failed");
            }
        }
    }
}

fn create_pool(
    manager: &IMFDXGIDeviceManager,
    s: &VideoSettings,
) -> Result<IMFVideoSampleAllocatorEx, EncodeError> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: valid IID and out-pointer; on success raw is an owned
    // IMFVideoSampleAllocatorEx reference.
    let allocator = unsafe {
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)
            .ctx("MFCreateVideoSampleAllocatorEx")?;
        IMFVideoSampleAllocatorEx::from_raw(raw)
    };
    let attrs = create_attributes(2)?;
    let nv12 = mft::nv12_type(s)?;
    // SAFETY: valid objects; constants as keys.
    unsafe {
        attrs
            .SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)
            .ctx("set MF_SA_D3D11_BINDFLAGS")?;
        allocator
            .SetDirectXManager(manager)
            .ctx("allocator SetDirectXManager")?;
        allocator
            .InitializeSampleAllocatorEx(POOL_INITIAL, POOL_MAX, &attrs, &nv12)
            .ctx("InitializeSampleAllocatorEx")?;
    }
    Ok(allocator)
}

fn note_error(stats: &mut EncoderStats, e: &dyn std::fmt::Display) {
    stats.errors += 1;
    if stats.errors == 1 {
        warn!(error = %e, "video encoder error (further errors only counted)");
    }
}

/// Feeds the asynchronous MFT: frames wait in `queue` until the MFT asks for
/// input; each HaveOutput event yields one packet for the writer.
fn encoder_loop(
    encoder: HwVideoEncoder,
    codec: Codec,
    key_interval_hns: i64,
    rx: Receiver<EncMsg>,
    writer: Sender<WriterMsg>,
    recycle: Receiver<Vec<u8>>,
) -> EncoderStats {
    com_init_mta();
    let mut stats = EncoderStats::default();
    let mut keys = KeyframeClock::new(key_interval_hns);
    let mut queue: VecDeque<Sendable<IMFSample>> = VecDeque::with_capacity(POOL_MAX as usize);
    let mut credits = 0u32;
    let mut params = ParamSets::default();
    let mut config_sent = false;
    let mut finishing: Option<Option<i64>> = None;
    let mut draining = false;

    loop {
        let msg = if finishing.is_some() {
            match rx.recv_timeout(DRAIN_TIMEOUT) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    warn!("encoder did not finish draining in time; closing the file anyway");
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        };
        match msg {
            EncMsg::Frame(s) => queue.push_back(s),
            EncMsg::Event(EncoderEvent::NeedInput) => credits += 1,
            EncMsg::Event(EncoderEvent::HaveOutput) => match encoder.output() {
                Ok(Some(sample)) => {
                    let packet = mft::with_sample_bytes(&sample, |bytes, meta| {
                        let mut data = recycle.try_recv().unwrap_or_default();
                        data.clear();
                        let key = bitstream::annexb_to_mp4(codec, bytes, &mut data, &mut params)
                            || meta.clean_point;
                        (data, key, meta.time_hns)
                    });
                    match packet {
                        Ok((data, key, time)) => {
                            if !config_sent {
                                if let Some(cfg) = params.decoder_config(codec) {
                                    let _ = writer.send(WriterMsg::VideoConfig(cfg));
                                    config_sent = true;
                                }
                            }
                            if !data.is_empty() {
                                if key {
                                    keys.on_output_key(time);
                                }
                                stats.packets_out += 1;
                                stats.keyframes += u64::from(key);
                                let _ = writer.send(WriterMsg::Packet {
                                    track: 0,
                                    pts: hns_to_timescale(time, VIDEO_TIMESCALE),
                                    key,
                                    data,
                                });
                            }
                        }
                        Err(e) => note_error(&mut stats, &e),
                    }
                }
                Ok(None) => {}
                Err(e) => note_error(&mut stats, &e),
            },
            EncMsg::Event(EncoderEvent::DrainComplete) => break,
            EncMsg::Event(EncoderEvent::Other) => {}
            EncMsg::EventsClosed => break,
            EncMsg::Finish(end) => finishing = Some(end),
        }
        while credits > 0 {
            let Some(s) = queue.pop_front() else { break };
            credits -= 1;
            // SAFETY: valid sample, stamped by `submit`.
            let time = unsafe { s.0.GetSampleTime() }.unwrap_or(0);
            if keys.on_input(time) && encoder.force_keyframe() {
                stats.forced_keyframes += 1;
            }
            match encoder.input(&s.0) {
                Ok(()) => stats.frames_in += 1,
                Err(e) => note_error(&mut stats, &e),
            }
        }
        if finishing.is_some() && queue.is_empty() && !draining {
            draining = true;
            if let Err(e) = encoder.drain() {
                note_error(&mut stats, &e);
                break;
            }
        }
    }
    encoder.shutdown();
    let end = finishing
        .flatten()
        .map(|hns| hns_to_timescale(hns, VIDEO_TIMESCALE));
    let _ = writer.send(WriterMsg::Finish(end));
    stats
}

fn io_err(context: &'static str) -> impl Fn(std::io::Error) -> EncodeError {
    move |source| EncodeError::Io { context, source }
}

/// Owns the file. Packets that arrive before the video decoder config
/// (known from the first keyframe) are held until the header can be written.
fn writer_loop(
    file: File,
    mut specs: Vec<TrackSpec>,
    rx: Receiver<WriterMsg>,
    recycle: Sender<Vec<u8>>,
) -> Result<MuxStats, EncodeError> {
    let mut file = Some(file);
    let mut mux: Option<Mp4Writer<BufWriter<File>>> = None;
    let mut early: Vec<(usize, i64, bool, Vec<u8>)> = Vec::new();
    let mut failure: Option<EncodeError> = None;
    let mut end = None;

    while let Ok(msg) = rx.recv() {
        match msg {
            WriterMsg::VideoConfig(cfg) => {
                if mux.is_some() {
                    continue;
                }
                if let TrackKind::Video { config, .. } = &mut specs[0].kind {
                    *config = cfg;
                }
                let Some(f) = file.take() else { continue };
                match Mp4Writer::new(BufWriter::with_capacity(1 << 20, f), specs.clone()) {
                    Ok(mut m) => {
                        for (track, pts, key, data) in early.drain(..) {
                            if let Err(e) = m.push(track, pts, &data, key) {
                                failure.get_or_insert(io_err("writing the recording")(e));
                            }
                        }
                        mux = Some(m);
                    }
                    Err(e) => failure = Some(io_err("writing the MP4 header")(e)),
                }
            }
            WriterMsg::Packet {
                track,
                pts,
                key,
                data,
            } => match &mut mux {
                Some(m) => {
                    if failure.is_none() {
                        if let Err(e) = m.push(track, pts, &data, key) {
                            warn!(error = %e, "writing the recording failed; stopping the file");
                            failure = Some(io_err("writing the recording")(e));
                        }
                    }
                    if track == 0 {
                        let _ = recycle.send(data);
                    }
                }
                None if early.len() < 10_000 => early.push((track, pts, key, data)),
                None => {}
            },
            WriterMsg::Finish(video_end) => {
                end = video_end;
                break;
            }
        }
    }

    if let Some(e) = failure {
        return Err(e);
    }
    let Some(m) = mux else {
        warn!("no video was encoded; the file is empty");
        return Ok(MuxStats::default());
    };
    let mut ends = vec![None; specs.len()];
    ends[0] = end;
    let (_, stats) = m
        .finish(&ends)
        .map_err(io_err("finalising the recording"))?;
    Ok(stats)
}

pub(crate) fn create_attributes(size: u32) -> Result<IMFAttributes, EncodeError> {
    let mut attrs = None;
    // SAFETY: valid out-pointer.
    unsafe { MFCreateAttributes(&mut attrs, size) }.ctx("MFCreateAttributes")?;
    attrs.ok_or(EncodeError::EncoderUnknown("attribute store"))
}

pub(crate) fn get_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    // SAFETY: buffer and length out-pointer live for the call.
    unsafe { attrs.GetString(key, &mut buf, Some(&mut len)) }.ok()?;
    let len = (len as usize).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}
