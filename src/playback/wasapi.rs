//! Audio output seam ([`AudioOutput`]) and production Windows WASAPI adapter
//! ([`CpalWasapiOutput`]).
//!
//! All `cpal` host/device/stream calls happen exclusively inside the dedicated
//! [`crate::playback::worker::PlaybackWorker`] OS thread so COM initialization
//! stays completely isolated from the `winit` STA UI thread (`docs/ARCHITECTURE.md`
//! §19 & §30).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig, I24, U24};

use crate::error::AppError;

/// Sample rate and channel layout negotiated with the OS audio device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputStreamSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Real-time audio render callback filling interleaved stereo `f32` samples
/// (`out_stereo.len() == frames * 2`).
pub type RenderCallback = Box<dyn FnMut(&mut [f32]) + Send + 'static>;

/// Async stream error callback (device disconnect, invalidation, etc.).
pub type StreamErrorCallback = Box<dyn FnMut(PlaybackDeviceError) + Send + 'static>;

/// Structured device-layer errors mapped onto [`AppError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackDeviceError {
    NoOutputDevice,
    DeviceBusy(String),
    DeviceDisconnected(String),
    StreamInvalidated(String),
    UnsupportedConfig(String),
    Backend(String),
}

impl From<PlaybackDeviceError> for AppError {
    fn from(err: PlaybackDeviceError) -> Self {
        match err {
            PlaybackDeviceError::NoOutputDevice => Self::PlaybackNoDevice,
            PlaybackDeviceError::DeviceBusy(msg) => Self::PlaybackDeviceBusy(msg),
            PlaybackDeviceError::DeviceDisconnected(msg)
            | PlaybackDeviceError::StreamInvalidated(msg) => Self::PlaybackDeviceDisconnected(msg),
            PlaybackDeviceError::UnsupportedConfig(msg) => Self::PlaybackUnsupported(msg),
            PlaybackDeviceError::Backend(msg) => Self::Playback(msg),
        }
    }
}

/// Live audio output stream handle. Dropping the handle immediately stops and
/// releases the underlying OS stream.
pub trait OutputStreamHandle: Send {
    fn spec(&self) -> OutputStreamSpec;
}

/// Seam separating playback orchestration from the OS audio backend.
///
/// Production uses [`CpalWasapiOutput`]; deterministic automated tests use
/// [`crate::playback::fake::FakeAudioOutput`].
pub trait AudioOutput: Send {
    /// Queries the default output device's native shared-mode stream spec so
    /// the worker can size the transport and pre-fill the ring buffer BEFORE
    /// opening the stream (zero startup underrun, single stream open).
    fn default_spec(&self) -> Result<OutputStreamSpec, PlaybackDeviceError>;

    fn open_stream(
        &mut self,
        preferred_sample_rate: u32,
        render: RenderCallback,
        on_error: StreamErrorCallback,
    ) -> Result<Box<dyn OutputStreamHandle>, PlaybackDeviceError>;
}

/// Production audio output adapter backed by `cpal` (Windows WASAPI shared mode).
#[derive(Debug, Default)]
pub struct CpalWasapiOutput;

impl CpalWasapiOutput {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

struct CpalStreamHandle {
    _stream: Stream,
    spec: OutputStreamSpec,
}

impl OutputStreamHandle for CpalStreamHandle {
    fn spec(&self) -> OutputStreamSpec {
        self.spec
    }
}

impl AudioOutput for CpalWasapiOutput {
    fn default_spec(&self) -> Result<OutputStreamSpec, PlaybackDeviceError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(PlaybackDeviceError::NoOutputDevice)?;
        let default_cfg = device
            .default_output_config()
            .map_err(map_cpal_open_error)?;
        let spec = OutputStreamSpec {
            sample_rate: default_cfg.sample_rate(),
            channels: default_cfg.channels(),
        };
        if spec.sample_rate == 0 || spec.channels == 0 {
            return Err(PlaybackDeviceError::UnsupportedConfig(format!(
                "invalid device stream spec: {} Hz, {} ch",
                spec.sample_rate, spec.channels
            )));
        }
        Ok(spec)
    }

