//! Hardware video encoding via the Media Foundation Sink Writer into
//! fragmented MP4. Frames arrive as D3D11 textures from MF's own sample pool
//! (written by the video processor), so nothing leaves the GPU.
//!
//! Threads: the capture thread allocates/fills/submits samples; a dedicated
//! writer thread calls `WriteSample`/`Finalize` so the capture thread never
//! blocks on encoding or disk I/O.

pub mod settings;
pub mod timing;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;

use tracing::{info, warn};
use windows::core::{Interface, GUID, PCWSTR, VARIANT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;

pub use settings::{Codec, VideoSettings};
pub use timing::Timeline;

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("{context} failed: {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error(
        "Media Foundation picked a software encoder ({0}). Refusing: on this CPU it \
         would cost far more than the performance budget. Check the Intel graphics driver."
    )]
    SoftwareEncoder(String),
    #[error("could not identify the {0} encoder Media Foundation loaded")]
    EncoderUnknown(&'static str),
    #[error("writer thread: {0}")]
    Thread(String),
}

trait Ctx<T> {
    fn ctx(self, context: &'static str) -> Result<T, EncodeError>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, context: &'static str) -> Result<T, EncodeError> {
        self.map_err(|source| EncodeError::Windows { context, source })
    }
}

/// Moves an MF/COM object to another thread.
struct Sendable<T>(T);
// SAFETY: only used for Media Foundation objects (sink writer, samples), which
// are free-threaded; every thread touching them joins the MTA first.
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

/// What Media Foundation actually loaded and which settings it accepted.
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
pub struct WriterStats {
    pub video_written: u64,
    pub stream_ticks: u64,
    pub write_errors: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SubmitStats {
    pub submitted: u64,
    /// Encoder pool exhausted: the encoder is behind. Frame dropped.
    pub pool_empty: u64,
    /// Writer queue full: frame dropped.
    pub queue_full: u64,
}

enum Msg {
    Sample {
        stream: u32,
        sample: Sendable<IMFSample>,
    },
    Tick {
        stream: u32,
        hns: i64,
    },
    Finish,
}

/// Queue between capture and writer threads. Bounded: the sample pool limits
/// in-flight frames anyway.
const QUEUE: usize = 16;
/// Encoder sample pool: enough for the encoder's lookahead plus the queue.
const POOL_INITIAL: u32 = 4;
const POOL_MAX: u32 = 10;
/// Send a stream tick when no video arrived for this long (static desktop),
/// so the muxer doesn't wait on the video stream.
const IDLE_TICK_HNS: i64 = 10_000_000;

pub struct EncoderSession {
    path: PathBuf,
    info: EncoderInfo,
    settings: VideoSettings,
    video_stream: u32,
    allocator: IMFVideoSampleAllocatorEx,
    _manager: IMFDXGIDeviceManager,
    tx: SyncSender<Msg>,
    thread: Option<JoinHandle<Result<WriterStats, EncodeError>>>,
    timeline: Timeline,
    last_activity_hns: i64,
    pub stats: SubmitStats,
}

impl EncoderSession {
    /// Builds the sink writer on `device`, configures the hardware encoder
    /// and starts the writer thread. `origin_qpc` is time zero of the file.
    pub fn start(
        device: &ID3D11Device,
        path: &Path,
        settings: VideoSettings,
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

        // --- sink writer ----------------------------------------------------
        let attrs = create_attributes(8)?;
        // SAFETY: valid attribute store; GUID pointers are to constants.
        unsafe {
            attrs
                .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
                .ctx("set MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS")?;
            attrs
                .SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)
                .ctx("set MF_SINK_WRITER_D3D_MANAGER")?;
            attrs
                .SetGUID(
                    &MF_TRANSCODE_CONTAINERTYPE,
                    &MFTranscodeContainerType_FMPEG4,
                )
                .ctx("set fragmented MP4 container")?;
            // We bound in-flight frames ourselves (pool + queue); never block.
            attrs
                .SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
                .ctx("set MF_SINK_WRITER_DISABLE_THROTTLING")?;
            attrs
                .SetUINT32(&MF_LOW_LATENCY, 1)
                .ctx("set MF_LOW_LATENCY")?;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide_nul();
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        let writer = unsafe { MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, &attrs) }
            .ctx("MFCreateSinkWriterFromURL")?;

