//! Thin wrappers over the two encoder MFTs. Every Media Foundation `unsafe`
//! call for encoding lives here.
//!
//! - [`HwVideoEncoder`]: the GPU vendor's asynchronous hardware H.264/HEVC
//!   MFT (Intel Quick Sync, NVIDIA NVENC), fed D3D11 textures via the DXGI device
//!   manager, so frames never leave video memory.
//! - [`AacEncoder`]: Microsoft's synchronous AAC-LC encoder MFT.

use std::mem::ManuallyDrop;

use tracing::warn;
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

use crate::settings::{Codec, VideoSettings};
use crate::{get_string, AudioStreamConfig, Ctx, EncodeError, EncoderInfo};

/// Activates every MFT matching the query, in Media Foundation's preferred
/// order.
fn enum_mfts(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: MFT_REGISTER_TYPE_INFO,
    output: MFT_REGISTER_TYPE_INFO,
) -> Result<Vec<IMFActivate>, EncodeError> {
    let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid in/out pointers. On success `raw` is a CoTaskMemAlloc'd
    // array of `count` owned references; we take each one and free the array.
    unsafe {
        MFTEnumEx(
            category,
            flags,
            Some(&input),
            Some(&output),
            &mut raw,
            &mut count,
        )
        .ctx("MFTEnumEx")?;
        if raw.is_null() {
            return Ok(Vec::new());
        }
        let list = std::slice::from_raw_parts_mut(raw, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(raw as *const _));
        Ok(list)
    }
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

/// NV12 input type for the encoder's sample pool.
pub(crate) fn nv12_type(s: &VideoSettings) -> Result<IMFMediaType, EncodeError> {
    video_type(s, &MFVideoFormat_NV12)
}

/// What the event pump forwards to the encoder thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncoderEvent {
    NeedInput,
    HaveOutput,
    DrainComplete,
    Other,
}

/// The MFT's event queue, read on its own thread.
pub(crate) struct EventSource(IMFMediaEventGenerator);

// SAFETY: IMFMediaEventGenerator is free-threaded; the pump thread joins the MTA.
unsafe impl Send for EventSource {}

impl EventSource {
    /// Blocks until the next event. `None` once the MFT is shut down.
    pub fn next(&self) -> Option<EncoderEvent> {
        // SAFETY: valid generator; blocking wait (flags 0).
        let ev = unsafe { self.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }.ok()?;
        // SAFETY: valid event.
        let t = unsafe { ev.GetType() }.ok()?;
        let t = MF_EVENT_TYPE(t as i32);
        Some(if t == METransformNeedInput {
            EncoderEvent::NeedInput
        } else if t == METransformHaveOutput {
            EncoderEvent::HaveOutput
        } else if t == METransformDrainComplete {
            EncoderEvent::DrainComplete
        } else {
            EncoderEvent::Other
        })
    }
}

fn subtype_of(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

/// How Media Foundation names a GPU vendor, e.g. `VEN_10DE` for NVIDIA.
fn vendor_tag(vendor_id: u32) -> String {
    format!("VEN_{vendor_id:04X}")
}

fn vendor(a: &IMFActivate) -> Option<String> {
    get_string(a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)
}

/// Every hardware encoder MFT for `codec` taking NV12.
fn hardware_encoders(codec: Codec) -> Result<Vec<IMFActivate>, EncodeError> {
    enum_mfts(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
        MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        },
        MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype_of(codec),
        },
    )
}

/// Whether Windows lists a hardware `codec` encoder for this GPU vendor.
pub(crate) fn has_hardware_encoder(vendor_id: u32, codec: Codec) -> Result<bool, EncodeError> {
    let wanted = vendor_tag(vendor_id);
    Ok(hardware_encoders(codec)?
        .iter()
        .any(|a| vendor(a).is_some_and(|v| v.eq_ignore_ascii_case(&wanted))))
}