    fn open_stream(
        &mut self,
        _preferred_sample_rate: u32,
        render: RenderCallback,
        on_error: StreamErrorCallback,
    ) -> Result<Box<dyn OutputStreamHandle>, PlaybackDeviceError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(PlaybackDeviceError::NoOutputDevice)?;
        let default_cfg = device
            .default_output_config()
            .map_err(map_cpal_open_error)?;

        let sample_format = default_cfg.sample_format();
        let stream_config: StreamConfig = default_cfg.into();
        let spec = OutputStreamSpec {
            sample_rate: stream_config.sample_rate,
            channels: stream_config.channels,
        };
        if spec.sample_rate == 0 || spec.channels == 0 {
            return Err(PlaybackDeviceError::UnsupportedConfig(format!(
                "invalid device stream spec: {} Hz, {} ch",
                spec.sample_rate, spec.channels
            )));
        }

        let stream = match sample_format {
            SampleFormat::F32 => {
                build_typed_stream::<f32>(&device, stream_config, render, on_error)?
            }
            SampleFormat::I16 => {
                build_typed_stream::<i16>(&device, stream_config, render, on_error)?
            }
            SampleFormat::U16 => {
                build_typed_stream::<u16>(&device, stream_config, render, on_error)?
            }
            SampleFormat::I32 => {
                build_typed_stream::<i32>(&device, stream_config, render, on_error)?
            }
            SampleFormat::I24 => {
                build_typed_stream::<I24>(&device, stream_config, render, on_error)?
            }
            SampleFormat::U24 => {
                build_typed_stream::<U24>(&device, stream_config, render, on_error)?
            }
            SampleFormat::F64 => {
                build_typed_stream::<f64>(&device, stream_config, render, on_error)?
            }
            other => {
                return Err(PlaybackDeviceError::UnsupportedConfig(format!(
                    "unsupported OS output sample format: {other:?}"
                )));
            }
        };

        stream.play().map_err(map_cpal_open_error)?;
        Ok(Box::new(CpalStreamHandle {
            _stream: stream,
            spec,
        }))
    }
}

fn build_typed_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut render: RenderCallback,
    mut on_error: StreamErrorCallback,
) -> Result<Stream, PlaybackDeviceError>
where
    T: SizedSample + FromSample<f32>,
{
    let out_channels = usize::from(config.channels);
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                // Render stereo into a fixed stack buffer in bounded chunks so
                // the real-time audio callback never allocates on the heap.
                const CHUNK_FRAMES: usize = 512;
                let mut stereo = [0.0_f32; CHUNK_FRAMES * 2];
                let total_frames = data.len() / out_channels;
                let mut offset = 0;

                while offset < total_frames {
                    let n = (total_frames - offset).min(CHUNK_FRAMES);
                    let stereo_slice = &mut stereo[..n * 2];
                    stereo_slice.fill(0.0);
                    render(stereo_slice);

                    let dst_base = offset * out_channels;
                    match out_channels {
                        1 => {
                            for i in 0..n {
                                let mono = (stereo_slice[i * 2] + stereo_slice[i * 2 + 1]) * 0.5;
                                data[dst_base + i] = T::from_sample(mono);
                            }
                        }
                        2 => {
                            for i in 0..n {
                                data[dst_base + i * 2] = T::from_sample(stereo_slice[i * 2]);
                                data[dst_base + i * 2 + 1] =
                                    T::from_sample(stereo_slice[i * 2 + 1]);
                            }
                        }
                        _ => {
                            // Map stereo onto front-left / front-right and keep
                            // surround channels strictly silent.
                            for i in 0..n {
                                let base = dst_base + i * out_channels;
                                data[base] = T::from_sample(stereo_slice[i * 2]);
                                data[base + 1] = T::from_sample(stereo_slice[i * 2 + 1]);
                                for ch in 2..out_channels {
                                    data[base + ch] = T::EQUILIBRIUM;
                                }
                            }
                        }
                    }

                    offset += n;
                }
            },
            move |err| {
                if let Some(mapped) = map_cpal_runtime_error(err) {
                    on_error(mapped);
                }
            },
            None,
        )
        .map_err(map_cpal_open_error)
}

