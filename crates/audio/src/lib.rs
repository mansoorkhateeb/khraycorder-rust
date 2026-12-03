//! WASAPI capture: system audio (loopback of the default render device) and
//! the default microphone, delivered as 16-bit interleaved PCM with QPC
//! timestamps. Every `unsafe` call in this crate is in this file.

pub mod align;

use tracing::{info, warn};
use windows::core::GUID;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};

pub use align::{Aligner, Fix};

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("{context} failed: {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("unsupported device format: {0}")]
    Format(String),
}

trait Ctx<T> {
    fn ctx(self, context: &'static str) -> Result<T, AudioError>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, context: &'static str) -> Result<T, AudioError> {
        self.map_err(|source| AudioError::Windows { context, source })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// What the default playback device plays.
    System,
    /// The default recording device.
    Microphone,
}

impl SourceKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system audio",
            Self::Microphone => "microphone",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleKind {
    I16,
    F32,
}

/// Format delivered to the caller: always 16-bit interleaved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// One drained WASAPI packet, already converted.
pub struct Packet<'a> {
    /// Capture time of the first frame, QPC-based 100 ns units.
    pub qpc_hns: i64,
    pub frames: u32,
    pub discontinuity: bool,
    /// `frames * channels` samples.
    pub samples: &'a [i16],
}

pub struct AudioSource {
    kind: SourceKind,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    device_channels: u16,
    sample: SampleKind,
    format: PcmFormat,
    scratch: Vec<i16>,
}

// SAFETY: WASAPI interfaces are free-threaded; the source is used by one
// thread at a time (opened on the main thread, then moved to the audio thread).
unsafe impl Send for AudioSource {}

const BUFFER_HNS: i64 = 2_000_000; // 200 ms device buffer

