//! Hardware video + AAC audio encoding into fragmented MP4.
//!
//! Frames arrive as D3D11 textures from our own sample pool
//! (written by the video processor) and go straight to the hardware encoder
//! MFT, so nothing leaves the GPU until it is compressed. We drive the MFT
//! ourselves (no Sink Writer) and write the MP4 with our own muxer, because
//! Windows' fragmented-MP4 sink loses time with variable frame rate (see
//! CLAUDE.md gotchas), and the replay buffer needs the encoded packets.
//!
//! Threads:
//! - capture thread: picks a free pool sample, converts into it, submits;
//! - `encoder`: feeds the asynchronous MFT and collects its output;
//! - `mft-events`: blocks on the MFT's event queue, forwards events;
//! - `mp4-writer`: muxes packets and does all file I/O;
//! - audio thread (app): encodes AAC through its [`AudioPort`]s.

pub mod adaptive;
pub mod bitstream;
mod gpu_priority;
mod mft;
pub use mux::mp4;
mod output;
pub mod settings;
pub mod timing;

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;

use bitstream::ParamSets;
use mft::{AacEncoder, EncoderEvent, HwVideoEncoder};
use mux::mp4::{MuxStats, TrackKind, TrackSpec};
pub use mux::replay::ReplayConfig;
pub use output::{FileDone, FileSummary, OutputControl};
use output::{Writer, WriterMsg};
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
        "no hardware encoder available ({0}). Refusing a software encoder: it would cost far \
         more CPU than a recorder should. Install or update the graphics driver of the GPU \
         your monitor is plugged into."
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

/// Registers the calling thread with MMCSS as a "Capture" task, like the
/// capture thread, until the thread ends (Windows reverts it then).
///
/// Measured 2026-12-09 (Valorant ~100 fps on the 940MX, i7-7500U 2C/4T):
/// at normal priority the encoder threads lost the CPU to the game for
/// seconds at a time (ProcessInput avg 22 ms, stalls up to 13 s, 44,678
/// frames dropped in 27 min) while the MMCSS capture thread kept up. Our
/// work is ~1-2% CPU, so being scheduled promptly costs the game little.
fn mmcss_boost(thread: &'static str) {
    let mut task_index = 0u32;
    // SAFETY: static wide string; valid out-pointer. The handle is never
    // reverted: the boost should last as long as the thread.
    match unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut task_index) } {
        Ok(_) => tracing::debug!(thread, "thread registered with MMCSS"),
        Err(e) => tracing::warn!(thread, error = %e, "MMCSS registration failed"),
    }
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

pub const VENDOR_INTEL: u32 = 0x8086;
pub const VENDOR_NVIDIA: u32 = 0x10DE;

/// Whether Windows lists a hardware encoder for this GPU vendor and codec.
/// Only the driver's registration is checked; nothing is opened.
pub fn has_hardware_encoder(vendor_id: u32, codec: Codec) -> bool {
    let run = || {
        let _mf = MfRuntime::start()?;
        mft::has_hardware_encoder(vendor_id, codec)
    };
    run().unwrap_or_else(|e: EncodeError| {
        warn!(error = %e, "listing hardware encoders failed");
        false
    })
}

/// PCI vendor of the GPU `device` runs on.
fn device_vendor(device: &ID3D11Device) -> Result<u32, EncodeError> {
    // SAFETY: valid device; plain COM getters.
    unsafe {
        let dxgi: IDXGIDevice = device.cast().ctx("query IDXGIDevice")?;
        let adapter = dxgi.GetAdapter().ctx("IDXGIDevice::GetAdapter")?;
        Ok(adapter.GetDesc().ctx("IDXGIAdapter::GetDesc")?.VendorId)
    }
}