        // --- media types ----------------------------------------------------
        let subtype = match settings.codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        };
        let out_type = video_type(&settings, &subtype)?;
        // SAFETY: valid media type.
        unsafe {
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, settings.fallback_bitrate())
                .ctx("set MF_MT_AVG_BITRATE")?;
            let profile = match settings.codec {
                Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                .ctx("set MF_MT_MPEG2_PROFILE")?;
        }
        // SAFETY: valid writer and media type.
        let video_stream =
            unsafe { writer.AddStream(&out_type) }.ctx("IMFSinkWriter::AddStream")?;
        let in_type = video_type(&settings, &MFVideoFormat_NV12)?;
        // SAFETY: valid writer, stream index and media type.
        unsafe { writer.SetInputMediaType(video_stream, &in_type, None) }
            .ctx("IMFSinkWriter::SetInputMediaType (NV12)")?;

        // --- encoder settings + identity -----------------------------------
        let mut info = configure_encoder(&writer, video_stream, &settings);
        identify_encoder(&writer, video_stream, &mut info, settings.codec)?;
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
        if !info.hardware {
            return Err(EncodeError::SoftwareEncoder(info.name));
        }

        // SAFETY: valid writer with all streams configured.
        unsafe { writer.BeginWriting() }.ctx("IMFSinkWriter::BeginWriting")?;

        // --- sample pool ----------------------------------------------------
        let mut raw = std::ptr::null_mut();
        // SAFETY: valid IID and out-pointer; on success raw is an owned
        // IMFVideoSampleAllocatorEx reference.
        let allocator = unsafe {
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)
                .ctx("MFCreateVideoSampleAllocatorEx")?;
            IMFVideoSampleAllocatorEx::from_raw(raw)
        };
        let pool_attrs = create_attributes(2)?;
        // SAFETY: valid objects; constants as keys.
        unsafe {
            pool_attrs
                .SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)
                .ctx("set MF_SA_D3D11_BINDFLAGS")?;
            allocator
                .SetDirectXManager(&manager)
                .ctx("allocator SetDirectXManager")?;
            allocator
                .InitializeSampleAllocatorEx(POOL_INITIAL, POOL_MAX, &pool_attrs, &in_type)
                .ctx("InitializeSampleAllocatorEx")?;
        }

        // --- writer thread --------------------------------------------------
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let writer = Sendable(writer);
        let thread = std::thread::Builder::new()
            .name("mf-writer".into())
            .spawn(move || writer_loop(writer, rx))
            .map_err(|e| EncodeError::Thread(e.to_string()))?;

        info!(path = %path.display(), "recording started");
        Ok(Self {
            path: path.to_path_buf(),
            info,
            settings,
            video_stream,
            allocator,
            _manager: manager,
            tx,
            thread: Some(thread),
            timeline: Timeline::new(origin_qpc, qpc_freq),
            last_activity_hns: 0,
            stats: SubmitStats::default(),
        })
    }

    pub fn info(&self) -> &EncoderInfo {
        &self.info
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
            // Pool buffers start with a current length of 0; the sink writer
            // rejects such samples with E_INVALIDARG. The texture is always full.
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

    /// Stamps the frame with its present time and queues it for the writer.
    #[inline]
    pub fn submit(&mut self, frame: VideoFrame, present_qpc: i64, paused_ticks: i64) {
        let hns = self.timeline.to_hns(present_qpc, paused_ticks);
        // SAFETY: valid sample.
        let stamped = unsafe {
            frame.sample.SetSampleTime(hns).is_ok()
                && frame
                    .sample
                    .SetSampleDuration(self.settings.frame_duration_hns())
                    .is_ok()
        };
        if !stamped {
            return;
        }
        let msg = Msg::Sample {
            stream: self.video_stream,
            sample: Sendable(frame.sample),
        };
        match self.tx.try_send(msg) {
            Ok(()) => {
                self.stats.submitted += 1;
                self.last_activity_hns = hns;
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.stats.queue_full += 1;
            }
        }
    }

    /// Call when capture is idle (no desktop change). Sends at most one
    /// stream tick per second so the muxer knows the gap is intentional.
    pub fn idle(&mut self, now_qpc: i64, paused_ticks: i64) {
        let Some(last) = self.timeline.last_hns() else {
            return;
        };
        let mut probe = self.timeline;
        let now = probe.to_hns(now_qpc, paused_ticks);
        if now - self.last_activity_hns >= IDLE_TICK_HNS && now > last {
            let msg = Msg::Tick {
                stream: self.video_stream,
                hns: now,
            };
            if self.tx.try_send(msg).is_ok() {
                self.last_activity_hns = now;
            }
        }
    }

    /// Flushes and finalises the file. Blocks until the writer is done.
    pub fn finish(&mut self) -> Result<WriterStats, EncodeError> {
        let Some(thread) = self.thread.take() else {
            return Ok(WriterStats::default());
        };
        let _ = self.tx.send(Msg::Finish);
        let stats = thread
            .join()
            .map_err(|_| EncodeError::Thread("panicked".into()))??;
        info!(
            path = %self.path.display(),
            frames = stats.video_written,
            stream_ticks = stats.stream_ticks,
            write_errors = stats.write_errors,
            pool_empty_drops = self.stats.pool_empty,
            queue_full_drops = self.stats.queue_full,
            "recording finalised"
        );
        Ok(stats)
    }
}