pub(crate) struct HwVideoEncoder {
    transform: IMFTransform,
    activate: IMFActivate,
    /// Our output sample when the MFT doesn't provide its own: made once and
    /// reused, instead of a fresh 1 MB buffer per frame.
    out_sample: Option<IMFSample>,
    codec_api: Option<ICodecAPI>,
    pub info: EncoderInfo,
}

// SAFETY: hardware MFTs are free-threaded (async MFT contract); every thread
// using one joins the MTA.
unsafe impl Send for HwVideoEncoder {}

impl HwVideoEncoder {
    /// Finds and configures the hardware encoder of the GPU the frames are on
    /// (`vendor_id`: Quick Sync on Intel, NVENC on NVIDIA). Another GPU's
    /// encoder can't read those textures; software is refused.
    pub fn create(
        manager: &IMFDXGIDeviceManager,
        vendor_id: u32,
        s: &VideoSettings,
    ) -> Result<(Self, EventSource), EncodeError> {
        let subtype = subtype_of(s.codec);
        let list = hardware_encoders(s.codec)?;
        let found: Vec<String> = list.iter().filter_map(vendor).collect();
        let wanted = vendor_tag(vendor_id);
        let activate = list
            .into_iter()
            .find(|a| vendor(a).is_some_and(|v| v.eq_ignore_ascii_case(&wanted)))
            .ok_or_else(|| {
                EncodeError::SoftwareEncoder(format!(
                    "no hardware {} encoder for GPU vendor {wanted}; Windows lists {found:?}",
                    s.codec.name()
                ))
            })?;
        let name = get_string(&activate, &MFT_FRIENDLY_NAME_Attribute)
            .or_else(|| get_string(&activate, &MFT_ENUM_HARDWARE_URL_Attribute))
            .unwrap_or_else(|| "unnamed encoder MFT".into());
        let hardware = get_string(&activate, &MFT_ENUM_HARDWARE_URL_Attribute).is_some();
        let mut info = EncoderInfo {
            name: match vendor(&activate) {
                Some(v) => format!("{name} ({v})"),
                None => name,
            },
            hardware,
            rate_control: "encoder default",
            ..Default::default()
        };
        if !hardware {
            return Err(EncodeError::SoftwareEncoder(info.name));
        }

        // SAFETY: valid activation object; returns an owned IMFTransform.
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.ctx("activate encoder MFT")?;
        // SAFETY: valid transform and attribute store; constant keys. The
        // manager pointer stays valid: the MFT AddRefs it.
        unsafe {
            let attrs = transform.GetAttributes().ctx("encoder GetAttributes")?;
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .ctx("unlock async MFT")?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, u32::from(s.low_latency));
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .ctx("give encoder the D3D11 device")?;
        }

        // Encoders take the output type first, then the input type.
        let out_type = video_type(s, &subtype)?;
        // SAFETY: valid media types and transform.
        unsafe {
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, s.fallback_bitrate())
                .ctx("set MF_MT_AVG_BITRATE")?;
            let profile = match s.codec {
                Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                .ctx("set MF_MT_MPEG2_PROFILE")?;
            transform
                .SetOutputType(0, &out_type, 0)
                .ctx("encoder SetOutputType")?;
            let in_type = nv12_type(s)?;
            transform
                .SetInputType(0, &in_type, 0)
                .ctx("encoder SetInputType (NV12)")?;
        }

        let codec_api = match transform.cast::<ICodecAPI>() {
            Ok(api) => {
                configure_codec(&api, s, &mut info);
                // SAFETY: valid ICodecAPI; constant key.
                if unsafe { api.IsSupported(&CODECAPI_AVEncVideoForceKeyFrame) }.is_ok() {
                    info.applied.push("timed keyframes");
                } else {
                    info.rejected.push("timed keyframes");
                }
                Some(api)
            }
            Err(e) => {
                warn!(error = %e, "encoder exposes no ICodecAPI; using its defaults");
                None
            }
        };