/// Which encoder was loaded and which settings it accepted.
#[derive(Debug, Clone, Default)]
pub struct EncoderInfo {
    pub name: String,
    pub hardware: bool,
    /// The MFT allocates its output samples (else we reuse one of ours).
    pub provides_samples: bool,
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

// SAFETY: the sample and its D3D11 texture are free-threaded (MF samples;
// the D3D11 device is created thread-safe). Frames move from the pool thread
// to the capture thread, which joins the MTA.
unsafe impl Send for VideoFrame {}

impl VideoFrame {
    /// Another handle to the same pool slot (reference counts only).
    fn share(&self) -> Self {
        Self {
            sample: self.sample.clone(),
            texture: self.texture.clone(),
            subresource: self.subresource,
        }
    }
}

/// One pool slot: an NV12 texture the video processor can render into,
/// wrapped in a sample the encoder accepts. Called at start only.
fn create_pool_frame(
    device: &ID3D11Device,
    s: &VideoSettings,
    vendor_id: u32,
) -> Result<VideoFrame, EncodeError> {
    let mut bind = D3D11_BIND_RENDER_TARGET.0 as u32;
    if vendor_id != VENDOR_INTEL {
        // What Chromium gives the vendor MFTs; the Intel path is measured
        // without it and stays as it is.
        bind |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: s.width,
        Height: s.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: valid descriptor and out-pointer; no initial data.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .ctx("CreateTexture2D (encoder pool)")?;
    let texture = texture.ok_or(EncodeError::EncoderUnknown("pool texture"))?;
    // SAFETY: valid texture; subresource 0 exists. The buffer and sample
    // keep their own references.
    let sample = unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)
            .ctx("MFCreateDXGISurfaceBuffer")?;
        // DXGI buffers start with a current length of 0, which encoders may
        // reject. The texture is always full.
        let len = buffer
            .cast::<IMF2DBuffer>()
            .and_then(|b| b.GetContiguousLength());
        buffer
            .SetCurrentLength(len.ctx("IMF2DBuffer::GetContiguousLength")?)
            .ctx("IMFMediaBuffer::SetCurrentLength")?;
        let sample = MFCreateSample().ctx("MFCreateSample")?;
        sample.AddBuffer(&buffer).ctx("IMFSample::AddBuffer")?;
        sample
    };
    Ok(VideoFrame {
        sample,
        texture,
        subresource: 0,
    })
}

/// True when `sample` has no other reference than the caller's: the encoder
/// and the capture thread are done with it.
fn only_reference(sample: &IMFSample) -> bool {
    let unknown: &windows::core::IUnknown = sample;
    // SAFETY: AddRef then Release on a live COM object (we hold a reference),
    // a net change of zero; Release returns the count that remains. Others
    // can only drop references meanwhile, never gain one: no one else has it.
    let remaining = unsafe {
        let vtable = unknown.vtable();
        (vtable.AddRef)(unknown.as_raw());
        (vtable.Release)(unknown.as_raw())
    };
    remaining == 1
}

/// Our own encoder input pool: `POOL_SIZE` NV12 textures, each wrapped once
/// in an `IMFSample`, all created up front. The capture thread picks a free
/// one itself: a texture is free once only the pool holds its sample (the
/// encoder has released it), and checking that is one AddRef/Release pair
/// per slot, so `take` never blocks and needs no other thread.
///
/// Why not Media Foundation's sample allocator: measured on HD 620, its
/// `AllocateSample` took a steady ~30 ms per call while the Intel MFT was
/// encoding (not the device-manager lock: that waited 4 us), which capped
/// encoding at ~33 fps. The encoder reads a texture through the same D3D11
/// device and immediate context as the video processor writes it, so the
/// driver orders the GPU accesses; no fence is needed.
///
/// Why no helper thread (until 1.0.1 a `sample-pool` thread kept 2 frames
/// ready): with a game on every core that thread wasn't scheduled in time,
/// and the capture thread found nothing ready although textures were free
/// (Valorant clip 2026-12-10: 566 drops, 0 times the pool was really empty).
struct SamplePool {
    slots: Vec<VideoFrame>,
    /// Round robin: the search starts after the slot handed out last.
    next: usize,
    handed_out: u64,
}

