//! Deterministic, silent, headless [`AudioOutput`] test adapter.
//!
//! Allows unit tests, worker integration tests, and PR 2 `egui_kittest` UI
//! tests to drive audio rendering step-by-step, capture exact rendered PCM
//! frames, assert stream cleanup on Pause/Stop, and inject device absence or
//! mid-playback disconnect errors without touching OS audio hardware.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::playback::wasapi::{
    AudioOutput, OutputStreamHandle, OutputStreamSpec, PlaybackDeviceError, RenderCallback,
    StreamErrorCallback,
};

struct ActiveFakeStream {
    render: RenderCallback,
    on_error: StreamErrorCallback,
}

struct FakeAudioState {
    spec: OutputStreamSpec,
    next_open_error: Option<PlaybackDeviceError>,
    active_stream: Option<ActiveFakeStream>,
}

/// Deterministic [`AudioOutput`] implementation for automated tests.
pub struct FakeAudioOutput {
    state: Arc<Mutex<FakeAudioState>>,
    open_count: Arc<AtomicUsize>,
    active_count: Arc<AtomicUsize>,
}

/// Handle held by tests to inspect and drive a [`FakeAudioOutput`].
#[derive(Clone)]
pub struct FakeAudioController {
    state: Arc<Mutex<FakeAudioState>>,
    open_count: Arc<AtomicUsize>,
    active_count: Arc<AtomicUsize>,
}

impl FakeAudioOutput {
    /// Creates a stereo fake output at `sample_rate` Hz together with its
    /// test controller.
    #[must_use]
    pub fn new(sample_rate: u32) -> (Self, FakeAudioController) {
        let state = Arc::new(Mutex::new(FakeAudioState {
            spec: OutputStreamSpec {
                sample_rate: sample_rate.max(1),
                channels: 2,
            },
            next_open_error: None,
            active_stream: None,
        }));
        let open_count = Arc::new(AtomicUsize::new(0));
        let active_count = Arc::new(AtomicUsize::new(0));
        (
            Self {
                state: Arc::clone(&state),
                open_count: Arc::clone(&open_count),
                active_count: Arc::clone(&active_count),
            },
            FakeAudioController {
                state,
                open_count,
                active_count,
            },
        )
    }
}

impl FakeAudioController {
    /// Configures an error to be returned by subsequent `open_stream` calls
    /// (pass `None` to restore normal operation).
    pub fn set_open_error(&self, error: Option<PlaybackDeviceError>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_open_error = error;
    }

    #[must_use]
    pub fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn active_stream_count(&self) -> usize {
        self.active_count.load(Ordering::Acquire)
    }

    /// Drives the currently active stream's render callback by `frames` stereo
    /// frames and returns the rendered interleaved stereo `f32` samples.
    /// Returns an empty `Vec` if no stream is currently open.
    pub fn pump_frames(&self, frames: usize) -> Vec<f32> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stream) = guard.active_stream.as_mut() else {
            return Vec::new();
        };
        let mut out = vec![0.0_f32; frames * 2];
        (stream.render)(&mut out);
        out
    }

    /// Fires a simulated runtime stream error (e.g. headphone unplugged) into
    /// the active stream's error callback. Returns `true` if a stream was active.
    pub fn inject_stream_error(&self, error: PlaybackDeviceError) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stream) = guard.active_stream.as_mut() else {
            return false;
        };
        (stream.on_error)(error);
        true
    }
}

struct FakeStreamHandle {
    spec: OutputStreamSpec,
    state: Arc<Mutex<FakeAudioState>>,
    active_count: Arc<AtomicUsize>,
}

impl OutputStreamHandle for FakeStreamHandle {
    fn spec(&self) -> OutputStreamSpec {
        self.spec
    }
}

impl Drop for FakeStreamHandle {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_stream = None;
        self.active_count.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AudioOutput for FakeAudioOutput {
    fn default_spec(&self) -> Result<OutputStreamSpec, PlaybackDeviceError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = guard.next_open_error.clone() {
            return Err(err);
        }
        Ok(guard.spec)
    }

    fn open_stream(
        &mut self,
        _preferred_sample_rate: u32,
        render: RenderCallback,
        on_error: StreamErrorCallback,
    ) -> Result<Box<dyn OutputStreamHandle>, PlaybackDeviceError> {
        self.open_count.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = guard.next_open_error.clone() {
            return Err(err);
        }
        let spec = guard.spec;
        guard.active_stream = Some(ActiveFakeStream { render, on_error });
        self.active_count.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(FakeStreamHandle {
            spec,
            state: Arc::clone(&self.state),
            active_count: Arc::clone(&self.active_count),
        }))
    }
}