        // SAFETY: valid transform; output stream 0 exists.
        let stream = unsafe { transform.GetOutputStreamInfo(0) }.ctx("GetOutputStreamInfo")?;
        let provides_samples = stream.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        info.provides_samples = provides_samples;
        let out_sample = if provides_samples {
            None
        } else {
            Some(new_memory_sample(stream.cbSize.max(1 << 20))?)
        };
        let events: IMFMediaEventGenerator =
            transform.cast().ctx("encoder IMFMediaEventGenerator")?;
        // SAFETY: types are set; these messages start the stream.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("NOTIFY_BEGIN_STREAMING")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("NOTIFY_START_OF_STREAM")?;
        }
        Ok((
            Self {
                transform,
                activate,
                out_sample,
                codec_api,
                info,
            },
            EventSource(events),
        ))
    }

    /// Only call after a NeedInput event.
    pub fn input(&self, sample: &IMFSample) -> Result<(), EncodeError> {
        // SAFETY: valid transform and sample (the MFT AddRefs it).
        unsafe { self.transform.ProcessInput(0, sample, 0) }.ctx("encoder ProcessInput")
    }

    /// Makes the next input frame a keyframe. `false` if the MFT refused.
    pub fn force_keyframe(&self) -> bool {
        let Some(api) = &self.codec_api else {
            return false;
        };
        // SAFETY: valid ICodecAPI; the VARIANT lives for the call.
        unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) }.is_ok()
    }

    /// Call once per HaveOutput event. `None` when the encoder renegotiated
    /// its output type instead of producing a sample.
    pub fn output(&self) -> Result<Option<IMFSample>, EncodeError> {
        let provided = match &self.out_sample {
            Some(s) => {
                // The previous packet was copied out already. Clear what the
                // MFT set last time: it may only set CleanPoint on keyframes.
                // SAFETY: valid sample with one buffer; no one else uses it.
                unsafe {
                    let _ = s.DeleteAllItems();
                    if let Ok(b) = s.GetBufferByIndex(0) {
                        let _ = b.SetCurrentLength(0);
                    }
                }
                Some(s.clone())
            }
            None => None,
        };
        let mut buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(provided),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: one output buffer for stream 0. Afterwards we take
        // ownership of whatever sample/events it holds, exactly once.
        let result = unsafe { self.transform.ProcessOutput(0, &mut buf, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut buf[0].pSample) };
        drop(unsafe { ManuallyDrop::take(&mut buf[0].pEvents) });
        match result {
            Ok(()) => Ok(sample),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // SAFETY: valid transform; adopt the type it proposes.
                unsafe {
                    let t = self
                        .transform
                        .GetOutputAvailableType(0, 0)
                        .ctx("GetOutputAvailableType")?;
                    self.transform
                        .SetOutputType(0, &t, 0)
                        .ctx("SetOutputType after stream change")?;
                }
                Ok(None)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(EncodeError::Windows {
                context: "encoder ProcessOutput",
                source: e,
            }),
        }
    }

    /// The parameter sets (Annex B) from the output type, for an encoder that
    /// doesn't repeat them in the stream. Empty if it has none.
    pub fn sequence_header(&self) -> Vec<u8> {
        // SAFETY: valid transform and type; the buffer has the size the type
        // reports for the blob.
        unsafe {
            let Ok(t) = self.transform.GetOutputCurrentType(0) else {
                return Vec::new();
            };
            let Ok(len) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
                return Vec::new();
            };
            let mut buf = vec![0u8; len as usize];
            match t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) {
                Ok(()) => buf,
                Err(_) => Vec::new(),
            }
        }
    }

    /// Asks for all pending output; ends with a DrainComplete event.
    pub fn drain(&self) -> Result<(), EncodeError> {
        // SAFETY: valid transform.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.ctx("COMMAND_DRAIN")
    }

    /// Stops the MFT and unblocks the event pump.
    pub fn shutdown(&self) {
        // SAFETY: valid objects; errors only mean it was already stopped.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

fn new_memory_sample(size: u32) -> Result<IMFSample, EncodeError> {
    // SAFETY: fresh objects.
    unsafe {
        let buffer = MFCreateMemoryBuffer(size).ctx("MFCreateMemoryBuffer")?;
        let sample = MFCreateSample().ctx("MFCreateSample")?;
        sample.AddBuffer(&buffer).ctx("AddBuffer")?;
        Ok(sample)
    }
}

/// Encoded bytes and metadata of one output sample.
pub(crate) struct OutputData {
    pub time_hns: i64,
    pub clean_point: bool,
}

/// Calls `f` with the sample's bytes (contiguous) and metadata.
pub(crate) fn with_sample_bytes<R>(
    sample: &IMFSample,
    f: impl FnOnce(&[u8], OutputData) -> R,
) -> Result<R, EncodeError> {
    // SAFETY: valid sample; the buffer is locked for the duration of `f` and
    // the slice does not escape it.
    unsafe {
        let time_hns = sample.GetSampleTime().unwrap_or(0);
        let clean_point = sample
            .GetUINT32(&MFSampleExtension_CleanPoint)
            .is_ok_and(|v| v != 0);
        let buffer = sample
            .ConvertToContiguousBuffer()
            .ctx("ConvertToContiguousBuffer")?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer
            .Lock(&mut ptr, None, Some(&mut len))
            .ctx("Lock output")?;
        let bytes = std::slice::from_raw_parts(ptr, len as usize);
        let r = f(
            bytes,
            OutputData {
                time_hns,
                clean_point,
            },
        );
        let _ = buffer.Unlock();
        Ok(r)
    }
}

/// Stamps an input sample.
pub(crate) fn set_sample_time(sample: &IMFSample, time: i64, duration: i64) -> bool {
    // SAFETY: valid sample.
    unsafe { sample.SetSampleTime(time).is_ok() && sample.SetSampleDuration(duration).is_ok() }
}

/// Applies the CLAUDE.md encoder settings through ICodecAPI, checking support
/// first and recording what the MFT accepted. Unsupported settings are
/// logged and skipped.
fn configure_codec(api: &ICodecAPI, s: &VideoSettings, info: &mut EncoderInfo) {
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
    set(
        &CODECAPI_AVEncCommonQualityVsSpeed,
        VARIANT::from(0u32), // 0 = fastest
        "speed: fastest",
    );
    set(
        &CODECAPI_AVLowLatencyMode,
        VARIANT::from(s.low_latency),
        if s.low_latency {
            "low latency: on"
        } else {
            "low latency: off"
        },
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
}

// --- AAC -------------------------------------------------------------------

pub(crate) struct AacEncoder {
    transform: IMFTransform,
    in_sample: IMFSample,
    in_buffer: IMFMediaBuffer,
    in_capacity: u32,
    out_sample: IMFSample,
    out_buffer: IMFMediaBuffer,
}

// SAFETY: used by one thread at a time (moved to the audio thread, which
// joins the MTA); Microsoft's AAC encoder MFT is free-threaded.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    pub fn create(a: &AudioStreamConfig) -> Result<Self, EncodeError> {
        let list = enum_mfts(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
            MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_PCM,
            },
            MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            },
        )?;
        let activate = list
            .into_iter()
            .next()
            .ok_or(EncodeError::EncoderUnknown("AAC"))?;
        let ch = u32::from(a.channels);
        // SAFETY: valid activation object and fresh media types; the AAC
        // encoder takes its input type first.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().ctx("activate AAC encoder")?;
            let inp = MFCreateMediaType().ctx("MFCreateMediaType")?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .ctx("pcm major")?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .ctx("pcm subtype")?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .ctx("pcm bits")?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, a.sample_rate)
                .ctx("pcm rate")?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch)
                .ctx("pcm channels")?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, ch * 2)
                .ctx("pcm align")?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, a.sample_rate * ch * 2)
                .ctx("pcm byte rate")?;
            transform.SetInputType(0, &inp, 0).ctx("AAC SetInputType")?;

            let out = MFCreateMediaType().ctx("MFCreateMediaType")?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .ctx("aac major")?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .ctx("aac subtype")?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .ctx("aac bits")?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, a.sample_rate)
                .ctx("aac rate")?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch)
                .ctx("aac channels")?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, a.aac_bytes_per_sec())
                .ctx("aac bitrate")?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .ctx("aac raw payload")?;
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                .ctx("aac profile")?;
            transform
                .SetOutputType(0, &out, 0)
                .ctx("AAC SetOutputType")?;

            let info = transform
                .GetOutputStreamInfo(0)
                .ctx("AAC GetOutputStreamInfo")?;
            let out_sample = new_memory_sample(info.cbSize.max(4096))?;
            let out_buffer = out_sample.GetBufferByIndex(0).ctx("AAC out buffer")?;
            let in_capacity = a.sample_rate * ch * 2 / 5; // 200 ms
            let in_sample = new_memory_sample(in_capacity)?;
            let in_buffer = in_sample.GetBufferByIndex(0).ctx("AAC in buffer")?;
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(Self {
                transform,
                in_sample,
                in_buffer,
                in_capacity,
                out_sample,
                out_buffer,
            })
        }
    }

    /// Encodes interleaved PCM starting at `time_hns` (duration `duration_hns`);
    /// calls `on_frame` for each raw AAC frame (1024 samples per channel)
    /// that becomes available.
    pub fn encode(
        &mut self,
        pcm: &[i16],
        time_hns: i64,
        duration_hns: i64,
        mut on_frame: impl FnMut(&[u8]),
    ) -> Result<(), EncodeError> {
        let bytes = std::mem::size_of_val(pcm) as u32;
        if bytes > self.in_capacity {
            self.in_sample = new_memory_sample(bytes)?;
            // SAFETY: fresh sample with one buffer.
            self.in_buffer = unsafe { self.in_sample.GetBufferByIndex(0) }.ctx("AAC in buffer")?;
            self.in_capacity = bytes;
        }
        // SAFETY: the buffer holds at least `bytes`; locked while copying.
        // The encoder copies input during ProcessInput and all output is
        // drained below, so the reused sample is free again afterwards.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            self.in_buffer.Lock(&mut ptr, None, None).ctx("Lock PCM")?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, bytes as usize);
            let _ = self.in_buffer.Unlock();
            self.in_buffer.SetCurrentLength(bytes).ctx("PCM length")?;
            let _ = self.in_sample.SetSampleTime(time_hns);
            let _ = self.in_sample.SetSampleDuration(duration_hns);
            if let Err(e) = self.transform.ProcessInput(0, &self.in_sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(EncodeError::Windows {
                        context: "AAC ProcessInput",
                        source: e,
                    });
                }
                // Output pending from before: collect it, then retry once.
                self.drain_output(&mut on_frame)?;
                self.transform
                    .ProcessInput(0, &self.in_sample, 0)
                    .ctx("AAC ProcessInput")?;
            }
        }
        self.drain_output(&mut on_frame)
    }

    fn drain_output(&mut self, on_frame: &mut impl FnMut(&[u8])) -> Result<(), EncodeError> {
        loop {
            // SAFETY: the output buffer is ours; reset before each call.
            unsafe { self.out_buffer.SetCurrentLength(0) }.ctx("reset AAC out")?;
            let mut buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(self.out_sample.clone())),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: one output buffer; we release our extra sample
            // reference and any events exactly once afterwards.
            let r = unsafe { self.transform.ProcessOutput(0, &mut buf, &mut status) };
            unsafe {
                drop(ManuallyDrop::take(&mut buf[0].pSample));
                drop(ManuallyDrop::take(&mut buf[0].pEvents));
            }
            match r {
                Ok(()) => {
                    // SAFETY: locked for the duration of the callback only.
                    unsafe {
                        let mut ptr = std::ptr::null_mut();
                        let mut len = 0u32;
                        self.out_buffer
                            .Lock(&mut ptr, None, Some(&mut len))
                            .ctx("Lock AAC")?;
                        if len > 0 {
                            on_frame(std::slice::from_raw_parts(ptr, len as usize));
                        }
                        let _ = self.out_buffer.Unlock();
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => {
                    return Err(EncodeError::Windows {
                        context: "AAC ProcessOutput",
                        source: e,
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_tags_match_media_foundation() {
        assert_eq!(vendor_tag(0x8086), "VEN_8086");
        assert_eq!(vendor_tag(0x10DE), "VEN_10DE");
    }
    use mux::mp4::{Mp4Writer, TrackKind, TrackSpec};
    use windows::core::HSTRING;

    /// Encodes a click at exactly 0.5 s, muxes it, decodes it with Media
    /// Foundation and reports where the click comes out: the AAC encoder's
    /// delay (priming) as seen by a player.
    #[test]
    fn aac_round_trip_delay() {
        let _mf = crate::MfRuntime::start().unwrap();
        let cfg = AudioStreamConfig {
            sample_rate: 48_000,
            channels: 2,
        };
        let mut enc = AacEncoder::create(&cfg).unwrap();
        let path = std::env::temp_dir().join("khraycorder-aac-delay.mp4");
        let file = std::fs::File::create(&path).unwrap();
        let spec = TrackSpec {
            kind: TrackKind::Audio {
                sample_rate: 48_000,
                channels: 2,
                asc: crate::bitstream::aac_audio_specific_config(48_000, 2).to_vec(),
                bitrate: 192_000,
            },
            timescale: 48_000,
            default_duration: 1024,
        };
        // The muxer needs a video track first in our files; an audio-only
        // file is fine for this test.
        let mut mux = Mp4Writer::new(std::io::BufWriter::new(file), vec![spec]).unwrap();
        let mut pts = 0i64;
        for chunk in 0..50 {
            // 40 ms chunks; a 1 ms full-scale burst at sample 24000.
            let mut pcm = vec![0i16; 1920 * 2];
            for i in 0..1920usize {
                let n = chunk * 1920 + i;
                if (24_000..24_048).contains(&n) {
                    pcm[i * 2] = if n % 2 == 0 { 20_000 } else { -20_000 };
                    pcm[i * 2 + 1] = pcm[i * 2];
                }
            }
            let t = chunk as i64 * 400_000;
            enc.encode(&pcm, t, 400_000, |f| {
                mux.push(0, pts, f, true).unwrap();
                pts += 1024;
            })
            .unwrap();
        }
        mux.finish(&[None]).unwrap();

        // SAFETY: test-only MF decoding of the file we just wrote.
        let first_loud = unsafe {
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
            let pcm = MFCreateMediaType().unwrap();
            pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
            pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            r.SetCurrentMediaType(0, None, &pcm).unwrap();
            let mut decoded: Vec<i16> = Vec::new();
            let mut first_ts = None;
            loop {
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut s = None;
                r.ReadSample(0, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
                    .unwrap();
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
                let Some(s) = s else { continue };
                first_ts.get_or_insert(ts);
                let b = s.ConvertToContiguousBuffer().unwrap();
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                b.Lock(&mut p, None, Some(&mut len)).unwrap();
                decoded.extend_from_slice(std::slice::from_raw_parts(
                    p as *const i16,
                    len as usize / 2,
                ));
                b.Unlock().unwrap();
            }
            let idx = decoded
                .iter()
                .position(|&v| v.unsigned_abs() > 5000)
                .unwrap()
                / 2;
            first_ts.unwrap_or(0) / 10 + (idx as i64 * 1_000_000 / 48_000) // microseconds
        };
        let delay_us = first_loud - 500_000;
        println!(
            "AAC round-trip delay: {delay_us} us ({} samples)",
            delay_us * 48 / 1000
        );
        let _ = std::fs::remove_file(&path);
        assert!((-5_000..100_000).contains(&delay_us), "delay {delay_us} us");
    }
}