impl SamplePool {
    fn start(
        device: &ID3D11Device,
        s: &VideoSettings,
        vendor_id: u32,
    ) -> Result<Self, EncodeError> {
        let slots = (0..POOL_SIZE)
            .map(|_| create_pool_frame(device, s, vendor_id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            slots,
            next: 0,
            handed_out: 0,
        })
    }

    /// A free slot, or `None` when the encoder still holds every texture.
    /// Only this (capture) thread hands slots out, so a slot seen free stays
    /// free until it is taken here.
    #[inline]
    fn take(&mut self) -> Option<VideoFrame> {
        let n = self.slots.len();
        let i = (0..n)
            .map(|k| (self.next + k) % n)
            .find(|&i| only_reference(&self.slots[i].sample))?;
        self.next = i + 1;
        self.handed_out += 1;
        Some(self.slots[i].share())
    }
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
    /// Time in ProcessInput / ProcessOutput (sum, max).
    pub input_time: (Duration, Duration),
    pub output_time: (Duration, Duration),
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

pub(crate) enum EncMsg {
    Frame(Sendable<IMFSample>),
    Event(EncoderEvent),
    EventsClosed,
    /// Make the first input frame at or after this time (100 ns) a keyframe:
    /// a file starts or resumes there. Frames already queued are older.
    ForceKey(i64),
    /// Drain and stop. Payload: end of the video track (100 ns), if known.
    Finish(Option<i64>),
}

/// Encoder input pool (see [`SamplePool`]). It bounds frames in flight: when the encoder falls
/// behind, the pool runs dry and frames are dropped (counted) instead of
/// queueing up latency and memory.
const POOL_SIZE: usize = 10;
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

/// Where a new encoder session sends its packets from the start. Both can be
/// changed later through [`EncoderSession::control`].
#[derive(Default)]
pub struct Outputs {
    /// A file starting at the session's origin.
    pub file: Option<(PathBuf, Option<FileDone>)>,
    pub replay: Option<ReplayConfig>,
}

pub struct EncoderSession {
    path: Option<PathBuf>,
    info: EncoderInfo,
    pool: SamplePool,
    _manager: IMFDXGIDeviceManager,
    enc_tx: Sender<EncMsg>,
    enc_thread: Option<JoinHandle<EncoderStats>>,
    writer_thread: Option<JoinHandle<Result<MuxStats, EncodeError>>>,
    control: OutputControl,
    timeline: Timeline,
    ports: Vec<AudioPort>,
    origin_qpc: i64,
    pub stats: SubmitStats,
    /// Set on NVIDIA: flushed after each frame is written, or its MFT may not
    /// see the new picture (Chromium does the same).
    flush: Option<ID3D11DeviceContext>,
    /// Nominal frame duration (100 ns), stamped on every input frame.
    frame_hns: i64,
    /// Pool-empty drops, shared with the encoder thread's per-second log.
    drops: Arc<AtomicU64>,
    /// Raised GPU priority (config `recording.gpu_priority`); restored when
    /// the session is dropped, after `Drop` has finished the encoder.
    _gpu_priority: Option<gpu_priority::GpuPriority>,
}

impl EncoderSession {
    /// Configures the hardware encoder (and an AAC encoder per audio track),
    /// opens the outputs and starts the threads. `origin_qpc` is time zero.
    pub fn start(
        device: &ID3D11Device,
        outputs: Outputs,
        settings: VideoSettings,
        audio: &[AudioStreamConfig],
        origin_qpc: i64,
        qpc_freq: i64,
    ) -> Result<Self, EncodeError> {
        // Before the MFT creates any GPU context of its own.
        let gpu_priority = settings
            .gpu_priority
            .then(|| gpu_priority::GpuPriority::raise(device));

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
        let vendor_id = device_vendor(device)?;
        let (encoder, events) = HwVideoEncoder::create(&manager, vendor_id, &settings)?;
        let info = encoder.info.clone();
        info!(
            encoder = %info.name,
            hardware = info.hardware,
            codec = settings.codec.name(),
            size = %format_args!("{}x{}", settings.width, settings.height),
            rate_control = info.rate_control,
            quality = settings.quality,
            applied = ?info.applied,
            provides_samples = info.provides_samples,
            rejected = ?info.rejected,
            "video encoder configured"
        );
        if settings.codec == Codec::Hevc && vendor_id == VENDOR_INTEL {
            // Measured on HD 620 (Kaby Lake), 1366x768 at 60 fps: HEVC used
            // ~21% of the Intel 3D engine vs ~3.4% for H.264.
            warn!("HEVC on this GPU runs largely on the 3D engine (measured ~6x H.264's 3D load); prefer H.264 while gaming");
        }
        let aac: Vec<AacEncoder> = audio
            .iter()
            .map(AacEncoder::create)
            .collect::<Result<_, _>>()?;

        // --- sample pool ----------------------------------------------------
        let pool = SamplePool::start(device, &settings, vendor_id)?;

        let flush = if vendor_id == VENDOR_NVIDIA {
            // SAFETY: valid device; the context is multithread-protected.
            Some(unsafe { device.GetImmediateContext() }.ctx("GetImmediateContext")?)
        } else {
            None
        };

        // --- outputs + threads ----------------------------------------------
        let Outputs { file, replay } = outputs;
        let path = file.as_ref().map(|(p, _)| p.clone());
        let file = match file {
            Some((p, done)) => {
                let f = File::create(&p).map_err(|source| EncodeError::Io {
                    context: "creating the output file",
                    source,
                })?;
                Some((f, p, done))
            }
            None => None,
        };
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
        // Queued before any packet: the file and the ring start at the origin.
        if let Some((file, path, done)) = file {
            let _ = writer_tx.send(WriterMsg::StartFile {
                file,
                path,
                at_hns: 0,
                done,
            });
        }
        if replay.is_some() {
            let _ = writer_tx.send(WriterMsg::Replay(replay));
        }
        let writer = Writer::new(specs, recycle_tx);
        let writer_thread = std::thread::Builder::new()
            .name("mp4-writer".into())
            .spawn(move || {
                mmcss_boost("mp4-writer");
                output::writer_loop(writer, writer_rx)
            })
            .map_err(|e| EncodeError::Thread("mp4-writer", e.to_string()))?;

        let (enc_tx, enc_rx) = mpsc::channel();
        let pump_tx = enc_tx.clone();
        std::thread::Builder::new()
            .name("mft-events".into())
            .spawn(move || {
                com_init_mta();
                mmcss_boost("mft-events");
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
        let drops = Arc::new(AtomicU64::new(0));
        let enc_drops = drops.clone();
        let enc_thread = std::thread::Builder::new()
            .name("encoder".into())
            .spawn(move || {
                mmcss_boost("encoder");
                encoder_loop(
                    encoder,
                    codec,
                    key_interval,
                    enc_rx,
                    enc_writer,
                    recycle_rx,
                    &enc_drops,
                )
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

        let control = OutputControl {
            writer: writer_tx,
            enc: enc_tx.clone(),
            origin_qpc,
            freq: qpc_freq,
        };
        match &path {
            Some(p) => {
                info!(path = %p.display(), replay = replay.is_some(), "encoder session started")
            }
            None => info!(
                replay = replay.is_some(),
                "encoder session started (no file)"
            ),
        }
        Ok(Self {
            path,
            info,
            pool,
            _manager: manager,
            control,
            enc_tx,
            enc_thread: Some(enc_thread),
            writer_thread: Some(writer_thread),
            timeline: Timeline::new(origin_qpc, qpc_freq),
            ports,
            origin_qpc,
            stats: SubmitStats::default(),
            flush,
            frame_hns: settings.frame_duration_hns(),
            drops,
            _gpu_priority: gpu_priority,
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

    /// The file opened at the start, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A handle for changing the outputs (file, replay buffer) from any thread.
    pub fn control(&self) -> OutputControl {
        self.control.clone()
    }

    /// Takes a texture from the encoder's pool. `None` (counted) when the
    /// encoder hasn't released enough frames yet: drop this frame.
    /// Never blocks.
    #[inline]
    pub fn acquire_frame(&mut self) -> Option<VideoFrame> {
        let frame = self.pool.take();
        if frame.is_none() {
            self.stats.pool_empty += 1;
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
        frame
    }

    /// Stamps the frame with its present time and hands it to the encoder
    /// thread. Never blocks.
    #[inline]
    pub fn submit(&mut self, frame: VideoFrame, present_qpc: i64, paused_ticks: i64) {
        let hns = self.timeline.to_hns(present_qpc, paused_ticks);
        if let Some(context) = &self.flush {
            // SAFETY: valid context; only submits queued GPU commands.
            unsafe { context.Flush() };
        }
        if mft::set_sample_time(&frame.sample, hns, self.frame_hns)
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
            path = %self.path.as_deref().map_or_else(|| "(none)".into(), |p| p.display().to_string()),
            frames_submitted = self.stats.submitted,
            pool_empty_drops = self.stats.pool_empty,
            pool_handed_out = self.pool.handed_out,
            frames_encoded = enc_stats.frames_in,
            video_packets = enc_stats.packets_out,
            keyframes = enc_stats.keyframes,
            forced_keyframes = enc_stats.forced_keyframes,
            encoder_errors = enc_stats.errors,
            input_avg_us = enc_stats.input_time.0.as_micros() / u128::from(enc_stats.frames_in.max(1)),
            input_max_us = enc_stats.input_time.1.as_micros(),
            output_avg_us = enc_stats.output_time.0.as_micros() / u128::from(enc_stats.packets_out.max(1)),
            output_max_us = enc_stats.output_time.1.as_micros(),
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

/// Runs `f`, adding its duration to `acc` (sum, max).
fn timed<T>(acc: &mut (Duration, Duration), f: impl FnOnce() -> T) -> T {
    let t0 = std::time::Instant::now();
    let r = f();
    let d = t0.elapsed();
    acc.0 += d;
    acc.1 = acc.1.max(d);
    r
}

fn note_error(stats: &mut EncoderStats, e: &dyn std::fmt::Display) {
    stats.errors += 1;
    if stats.errors == 1 {
        warn!(error = %e, "video encoder error (further errors only counted)");
    }
}

/// Encoder-side numbers for the once-a-second `encoder 1s` log line, so a
/// game session shows where frames are lost: dropped before the encoder (pool
/// empty), waiting for the MFT to ask (`queued`), or slow inside it (latency).
struct SecondStats {
    start: Instant,
    frames_in: u32,
    packets_out: u32,
    latency_sum: Duration,
    latency_max: Duration,
    input_max: Duration,
    drops_seen: u64,
}

impl SecondStats {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            frames_in: 0,
            packets_out: 0,
            latency_sum: Duration::ZERO,
            latency_max: Duration::ZERO,
            input_max: Duration::ZERO,
            drops_seen: 0,
        }
    }

    #[inline]
    fn on_output(&mut self, latency: Duration) {
        self.packets_out += 1;
        self.latency_sum += latency;
        self.latency_max = self.latency_max.max(latency);
    }

    /// Logs and resets once at least a second has passed.
    #[inline]
    fn maybe_log(&mut self, drops: &AtomicU64, queued: usize, in_mft: usize) {
        if self.start.elapsed() < Duration::from_secs(1) {
            return;
        }
        let total = drops.load(Ordering::Relaxed);
        let dropped = total - self.drops_seen;
        if self.frames_in > 0 || self.packets_out > 0 || dropped > 0 {
            let avg_us = self.latency_sum.as_micros() / u128::from(self.packets_out.max(1));
            info!(
                frames_in = self.frames_in,
                packets_out = self.packets_out,
                pool_drops = dropped,
                queued,
                in_mft,
                lat_avg_us = avg_us,
                lat_max_us = self.latency_max.as_micros(),
                input_max_us = self.input_max.as_micros(),
                "encoder 1s"
            );
        }
        *self = Self {
            drops_seen: total,
            ..Self::new()
        };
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
    drops: &AtomicU64,
) -> EncoderStats {
    com_init_mta();
    let mut stats = EncoderStats::default();
    let mut second = SecondStats::new();
    // When each frame inside the MFT went in (B-frames are off, so packets
    // come out in input order). The pool bounds it: no reallocation.
    let mut in_mft: VecDeque<Instant> = VecDeque::with_capacity(POOL_SIZE + 1);
    let mut keys = KeyframeClock::new(key_interval_hns);
    let mut force_from: Option<i64> = None;
    let mut queue: VecDeque<Sendable<IMFSample>> = VecDeque::with_capacity(POOL_SIZE);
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
            EncMsg::Event(EncoderEvent::HaveOutput) => match timed(&mut stats.output_time, || {
                encoder.output()
            }) {
                Ok(Some(sample)) => {
                    if let Some(t) = in_mft.pop_front() {
                        second.on_output(t.elapsed());
                    }
                    let packet = mft::with_sample_bytes(&sample, |bytes, meta| {
                        let mut data = recycle.try_recv().unwrap_or_default();
                        data.clear();
                        let key = bitstream::annexb_to_mp4(codec, bytes, &mut data, &mut params)
                            || meta.clean_point;
                        (data, key, meta.time_hns)
                    });
                    match packet {
                        Ok((data, key, time)) => {
                            if !config_sent && params.decoder_config(codec).is_none() {
                                let mut unused = Vec::new();
                                let header = encoder.sequence_header();
                                bitstream::annexb_to_mp4(codec, &header, &mut unused, &mut params);
                            }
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
            EncMsg::ForceKey(at) => force_from = Some(force_from.map_or(at, |f| f.min(at))),
            EncMsg::Finish(end) => finishing = Some(end),
        }
        while credits > 0 {
            let Some(s) = queue.pop_front() else { break };
            credits -= 1;
            // SAFETY: valid sample, stamped by `submit`.
            let time = unsafe { s.0.GetSampleTime() }.unwrap_or(0);
            let due = keys.on_input(time);
            let requested = force_from.is_some_and(|f| time >= f);
            if requested {
                force_from = None;
            }
            if (due || requested) && encoder.force_keyframe() {
                stats.forced_keyframes += 1;
            }
            let t0 = Instant::now();
            let r = encoder.input(&s.0);
            let took = t0.elapsed();
            stats.input_time.0 += took;
            stats.input_time.1 = stats.input_time.1.max(took);
            second.input_max = second.input_max.max(took);
            match r {
                Ok(()) => {
                    stats.frames_in += 1;
                    second.frames_in += 1;
                    if in_mft.len() < in_mft.capacity() {
                        in_mft.push_back(t0);
                    }
                }
                Err(e) => note_error(&mut stats, &e),
            }
        }
        second.maybe_log(drops, queue.len(), in_mft.len());
        if finishing.is_some() && queue.is_empty() && !draining {
            draining = true;
            if let Err(e) = encoder.drain() {
                note_error(&mut stats, &e);
                break;
            }
        }
    }
    encoder.shutdown();
    let _ = writer.send(WriterMsg::Finish(finishing.flatten()));
    stats
}

pub(crate) fn get_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    // SAFETY: buffer and length out-pointer live for the call.
    unsafe { attrs.GetString(key, &mut buf, Some(&mut len)) }.ok()?;
    let len = (len as usize).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}