impl Drop for EncoderSession {
    fn drop(&mut self) {
        if self.thread.is_some() {
            if let Err(e) = self.finish() {
                warn!(error = %e, "finalising recording failed");
            }
        }
    }
}

fn writer_loop(
    writer: Sendable<IMFSinkWriter>,
    rx: Receiver<Msg>,
) -> Result<WriterStats, EncodeError> {
    com_init_mta();
    let writer = writer.0;
    let mut stats = WriterStats::default();
    // Ends on Finish or when the session is dropped (channel closed).
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Sample { stream, sample } => {
                // SAFETY: valid writer, stream index and sample.
                match unsafe { writer.WriteSample(stream, &sample.0) } {
                    Ok(()) => stats.video_written += 1,
                    Err(e) => {
                        stats.write_errors += 1;
                        if stats.write_errors == 1 {
                            warn!(error = %e, "WriteSample failed (further failures only counted)");
                        }
                    }
                }
            }
            Msg::Tick { stream, hns } => {
                // SAFETY: valid writer and stream.
                if unsafe { writer.SendStreamTick(stream, hns) }.is_ok() {
                    stats.stream_ticks += 1;
                }
            }
            Msg::Finish => break,
        }
    }
    // SAFETY: valid writer; no more samples follow.
    unsafe { writer.Finalize() }.ctx("IMFSinkWriter::Finalize")?;
    Ok(stats)
}

fn create_attributes(size: u32) -> Result<IMFAttributes, EncodeError> {
    let mut attrs = None;
    // SAFETY: valid out-pointer.
    unsafe { MFCreateAttributes(&mut attrs, size) }.ctx("MFCreateAttributes")?;
    attrs.ok_or(EncodeError::EncoderUnknown("attribute store"))
}

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Video media type shared by encoder input (NV12) and output (H.264/HEVC):
/// size, nominal rate, square pixels, progressive, BT.709 limited range.
fn video_type(s: &VideoSettings, subtype: &GUID) -> Result<IMFMediaType, EncodeError> {
    // SAFETY: plain attribute setters on a fresh media type.
    unsafe {
        let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .ctx("set MF_MT_MAJOR_TYPE")?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)
            .ctx("set MF_MT_SUBTYPE")?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))
            .ctx("set MF_MT_FRAME_SIZE")?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))
            .ctx("set MF_MT_FRAME_RATE")?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
            .ctx("set MF_MT_PIXEL_ASPECT_RATIO")?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .ctx("set MF_MT_INTERLACE_MODE")?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)
            .ctx("set MF_MT_VIDEO_PRIMARIES")?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)
            .ctx("set MF_MT_TRANSFER_FUNCTION")?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)
            .ctx("set MF_MT_YUV_MATRIX")?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
            .ctx("set MF_MT_VIDEO_NOMINAL_RANGE")?;
        Ok(t)
    }
}