fn map_cpal_open_error(err: cpal::Error) -> PlaybackDeviceError {
    let detail = err.to_string();
    match err.kind() {
        ErrorKind::DeviceNotAvailable | ErrorKind::HostUnavailable => {
            PlaybackDeviceError::NoOutputDevice
        }
        ErrorKind::DeviceBusy => PlaybackDeviceError::DeviceBusy(detail),
        ErrorKind::StreamInvalidated => PlaybackDeviceError::StreamInvalidated(detail),
        ErrorKind::UnsupportedConfig | ErrorKind::UnsupportedOperation => {
            PlaybackDeviceError::UnsupportedConfig(detail)
        }
        _ => PlaybackDeviceError::Backend(detail),
    }
}

/// Maps asynchronous stream callback errors. Benign notifications such as
/// `DeviceChanged` (OS auto-rerouted the default device) or transient `Xrun`
/// return `None` so playback continues uninterrupted.
fn map_cpal_runtime_error(err: cpal::Error) -> Option<PlaybackDeviceError> {
    let detail = err.to_string();
    match err.kind() {
        ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied => None,
        ErrorKind::DeviceNotAvailable | ErrorKind::HostUnavailable => {
            Some(PlaybackDeviceError::DeviceDisconnected(detail))
        }
        ErrorKind::StreamInvalidated => Some(PlaybackDeviceError::StreamInvalidated(detail)),
        ErrorKind::DeviceBusy => Some(PlaybackDeviceError::DeviceBusy(detail)),
        ErrorKind::UnsupportedConfig | ErrorKind::UnsupportedOperation => {
            Some(PlaybackDeviceError::UnsupportedConfig(detail))
        }
        _ => Some(PlaybackDeviceError::Backend(detail)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpal_runtime_error_mapping_keeps_reroutes_alive_and_reports_disconnects() {
        assert!(map_cpal_runtime_error(cpal::Error::new(ErrorKind::DeviceChanged)).is_none());
        assert!(map_cpal_runtime_error(cpal::Error::new(ErrorKind::Xrun)).is_none());
        assert!(map_cpal_runtime_error(cpal::Error::new(ErrorKind::RealtimeDenied)).is_none());

        let disconnected = map_cpal_runtime_error(cpal::Error::new(ErrorKind::DeviceNotAvailable))
            .expect("disconnect must surface");
        let app_err: AppError = disconnected.into();
        assert_eq!(app_err.code(), "playback_device_disconnected");

        let busy = map_cpal_runtime_error(cpal::Error::new(ErrorKind::DeviceBusy))
            .expect("busy must surface");
        let app_busy: AppError = busy.into();
        assert_eq!(app_busy.code(), "playback_device_busy");

        let open_missing = map_cpal_open_error(cpal::Error::new(ErrorKind::DeviceNotAvailable));
        let app_missing: AppError = open_missing.into();
        assert_eq!(app_missing.code(), "playback_no_device");
    }

    #[test]
    #[ignore = "probes real OS audio output hardware; run manually with -- --ignored"]
    fn wasapi_dedicated_thread_silent_smoke() {
        let handle = std::thread::Builder::new()
            .name("wasapi-smoke".into())
            .spawn(|| {
                let mut out = CpalWasapiOutput::new();
                match out.default_spec() {
                    Ok(spec) => {
                        assert!(spec.sample_rate > 0);
                        assert!(spec.channels > 0);
                        let stream = out
                            .open_stream(
                                spec.sample_rate,
                                Box::new(|buf: &mut [f32]| buf.fill(0.0)),
                                Box::new(|_| {}),
                            )
                            .expect("open silent WASAPI stream");
                        assert_eq!(stream.spec().sample_rate, spec.sample_rate);
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        drop(stream);
                    }
                    Err(PlaybackDeviceError::NoOutputDevice) => {
                        // Headless host without audio endpoint is acceptable for smoke.
                    }
                    Err(other) => panic!("unexpected WASAPI error: {other:?}"),
                }
            })
            .expect("spawn smoke thread");
        handle.join().expect("WASAPI smoke thread panicked");
    }
}