impl AudioSource {
    /// Opens the default device for `kind`. Prefers asking Windows to convert
    /// to 48 kHz 16-bit (stereo for system audio, mono for the mic); falls
    /// back to the device mix format converted here.
    pub fn open(kind: SourceKind) -> Result<Self, AudioError> {
        let want_channels: u16 = match kind {
            SourceKind::System => 2,
            SourceKind::Microphone => 1,
        };
        let base_flags = match kind {
            SourceKind::System => AUDCLNT_STREAMFLAGS_LOOPBACK,
            SourceKind::Microphone => 0,
        };

        // Attempt 1: Windows converts to exactly what the AAC encoder takes.
        let client = activate(kind)?;
        let wanted = pcm16(48_000, want_channels);
        let flags = base_flags
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // SAFETY: valid client; format lives for the call.
        let converted = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_HNS,
                0,
                &wanted,
                None,
            )
        };
        let (client, device_channels, sample, rate) = match converted {
            Ok(()) => (client, want_channels, SampleKind::I16, 48_000),
            Err(e) => {
                warn!(source = kind.name(), error = %e, "device refused 48 kHz/16-bit conversion; using its mix format");
                // Attempt 2: the device mix format (always works in shared mode).
                let client = activate(kind)?;
                // SAFETY: valid client; the returned format is CoTaskMemAlloc'd
                // and freed below after copying the fields we need.
                let (rate, channels, bits, tag) = unsafe {
                    let mix = client.GetMixFormat().ctx("GetMixFormat")?;
                    let f = *mix;
                    let r = client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        base_flags,
                        BUFFER_HNS,
                        0,
                        mix,
                        None,
                    );
                    CoTaskMemFree(Some(mix as *const _));
                    r.ctx("IAudioClient::Initialize (mix format)")?;
                    (
                        f.nSamplesPerSec,
                        f.nChannels,
                        f.wBitsPerSample,
                        f.wFormatTag,
                    )
                };
                // Shared-mode mix formats are float32 (tag 3 or EXTENSIBLE) or PCM16.
                let sample = match bits {
                    32 if tag == 3 || tag == 0xFFFE => SampleKind::F32,
                    16 => SampleKind::I16,
                    _ => return Err(AudioError::Format(format!("{bits}-bit, tag {tag:#x}"))),
                };
                if rate != 48_000 && rate != 44_100 {
                    return Err(AudioError::Format(format!(
                        "{rate} Hz (AAC needs 44.1 or 48 kHz)"
                    )));
                }
                (client, channels, sample, rate)
            }
        };
        let out_channels = device_channels.min(want_channels).max(1);

        // SAFETY: initialised client.
        let capture: IAudioCaptureClient =
            unsafe { client.GetService() }.ctx("GetService(IAudioCaptureClient)")?;
        info!(
            source = kind.name(),
            rate,
            device_channels,
            channels = out_channels,
            windows_converts = sample == SampleKind::I16 && device_channels == want_channels,
            "audio source opened"
        );
        Ok(Self {
            kind,
            client,
            capture,
            device_channels,
            sample,
            format: PcmFormat {
                sample_rate: rate,
                channels: out_channels,
            },
            // 200 ms worth; grows only if a device hands over a bigger packet.
            scratch: Vec::with_capacity(rate as usize / 5 * usize::from(out_channels)),
        })
    }

    pub fn kind(&self) -> SourceKind {
        self.kind
    }

    pub fn format(&self) -> PcmFormat {
        self.format
    }

    pub fn start(&self) -> Result<(), AudioError> {
        // SAFETY: initialised client.
        unsafe { self.client.Start() }.ctx("IAudioClient::Start")
    }

    /// Drains every available packet, converting each to 16-bit with the
    /// output channel count, and hands it to `f`.
    pub fn drain(&mut self, mut f: impl FnMut(Packet<'_>)) -> Result<(), AudioError> {
        loop {
            // SAFETY: started client.
            let next = unsafe { self.capture.GetNextPacketSize() }.ctx("GetNextPacketSize")?;
            if next == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            // SAFETY: valid out-pointers; buffer valid until ReleaseBuffer.
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                    .ctx("IAudioCaptureClient::GetBuffer")?;
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let out_ch = usize::from(self.format.channels);
            let dev_ch = usize::from(self.device_channels);
            let n = frames as usize;
            self.scratch.clear();
            if silent || data.is_null() {
                self.scratch.resize(n * out_ch, 0);
            } else {
                // SAFETY: WASAPI guarantees `frames * block_align` readable
                // bytes at `data` until ReleaseBuffer; alignment matches the
                // sample type for both formats.
                unsafe {
                    match self.sample {
                        SampleKind::I16 => {
                            let src = std::slice::from_raw_parts(data as *const i16, n * dev_ch);
                            for frame in src.chunks_exact(dev_ch) {
                                self.scratch.extend_from_slice(&frame[..out_ch]);
                            }
                        }
                        SampleKind::F32 => {
                            let src = std::slice::from_raw_parts(data as *const f32, n * dev_ch);
                            for frame in src.chunks_exact(dev_ch) {
                                for &s in &frame[..out_ch] {
                                    self.scratch.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
                                }
                            }
                        }
                    }
                }
            }
            f(Packet {
                qpc_hns: qpc as i64,
                frames,
                discontinuity: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
                samples: &self.scratch,
            });
            // SAFETY: releases exactly the frames obtained above.
            unsafe { self.capture.ReleaseBuffer(frames) }.ctx("ReleaseBuffer")?;
        }
    }
}

impl Drop for AudioSource {
    fn drop(&mut self) {
        // SAFETY: valid client; stopping twice is harmless.
        let _ = unsafe { self.client.Stop() };
    }
}

fn activate(kind: SourceKind) -> Result<IAudioClient, AudioError> {
    let flow = match kind {
        SourceKind::System => eRender,
        SourceKind::Microphone => eCapture,
    };
    // SAFETY: COM is initialised (MTA) by the caller; standard activation.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator as *const GUID, None, CLSCTX_ALL)
                .ctx("create MMDeviceEnumerator")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .ctx("GetDefaultAudioEndpoint")?;
        device
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .ctx("IMMDevice::Activate(IAudioClient)")
    }
}

fn pcm16(rate: u32, channels: u16) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * u32::from(channels) * 2,
        nBlockAlign: channels * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}