/// Applies the CLAUDE.md encoder settings through ICodecAPI, checking support
/// first and recording what the MFT accepted. Never fails: unsupported
/// settings are logged and skipped.
fn configure_encoder(writer: &IMFSinkWriter, stream: u32, s: &VideoSettings) -> EncoderInfo {
    let mut info = EncoderInfo {
        rate_control: "encoder default",
        ..Default::default()
    };
    let mut raw = std::ptr::null_mut();
    // SAFETY: GUID_NULL asks the sink writer for the encoder itself; on
    // success `raw` is an owned ICodecAPI reference.
    let api = unsafe {
        match writer.GetServiceForStream(stream, &GUID::zeroed(), &ICodecAPI::IID, &mut raw) {
            Ok(()) => ICodecAPI::from_raw(raw),
            Err(e) => {
                warn!(error = %e, "encoder exposes no ICodecAPI; using its defaults");
                return info;
            }
        }
    };
    let mut set = |key: &GUID, value: VARIANT, name: &'static str| -> bool {
        // SAFETY: valid ICodecAPI; key and value live for the call.
        let ok = unsafe { api.IsSupported(key).is_ok() && api.SetValue(key, &value).is_ok() };
        if ok {
            info.applied.push(name);
        } else {
            info.rejected.push(name);
        }
        ok
    };

    let quality_mode = set(
        &CODECAPI_AVEncCommonRateControlMode,
        VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32),
        "rate control: quality",
    ) && set(
        &CODECAPI_AVEncCommonQuality,
        VARIANT::from(s.quality.clamp(1, 100)),
        "quality level",
    );
    let rate_control = if quality_mode {
        "quality"
    } else if set(
        &CODECAPI_AVEncCommonRateControlMode,
        VARIANT::from(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32),
        "rate control: VBR fallback",
    ) && set(
        &CODECAPI_AVEncCommonMeanBitRate,
        VARIANT::from(s.fallback_bitrate()),
        "mean bitrate",
    ) {
        "VBR (quality mode unsupported)"
    } else {
        "encoder default"
    };
    // 0 = fastest.
    set(
        &CODECAPI_AVEncCommonQualityVsSpeed,
        VARIANT::from(0u32),
        "speed: fastest",
    );
    set(
        &CODECAPI_AVLowLatencyMode,
        VARIANT::from(true),
        "low latency",
    );
    set(
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        VARIANT::from(0u32),
        "B-frames: 0",
    );
    set(
        &CODECAPI_AVEncMPVGOPSize,
        VARIANT::from(s.gop_frames()),
        "GOP: 2 s",
    );
    info.rate_control = rate_control;
    info
}

/// Finds the encoder MFT the sink writer loaded and whether it is hardware.
fn identify_encoder(
    writer: &IMFSinkWriter,
    stream: u32,
    info: &mut EncoderInfo,
    codec: Codec,
) -> Result<(), EncodeError> {
    let ex: IMFSinkWriterEx = writer.cast().ctx("query IMFSinkWriterEx")?;
    for index in 0u32..8 {
        let mut category = GUID::zeroed();
        let mut transform = None;
        // SAFETY: valid writer; out-pointers live for the call. Fails past the last MFT.
        if unsafe { ex.GetTransformForStream(stream, index, Some(&mut category), &mut transform) }
            .is_err()
        {
            break;
        }
        if category != MFT_CATEGORY_VIDEO_ENCODER {
            continue;
        }
        let Some(transform) = transform else { continue };
        // SAFETY: valid transform.
        let attrs = unsafe { transform.GetAttributes() }.ctx("IMFTransform::GetAttributes")?;
        // Hardware MFTs must publish MFT_ENUM_HARDWARE_URL_Attribute.
        // SAFETY: valid attribute store; constant key.
        info.hardware = unsafe { attrs.GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute) }.is_ok();
        let name = get_string(&attrs, &MFT_FRIENDLY_NAME_Attribute)
            .or_else(|| get_string(&attrs, &MFT_ENUM_HARDWARE_URL_Attribute))
            .unwrap_or_else(|| "unnamed encoder MFT".into());
        info.name = match get_string(&attrs, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute) {
            Some(vendor) => format!("{name} ({vendor})"),
            None => name,
        };
        return Ok(());
    }
    Err(EncodeError::EncoderUnknown(codec.name()))
}

fn get_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    // SAFETY: buffer and length out-pointer live for the call.
    unsafe { attrs.GetString(key, &mut buf, Some(&mut len)) }.ok()?;
    let len = (len as usize).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

trait EncodeWideNul {
    fn encode_wide_nul(&self) -> Vec<u16>;
}

impl EncodeWideNul for std::ffi::OsStr {
    fn encode_wide_nul(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(std::iter::once(0)).collect()
    }
}
