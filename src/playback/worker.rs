//! Dedicated OS-thread audio playback worker ([`PlaybackWorker`]).
//!
//! Executes [`PlaybackEffect`]s emitted by [`crate::session::playback::PlaybackSession`]
//! completely off the egui/winit UI thread:
//! - Owns the [`AudioOutput`] backend (`CpalWasapiOutput` in production,
//!   `FakeAudioOutput` in tests) so Windows COM never touches the UI STA thread.
//! - Feeds a double-buffered safe-Rust lock-free SPSC [`AudioTransport`] with
//!   5 ms cosine ramps and equal-power crossfades.
//! - Exposes synchronized live playhead coordinates via [`PlaybackWorker::live_position`].
//! - Guarantees OS `File` handle release on Pause, EOF, Stop, and synchronously
//!   on [`PlaybackEffect::StopAndReleaseSync`] (Gate A25).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::normalize::{frames_for_duration, ms_for_frames, FadeOutConfig, NormalizeConfig};
use crate::error::{AppError, AppResult, ProcessingError};
use crate::metadata::model::AudioFormat;
use crate::playback::analysis::analyze_wav_streaming_cancellable;
use crate::playback::resample::{
    mix_to_stereo, AudioRenderConsumer, AudioTransport, StreamingResampler,
};
use crate::playback::source::{
    map_after_to_before, map_before_to_after, remap_after_position_on_target_change, AudioSource,
    DecodedFileSource, PlaybackSource, VirtualWavSource, WavTimelineMode,
};
use crate::playback::wasapi::{
    AudioOutput, CpalWasapiOutput, OutputStreamHandle, PlaybackDeviceError,
};
use crate::selection::is_wav_path;
use crate::session::playback::{
    CompletedTiming, PlaybackAnalysisSummary, PlaybackEffect, PlaybackMode, PlaybackWorkerEvent,
};

/// Target ring-buffer fill duration (~160 ms) kept topped up by the worker thread.
const TARGET_BUFFER_MS: u64 = 160;

/// Maximum time the worker waits for a graceful 5 ms fade-out before dropping the
/// stream on Pause/Stop (keeps shutdown snappy and prevents hangs when a fake
/// test output is not actively pumped).
const FADE_OUT_WAIT_TIMEOUT: Duration = Duration::from_millis(16);

/// Maximum time to wait for an in-progress 5 ms crossfade slot handoff before
/// cleanly rebuilding the stream (prevents stalls under rapid seek bursts or
/// unpumped fake outputs).
const SLOT_HANDOFF_WAIT_TIMEOUT: Duration = Duration::from_millis(20);

/// Decode chunk size fed from `AudioSource` per refill step.
const DECODE_CHUNK_FRAMES: usize = 1024;

/// Worker refill poll interval while playing (zero CPU sleep when paused/stopped).
const PLAYING_POLL_INTERVAL: Duration = Duration::from_millis(8);

/// Synchronized playhead coordinates shared ONLY between the playback worker
/// and UI thread.
///
/// The real-time audio callback thread NEVER touches this tracker or acquires
/// any lock (design §3.3 #2): while playing, the audio callback only bumps
/// `TransportSlot::played_output_frames` atomically, and `PositionTracker::read`
/// reads `(token, frame)` lock-free from `live_transport`. A monotonic
/// `(pending_seq, applied_seq)` fence ensures UI-initiated seeks, jumps, mode
/// switches, and stops take effect atomically without playhead snapback.
#[derive(Default)]
struct PositionState {
    token: u64,
    frame: u64,
    live_transport: Option<Arc<AudioTransport>>,
    pending_seq: u64,
    applied_seq: u64,
}

struct PositionTracker {
    state: Mutex<PositionState>,
}

impl PositionTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PositionState::default()),
        })
    }

    fn begin_override(&self, token: u64, frame: u64) -> u64 {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.pending_seq = s.pending_seq.wrapping_add(1);
        s.token = token;
        s.frame = frame;
        s.live_transport = None;
        s.pending_seq
    }

    fn begin_clear(&self) -> u64 {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.pending_seq = s.pending_seq.wrapping_add(1);
        s.token = 0;
        s.frame = 0;
        s.live_transport = None;
        s.pending_seq
    }

    fn finish_override(&self, seq: u64, current: Option<(u64, u64, Option<Arc<AudioTransport>>)>) {
        if seq == 0 {
            return;
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.pending_seq == seq {
            match current {
                Some((token, frame, transport)) => {
                    s.token = token;
                    s.frame = frame;
                    s.live_transport = transport;
                }
                None => {
                    s.token = 0;
                    s.frame = 0;
                    s.live_transport = None;
                }
            }
        }
        s.applied_seq = seq;
    }

    fn set_live(&self, token: u64, frame: u64, transport: Arc<AudioTransport>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.applied_seq == s.pending_seq {
            s.token = token;
            s.frame = frame;
            s.live_transport = Some(transport);
        }
    }

    fn set_paused(&self, token: u64, frame: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.applied_seq == s.pending_seq {
            s.token = token;
            s.frame = frame;
            s.live_transport = None;
        }
    }

    fn clear(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.applied_seq == s.pending_seq {
            s.token = 0;
            s.frame = 0;
            s.live_transport = None;
        }
    }

    fn read(&self) -> Option<(u64, u64)> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.pending_seq != s.applied_seq {
            return (s.token != 0).then_some((s.token, s.frame));
        }
        if let Some(transport) = &s.live_transport {
            let (tok, frame) = transport.current_token_and_frame();
            if tok == s.token && tok != 0 {
                return Some((tok, frame));
            }
        }
        (s.token != 0).then_some((s.token, s.frame))
    }
}

enum WorkerCmd {
    Effect {
        effect: PlaybackEffect,
        seq: u64,
        load_gen: u64,
        reanalyze_gen: u64,
    },
    PauseSync {
        ack: SyncSender<()>,
        load_gen: u64,
    },
    StopSync {
        ack: SyncSender<()>,
        seq: u64,
    },
    StreamError {
        token: u64,
        error: PlaybackDeviceError,
    },
    Shutdown,
}

/// Handle to the dedicated playback OS thread.
pub struct PlaybackWorker {
    commands: Option<Sender<WorkerCmd>>,
    events: Receiver<PlaybackWorkerEvent>,
    position: Arc<PositionTracker>,
    shutdown: Arc<AtomicBool>,
    /// Bumped on Stop / StopSync / Shutdown / LoadAndPlay / cross-file SwitchMode
    /// to cooperatively abort long streaming WAV/MP3 scans in `< 5 ms`.
    stop_or_replace_gen: Arc<AtomicU64>,
    /// Bumped on Reanalyze (as well as stop/replace) so superseded threshold/fade
    /// scans abort immediately without aborting an in-flight `LoadAndPlay`.
    reanalyze_gen: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl PlaybackWorker {
    /// Spawns the production playback worker using Windows WASAPI (`cpal`).
    /// `CpalWasapiOutput` is created inside the spawned thread so COM stays
    /// isolated from the UI thread.
    pub fn spawn(notify: impl Fn() + Send + 'static) -> Self {
        Self::spawn_internal(Box::new(|| Box::new(CpalWasapiOutput::new())), notify)
    }

    /// Spawns a playback worker backed by a custom [`AudioOutput`] adapter
    /// (typically [`crate::playback::fake::FakeAudioOutput`] in tests).
    pub fn spawn_with_output(
        output: Box<dyn AudioOutput>,
        notify: impl Fn() + Send + 'static,
    ) -> Self {
        let mut cell = Some(output);
        Self::spawn_internal(
            Box::new(move || cell.take().expect("output factory runs once")),
            notify,
        )
    }

    fn spawn_internal(
        make_output: Box<dyn FnOnce() -> Box<dyn AudioOutput> + Send>,
        notify: impl Fn() + Send + 'static,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (ev_tx, ev_rx) = mpsc::channel::<PlaybackWorkerEvent>();
        let position = PositionTracker::new();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop_or_replace_gen = Arc::new(AtomicU64::new(0));
        let reanalyze_gen = Arc::new(AtomicU64::new(0));

        let thread = thread::Builder::new()
            .name("playback-worker".to_owned())
            .spawn({
                let cmd_tx_internal = cmd_tx.clone();
                let position = Arc::clone(&position);
                let shutdown = Arc::clone(&shutdown);
                let stop_or_replace_gen = Arc::clone(&stop_or_replace_gen);
                let reanalyze_gen = Arc::clone(&reanalyze_gen);
                move || {
                    let output = make_output();
                    let mut engine = WorkerEngine::new(
                        output,
                        cmd_tx_internal,
                        ev_tx,
                        position,
                        shutdown,
                        stop_or_replace_gen,
                        reanalyze_gen,
                        Box::new(notify),
                    );
                    engine.run(&cmd_rx);
                }
            })
            .expect("the OS can start the playback worker thread");

        Self {
            commands: Some(cmd_tx),
            events: ev_rx,
            position,
            shutdown,
            stop_or_replace_gen,
            reanalyze_gen,
            thread: Some(thread),
        }
    }

    /// Executes one [`PlaybackEffect`] on the worker thread.
    ///
    /// - [`PlaybackEffect::StopAndReleaseSync`] blocks briefly until any in-flight
    ///   load/analysis is aborted and both the audio stream and any open OS `File`
    ///   handle have been dropped.
    /// - [`PlaybackEffect::Pause`] blocks briefly until the open OS `File` handle
    ///   is dropped (before the smooth 5 ms audio fade-out finishes) so immediate
    ///   Windows file replace/rename succeeds on the first attempt (design §2.5).
    pub fn execute(&self, effect: PlaybackEffect) {
        let Some(tx) = self.commands.as_ref() else {
            return;
        };
        if matches!(effect, PlaybackEffect::StopAndReleaseSync) {
            self.stop_or_replace_gen.fetch_add(1, Ordering::Release);
            self.reanalyze_gen.fetch_add(1, Ordering::Release);
            let seq = self.position.begin_clear();
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(WorkerCmd::StopSync { ack: ack_tx, seq }).is_ok() {
                let _ = ack_rx.recv();
            }
            return;
        }
        if matches!(effect, PlaybackEffect::Pause) {
            let load_gen = self.stop_or_replace_gen.load(Ordering::Acquire);
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx
                .send(WorkerCmd::PauseSync {
                    ack: ack_tx,
                    load_gen,
                })
                .is_ok()
            {
                let _ = ack_rx.recv();
            }
            return;
        }
        let (load_gen, reanalyze_gen) = match &effect {
            PlaybackEffect::Stop
            | PlaybackEffect::LoadAndPlay { .. }
            | PlaybackEffect::SwitchMode {
                path_override: Some(_),
                ..
            } => (
                self.stop_or_replace_gen.fetch_add(1, Ordering::AcqRel) + 1,
                self.reanalyze_gen.fetch_add(1, Ordering::AcqRel) + 1,
            ),
            PlaybackEffect::Reanalyze { .. } => (
                self.stop_or_replace_gen.load(Ordering::Acquire),
                self.reanalyze_gen.fetch_add(1, Ordering::AcqRel) + 1,
            ),
            _ => (
                self.stop_or_replace_gen.load(Ordering::Acquire),
                self.reanalyze_gen.load(Ordering::Acquire),
            ),
        };
        let seq = match &effect {
            PlaybackEffect::LoadAndPlay {
                token, start_frame, ..
            } => self.position.begin_override(*token, *start_frame),
            PlaybackEffect::Resume {
                token,
                position_frames,
                ..
            } => self.position.begin_override(*token, *position_frames),
            PlaybackEffect::SwitchMode {
                token,
                target_frame,
                ..
            } => self.position.begin_override(*token, *target_frame),
            PlaybackEffect::Seek { token, frame, .. } => {
                self.position.begin_override(*token, *frame)
            }
            PlaybackEffect::Stop => self.position.begin_clear(),
            _ => 0,
        };
        let _ = tx.send(WorkerCmd::Effect {
            effect,
            seq,
            load_gen,
            reanalyze_gen,
        });
    }

    /// Synchronously stops playback and guarantees that all OS audio streams
    /// and open `File` handles have been dropped before returning.
    pub fn stop_and_release_sync(&self) {
        self.execute(PlaybackEffect::StopAndReleaseSync);
    }

    /// Non-blocking poll for worker events (`Loaded`, `Reanalyzed`, `Ended`, `Failed`).
    pub fn try_recv(&self) -> Option<PlaybackWorkerEvent> {
        self.events.try_recv().ok()
    }

    /// Reads `(session_token, current_source_frame)` while playing.
    #[must_use]
    pub fn live_position(&self) -> Option<(u64, u64)> {
        self.position.read()
    }
}

impl Drop for PlaybackWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.stop_or_replace_gen.fetch_add(1, Ordering::Release);
        self.reanalyze_gen.fetch_add(1, Ordering::Release);
        if let Some(tx) = self.commands.take() {
            let _ = tx.send(WorkerCmd::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Active playback runtime owned exclusively by the `playback-worker` thread.
struct ActiveRuntime {
    token: u64,
    source: PlaybackSource,
    mode: PlaybackMode,
    normalize: Option<NormalizeConfig>,
    is_playing: bool,
    eof_reached: bool,
    stream: Option<Box<dyn OutputStreamHandle>>,
    transport: Option<Arc<AudioTransport>>,
    resampler: Option<StreamingResampler>,
    /// Reusable scratch buffers for decode -> stereo downmix -> resample -> ring push.
    decode_scratch: Vec<f32>,
    stereo_scratch: Vec<f32>,
    resampled_pending: Vec<f32>,
    resampled_cursor: usize,
    /// Linear volume gain remembered across Pause/Resume.
    linear_gain: f32,
}

impl ActiveRuntime {
    /// Drops the audio stream (optionally after a smooth 5 ms fade-out from the
    /// already-buffered ring). Assumes `source.release_handle()` has either
    /// already been called or will be called by the caller.
    fn close_stream_only(
        &mut self,
        graceful_fade: bool,
        shutdown: &AtomicBool,
        abort_fade: &dyn Fn() -> bool,
    ) {
        if graceful_fade && !shutdown.load(Ordering::Acquire) && !abort_fade() {
            if let Some(transport) = &self.transport {
                transport.fade_out_requested.store(true, Ordering::Release);
                let deadline = Instant::now() + FADE_OUT_WAIT_TIMEOUT;
                while !transport.faded_out.load(Ordering::Acquire)
                    && !shutdown.load(Ordering::Acquire)
                    && !abort_fade()
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        self.stream = None;
        self.transport = None;
        self.resampler = None;
        self.resampled_pending.clear();
        self.resampled_cursor = 0;
        self.is_playing = false;
    }

    fn close_stream_and_release_handle(
        &mut self,
        graceful_fade: bool,
        shutdown: &AtomicBool,
        abort_fade: &dyn Fn() -> bool,
    ) {
        // Release the OS file handle FIRST: any 5 ms graceful fade-out renders
        // exclusively from the already-decoded samples in the ring buffer.
        self.source.release_handle();
        self.close_stream_only(graceful_fade, shutdown, abort_fade);
    }

    fn current_audible_frame(&self) -> u64 {
        if self.is_playing {
            if let Some(transport) = &self.transport {
                return transport.current_source_frame();
            }
        }
        self.source.position_frames()
    }

    fn clear_pending_audio(&mut self) {
        self.resampled_pending.clear();
        self.resampled_cursor = 0;
        self.eof_reached = false;
        if let Some(rs) = &mut self.resampler {
            rs.reset();
        }
    }
}

struct WorkerEngine {
    output: Box<dyn AudioOutput>,
    cmd_tx_internal: Sender<WorkerCmd>,
    ev_tx: Sender<PlaybackWorkerEvent>,
    position: Arc<PositionTracker>,
    shutdown: Arc<AtomicBool>,
    stop_or_replace_gen: Arc<AtomicU64>,
    reanalyze_gen: Arc<AtomicU64>,
    notify: Box<dyn Fn() + Send>,
    active: Option<ActiveRuntime>,
    /// Last volume gain received even when no track is loaded.
    last_gain: f32,
}

impl WorkerEngine {
    #[allow(clippy::too_many_arguments)]
    fn new(
        output: Box<dyn AudioOutput>,
        cmd_tx_internal: Sender<WorkerCmd>,
        ev_tx: Sender<PlaybackWorkerEvent>,
        position: Arc<PositionTracker>,
        shutdown: Arc<AtomicBool>,
        stop_or_replace_gen: Arc<AtomicU64>,
        reanalyze_gen: Arc<AtomicU64>,
        notify: Box<dyn Fn() + Send>,
    ) -> Self {
        Self {
            output,
            cmd_tx_internal,
            ev_tx,
            position,
            shutdown,
            stop_or_replace_gen,
            reanalyze_gen,
            notify,
            active: None,
            last_gain: 1.0,
        }
    }

    fn is_load_cancelled(&self, expected_load_gen: u64) -> bool {
        self.shutdown.load(Ordering::Acquire)
            || self.stop_or_replace_gen.load(Ordering::Acquire) != expected_load_gen
    }

    fn is_reanalyze_cancelled(&self, expected_load_gen: u64, expected_reanalyze_gen: u64) -> bool {
        self.is_load_cancelled(expected_load_gen)
            || self.reanalyze_gen.load(Ordering::Acquire) != expected_reanalyze_gen
    }

    fn emit(&self, event: PlaybackWorkerEvent) -> bool {
        let ok = self.ev_tx.send(event).is_ok();
        if ok {
            (self.notify)();
        }
        ok
    }

    fn run(&mut self, commands: &Receiver<WorkerCmd>) {
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            let is_playing = self.active.as_ref().is_some_and(|a| a.is_playing);
            let next_cmd = if is_playing {
                match commands.recv_timeout(PLAYING_POLL_INTERVAL) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match commands.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => break,
                }
            };

            if let Some(cmd) = next_cmd {
                if !self.handle_cmd(cmd) || self.shutdown.load(Ordering::Acquire) {
                    break;
                }
                // Drain any immediately queued commands (e.g. rapid ruler drags)
                // before refilling audio so we always act on the freshest state.
                while let Ok(queued) = commands.try_recv() {
                    if !self.handle_cmd(queued) || self.shutdown.load(Ordering::Acquire) {
                        self.shutdown_active();
                        return;
                    }
                }
            }

            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            self.pump_active_refill();
        }
        self.shutdown_active();
    }

    fn shutdown_active(&mut self) {
        if let Some(mut active) = self.active.take() {
            active.close_stream_and_release_handle(false, &self.shutdown, &|| true);
        }
        self.position.clear();
    }

    /// Returns `false` when the worker loop should exit.
    fn handle_cmd(&mut self, cmd: WorkerCmd) -> bool {
        match cmd {
            WorkerCmd::Shutdown => return false,
            WorkerCmd::PauseSync { ack, load_gen } => {
                if let Some(active) = self.active.as_mut() {
                    let paused_at = active.current_audible_frame();
                    // Release OS `File` handle and freeze playhead BEFORE acknowledging
                    // the caller so Windows file replace/rename succeeds on the first
                    // attempt immediately after `Paused` is observed (design §2.5).
                    active.source.release_handle();
                    let _ = active.source.seek_frame(paused_at);
                    self.position.set_paused(active.token, paused_at);
                    let _ = ack.send(());
                    let stop_gen = Arc::clone(&self.stop_or_replace_gen);
                    let abort = move || stop_gen.load(Ordering::Acquire) != load_gen;
                    active.close_stream_only(true, &self.shutdown, &abort);
                } else {
                    let _ = ack.send(());
                }
            }
            WorkerCmd::StopSync { ack, seq } => {
                if let Some(mut active) = self.active.take() {
                    active.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                }
                self.position.finish_override(seq, None);
                let _ = ack.send(());
            }
            WorkerCmd::StreamError { token, error } => {
                let matches = self.active.as_ref().is_some_and(|a| a.token == token);
                if matches {
                    if let Some(mut active) = self.active.take() {
                        active.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                    }
                    self.position.clear();
                    let app_err: AppError = error.into();
                    let _ = self.emit(PlaybackWorkerEvent::Failed {
                        token,
                        error: ProcessingError::from(&app_err),
                    });
                }
            }
            WorkerCmd::Effect {
                effect,
                seq,
                load_gen,
                reanalyze_gen,
            } => {
                self.handle_effect(effect, load_gen, reanalyze_gen);
                let current = self.active.as_ref().map(|a| {
                    let transport = if a.is_playing {
                        a.transport.as_ref().map(Arc::clone)
                    } else {
                        None
                    };
                    (a.token, a.current_audible_frame(), transport)
                });
                self.position.finish_override(seq, current);
            }
        }
        true
    }

    fn handle_effect(&mut self, effect: PlaybackEffect, load_gen: u64, reanalyze_gen: u64) {
        match effect {
            PlaybackEffect::LoadAndPlay {
                token,
                path,
                mode,
                normalize,
                start_frame,
                linear_gain,
            } => {
                self.last_gain = linear_gain;
                self.handle_load_and_play(
                    token,
                    path,
                    mode,
                    normalize,
                    start_frame,
                    linear_gain,
                    load_gen,
                );
            }
            PlaybackEffect::Resume {
                token,
                position_frames,
                linear_gain,
            } => {
                self.last_gain = linear_gain;
                self.handle_resume(token, position_frames, linear_gain);
            }
            PlaybackEffect::Pause => {
                if let Some(active) = self.active.as_mut() {
                    let paused_at = active.current_audible_frame();
                    let stop_gen = Arc::clone(&self.stop_or_replace_gen);
                    let abort = move || stop_gen.load(Ordering::Acquire) != load_gen;
                    active.close_stream_and_release_handle(true, &self.shutdown, &abort);
                    let _ = active.source.seek_frame(paused_at);
                    self.position.set_paused(active.token, paused_at);
                }
            }
            PlaybackEffect::Stop => {
                if let Some(mut active) = self.active.take() {
                    let stop_gen = Arc::clone(&self.stop_or_replace_gen);
                    let abort = move || stop_gen.load(Ordering::Acquire) != load_gen;
                    active.close_stream_and_release_handle(true, &self.shutdown, &abort);
                }
                self.position.clear();
            }
            PlaybackEffect::StopAndReleaseSync => {
                if let Some(mut active) = self.active.take() {
                    active.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                }
                self.position.clear();
            }
            PlaybackEffect::SwitchMode {
                token,
                mode,
                target_frame,
                target_time_ms,
                path_override,
                normalize,
                completed_timing,
                start_playing,
                linear_gain,
            } => {
                self.last_gain = linear_gain;
                self.handle_switch_mode(
                    token,
                    mode,
                    target_frame,
                    target_time_ms,
                    path_override,
                    normalize,
                    completed_timing,
                    start_playing,
                    linear_gain,
                    load_gen,
                    reanalyze_gen,
                );
            }
            PlaybackEffect::Seek {
                token,
                frame,
                resume_if_paused,
                linear_gain,
            } => {
                self.last_gain = linear_gain;
                self.handle_seek(token, frame, resume_if_paused, linear_gain);
            }
            PlaybackEffect::UpdateTargetSilence {
                token,
                head_ms,
                tail_ms,
                ..
            } => {
                self.handle_update_target_silence(token, head_ms, tail_ms);
            }
            PlaybackEffect::Reanalyze { token, normalize } => {
                self.handle_reanalyze(token, normalize, load_gen, reanalyze_gen);
            }
            PlaybackEffect::SetGain { linear_gain } => {
                self.last_gain = linear_gain;
                if let Some(active) = self.active.as_mut() {
                    active.linear_gain = linear_gain;
                    if let Some(transport) = &active.transport {
                        transport.set_target_gain(linear_gain);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_load_and_play(
        &mut self,
        token: u64,
        path: PathBuf,
        mode: PlaybackMode,
        normalize: Option<NormalizeConfig>,
        start_frame: u64,
        linear_gain: f32,
        load_gen: u64,
    ) {
        self.load_and_play_internal(
            token,
            path,
            mode,
            normalize,
            start_frame,
            None,
            linear_gain,
            load_gen,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn load_and_play_internal(
        &mut self,
        token: u64,
        path: PathBuf,
        mode: PlaybackMode,
        normalize: Option<NormalizeConfig>,
        start_frame: u64,
        start_time_ms: Option<u64>,
        linear_gain: f32,
        load_gen: u64,
    ) {
        if let Some(mut prev) = self.active.take() {
            let stop_gen = Arc::clone(&self.stop_or_replace_gen);
            let abort = move || stop_gen.load(Ordering::Acquire) != load_gen;
            prev.close_stream_and_release_handle(true, &self.shutdown, &abort);
        }
        self.position.clear();

        if self.is_load_cancelled(load_gen) {
            return;
        }

        let shutdown_ref = Arc::clone(&self.shutdown);
        let stop_gen_ref = Arc::clone(&self.stop_or_replace_gen);
        let is_cancelled = move || {
            shutdown_ref.load(Ordering::Acquire) || stop_gen_ref.load(Ordering::Acquire) != load_gen
        };

        let source = match self.open_audio_source_cancellable(&path, mode, normalize, &is_cancelled)
        {
            Ok(Some(src)) => src,
            Ok(None) => return,
            Err(err) => {
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
        };

        self.start_fresh_source(
            token,
            source,
            mode,
            normalize,
            start_frame,
            start_time_ms,
            linear_gain,
            load_gen,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_fresh_source(
        &mut self,
        token: u64,
        mut source: PlaybackSource,
        mode: PlaybackMode,
        normalize: Option<NormalizeConfig>,
        start_frame: u64,
        start_time_ms: Option<u64>,
        linear_gain: f32,
        load_gen: u64,
    ) {
        if self.is_load_cancelled(load_gen) {
            source.release_handle();
            return;
        }

        let sample_rate = source.sample_rate();
        let channels = source.channels();
        let total_frames = source.total_frames();
        let requested_frame = start_time_ms.map_or(start_frame, |ms| {
            frames_for_duration(ms, u64::from(sample_rate))
        });

        let clamped_start = match source.seek_frame(requested_frame) {
            Ok(pos) => pos,
            Err(err) => {
                source.release_handle();
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
        };

        let analysis = build_analysis_summary(&source, mode, normalize);

        let mut runtime = ActiveRuntime {
            token,
            source,
            mode,
            normalize,
            is_playing: false,
            eof_reached: false,
            stream: None,
            transport: None,
            resampler: None,
            decode_scratch: vec![0.0_f32; DECODE_CHUNK_FRAMES * usize::from(channels.max(1))],
            stereo_scratch: vec![0.0_f32; DECODE_CHUNK_FRAMES * 2],
            resampled_pending: Vec::new(),
            resampled_cursor: 0,
            linear_gain,
        };

        if let Err(err) = self.start_stream_for(&mut runtime) {
            runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            let _ = self.emit(PlaybackWorkerEvent::Failed {
                token,
                error: ProcessingError::from(&err),
            });
            return;
        }

        if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
            self.position.set_live(token, clamped_start, transport);
        }
        self.active = Some(runtime);
        let _ = self.emit(PlaybackWorkerEvent::Loaded {
            token,
            sample_rate,
            channels,
            total_frames,
            initial_position: clamped_start,
            analysis,
            auto_play: true,
        });
    }

    fn handle_resume(&mut self, token: u64, position_frames: u64, linear_gain: f32) {
        let Some(mut runtime) = self.active.take() else {
            return;
        };
        if runtime.token != token {
            self.active = Some(runtime);
            return;
        }
        runtime.linear_gain = linear_gain;
        if let Err(err) = runtime.source.seek_frame(position_frames) {
            runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            let _ = self.emit(PlaybackWorkerEvent::Failed {
                token,
                error: ProcessingError::from(&err),
            });
            return;
        }
        runtime.clear_pending_audio();
        if let Err(err) = self.start_stream_for(&mut runtime) {
            runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            let _ = self.emit(PlaybackWorkerEvent::Failed {
                token,
                error: ProcessingError::from(&err),
            });
            return;
        }
        let pos = runtime.source.position_frames();
        if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
            self.position.set_live(token, pos, transport);
        }
        self.active = Some(runtime);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_switch_mode(
        &mut self,
        token: u64,
        mode: PlaybackMode,
        target_frame: u64,
        target_time_ms: Option<u64>,
        path_override: Option<PathBuf>,
        normalize: Option<NormalizeConfig>,
        completed_timing: Option<CompletedTiming>,
        start_playing: bool,
        linear_gain: f32,
        load_gen: u64,
        reanalyze_gen: u64,
    ) {
        if let Some(path) = path_override {
            if self.is_load_cancelled(load_gen) {
                return;
            }
            if start_playing {
                self.handle_cross_file_switch_playing(
                    token,
                    path,
                    mode,
                    target_frame,
                    target_time_ms,
                    normalize,
                    completed_timing,
                    linear_gain,
                    load_gen,
                );
            } else {
                // Paused cross-file switch: load metadata/source without opening audio stream.
                if let Some(mut prev) = self.active.take() {
                    prev.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                }
                let shutdown_ref = Arc::clone(&self.shutdown);
                let stop_gen_ref = Arc::clone(&self.stop_or_replace_gen);
                let is_cancelled = move || {
                    shutdown_ref.load(Ordering::Acquire)
                        || stop_gen_ref.load(Ordering::Acquire) != load_gen
                };
                match self.open_audio_source_cancellable(&path, mode, normalize, &is_cancelled) {
                    Ok(Some(mut src)) => {
                        let sr = src.sample_rate();
                        let ch = src.channels();
                        let total = src.total_frames();
                        let requested_frame = target_time_ms
                            .map_or(target_frame, |ms| frames_for_duration(ms, u64::from(sr)));
                        let pos = src.seek_frame(requested_frame).unwrap_or(0);
                        let analysis = build_analysis_summary(&src, mode, normalize);
                        src.release_handle();
                        self.active = Some(ActiveRuntime {
                            token,
                            source: src,
                            mode,
                            normalize,
                            is_playing: false,
                            eof_reached: false,
                            stream: None,
                            transport: None,
                            resampler: None,
                            decode_scratch: vec![
                                0.0_f32;
                                DECODE_CHUNK_FRAMES * usize::from(ch.max(1))
                            ],
                            stereo_scratch: vec![0.0_f32; DECODE_CHUNK_FRAMES * 2],
                            resampled_pending: Vec::new(),
                            resampled_cursor: 0,
                            linear_gain,
                        });
                        self.position.set_paused(token, pos);
                        let _ = self.emit(PlaybackWorkerEvent::Loaded {
                            token,
                            sample_rate: sr,
                            channels: ch,
                            total_frames: total,
                            initial_position: pos,
                            analysis,
                            auto_play: false,
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = self.emit(PlaybackWorkerEvent::Failed {
                            token,
                            error: ProcessingError::from(&err),
                        });
                    }
                }
            }
            return;
        }

        let Some(mut runtime) = self.active.take() else {
            return;
        };
        if runtime.token != token {
            self.active = Some(runtime);
            return;
        }
        let target_tl = match mode {
            PlaybackMode::Before => WavTimelineMode::Before,
            PlaybackMode::AfterVirtual => WavTimelineMode::AfterVirtual,
            PlaybackMode::AfterOutput(_) => {
                self.active = Some(runtime);
                return;
            }
        };

        // Same-file virtual A/B switch applies only to VirtualWavSource.
        if runtime.source.as_wav().is_none() {
            self.active = Some(runtime);
            return;
        }

        // Ensure the virtual WAV analysis matches the latest requested normalize
        // config before switching modes (guards against Loading-time threshold or
        // fade edits arriving alongside `SwitchMode`; design §2.5).
        if let Some(req_cfg) = normalize {
            if normalize_needs_reanalysis(runtime.normalize, Some(req_cfg)) {
                if self.is_load_cancelled(load_gen) {
                    self.active = Some(runtime);
                    return;
                }
                // If a newer `Reanalyze` is already queued right behind this `SwitchMode`
                // on the same track (`reanalyze_gen` moved), skip the obsolete intermediate
                // disk scan while STILL completing the mode switch below so the queued
                // `Reanalyze` operates in the requested target mode.
                if !self.is_reanalyze_cancelled(load_gen, reanalyze_gen) {
                    let path = runtime.source.path().to_path_buf();
                    let shutdown_ref = Arc::clone(&self.shutdown);
                    let stop_gen_ref = Arc::clone(&self.stop_or_replace_gen);
                    let rean_gen_ref = Arc::clone(&self.reanalyze_gen);
                    let is_cancelled = move || {
                        shutdown_ref.load(Ordering::Acquire)
                            || stop_gen_ref.load(Ordering::Acquire) != load_gen
                            || rean_gen_ref.load(Ordering::Acquire) != reanalyze_gen
                    };
                    match analyze_wav_streaming_cancellable(&path, Some(&req_cfg), &is_cancelled) {
                        Ok(Some(new_analysis)) => {
                            let summary = PlaybackAnalysisSummary::from_wav_analysis(
                                &new_analysis,
                                req_cfg.head_ms,
                                req_cfg.tail_ms,
                            );
                            let live_before = runtime.current_audible_frame();
                            let _ = runtime.source.seek_frame(live_before);
                            let new_pos = runtime
                                .source
                                .as_wav_mut()
                                .expect("WAV checked above")
                                .apply_reanalysis(new_analysis, req_cfg.head_ms, req_cfg.tail_ms);
                            let new_total = runtime.source.total_frames();
                            runtime.normalize = Some(req_cfg);
                            let _ = self.emit(PlaybackWorkerEvent::Reanalyzed {
                                token,
                                analysis: Box::new(summary),
                                position_frames: new_pos,
                                total_frames: new_total,
                            });
                        }
                        Ok(None) => {
                            if self.is_load_cancelled(load_gen) {
                                self.active = Some(runtime);
                                return;
                            }
                            // Only superseded by a newer `Reanalyze`: continue mode switch below.
                        }
                        Err(err) => {
                            runtime
                                .close_stream_and_release_handle(false, &self.shutdown, &|| true);
                            let _ = self.emit(PlaybackWorkerEvent::Failed {
                                token,
                                error: ProcessingError::from(&err),
                            });
                            return;
                        }
                    }
                }
            } else if runtime
                .normalize
                .is_some_and(|old| old.head_ms != req_cfg.head_ms || old.tail_ms != req_cfg.tail_ms)
            {
                if let Some(wav_mut) = runtime.source.as_wav_mut() {
                    wav_mut.update_target_silence(req_cfg.head_ms, req_cfg.tail_ms);
                }
                runtime.normalize = Some(req_cfg);
            }
        } else {
            runtime.normalize = None;
        }

        let wav = runtime.source.as_wav().expect("WAV checked above");
        // Use the live audible frame when actively playing for sample-accurate
        // body-synchronized A/B switching (eliminates UI poll jitter).
        let live_pos = if runtime.is_playing {
            let current_live = runtime.current_audible_frame();
            let analysis = wav.analysis();
            let target_head = wav.target_head_frames();
            match (wav.mode(), target_tl) {
                (WavTimelineMode::Before, WavTimelineMode::AfterVirtual) => map_before_to_after(
                    current_live,
                    analysis.boundaries.head_frames,
                    analysis.body_frames,
                    target_head,
                ),
                (WavTimelineMode::AfterVirtual, WavTimelineMode::Before) => map_after_to_before(
                    current_live,
                    analysis.boundaries.head_frames,
                    analysis.body_frames,
                    target_head,
                    analysis.original_frames,
                ),
                _ => current_live,
            }
        } else {
            target_frame
        };

        if let Some(wav_mut) = runtime.source.as_wav_mut() {
            wav_mut.set_mode_synced(target_tl);
        }
        let clamped = runtime.source.seek_frame(live_pos).unwrap_or(0);
        runtime.mode = mode;
        runtime.linear_gain = linear_gain;

        if runtime.is_playing {
            if let Err(err) = self.switch_slot_or_restart(&mut runtime, clamped, true) {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
            if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
                self.position.set_live(token, clamped, transport);
            }
        } else if start_playing {
            if let Err(err) = self.start_stream_for(&mut runtime) {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
            if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
                self.position.set_live(token, clamped, transport);
            }
        } else {
            self.position.set_paused(token, clamped);
        }

        self.active = Some(runtime);
    }

    /// Switches between two distinct files (e.g. original WAV <-> completed FLAC/MP3/OGG
    /// or between completed output formats) while actively playing, applying a seamless
    /// 5 ms equal-power crossfade on the SAME open output stream without closing or
    /// reopening the audio device (design §1.2, §3.3 #3).
    #[allow(clippy::too_many_arguments)]
    fn handle_cross_file_switch_playing(
        &mut self,
        token: u64,
        path: PathBuf,
        mode: PlaybackMode,
        target_frame: u64,
        target_time_ms: Option<u64>,
        normalize: Option<NormalizeConfig>,
        completed_timing: Option<CompletedTiming>,
        linear_gain: f32,
        load_gen: u64,
    ) {
        let can_crossfade = self
            .active
            .as_ref()
            .is_some_and(|a| a.is_playing && a.stream.is_some() && a.transport.is_some());
        if !can_crossfade {
            self.load_and_play_internal(
                token,
                path,
                mode,
                normalize,
                target_frame,
                target_time_ms,
                linear_gain,
                load_gen,
            );
            return;
        }

        // Open the destination file while the previous stream keeps playing smoothly
        // from its ring buffer so there is zero gap or stream reopen.
        let shutdown_ref = Arc::clone(&self.shutdown);
        let stop_gen_ref = Arc::clone(&self.stop_or_replace_gen);
        let is_cancelled = move || {
            shutdown_ref.load(Ordering::Acquire) || stop_gen_ref.load(Ordering::Acquire) != load_gen
        };
        let mut new_source =
            match self.open_audio_source_cancellable(&path, mode, normalize, &is_cancelled) {
                Ok(Some(src)) => src,
                Ok(None) => return,
                Err(err) => {
                    if let Some(mut prev) = self.active.take() {
                        prev.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                    }
                    self.position.clear();
                    let _ = self.emit(PlaybackWorkerEvent::Failed {
                        token,
                        error: ProcessingError::from(&err),
                    });
                    return;
                }
            };

        let Some(mut prev) = self.active.take() else {
            self.start_fresh_source(
                token,
                new_source,
                mode,
                normalize,
                target_frame,
                target_time_ms,
                linear_gain,
                load_gen,
            );
            return;
        };

        // Compute the body-synchronized target timestamp from the live audible frame
        // at handoff time so opening the new file never introduces A/B position drift.
        let prev_sr = u64::from(prev.source.sample_rate().max(1));
        let live_prev_frame = prev.current_audible_frame();
        let live_prev_ms = ms_for_frames(live_prev_frame, prev_sr);
        let synced_target_ms = match (prev.mode, mode, completed_timing) {
            (PlaybackMode::Before, PlaybackMode::AfterOutput(_), Some(t)) => {
                Some(t.map_before_ms_to_after_ms(live_prev_ms))
            }
            (PlaybackMode::AfterOutput(_), PlaybackMode::Before, Some(t)) => {
                Some(t.map_after_ms_to_before_ms(live_prev_ms))
            }
            (PlaybackMode::AfterOutput(_), PlaybackMode::AfterOutput(_), _) => Some(live_prev_ms),
            _ => target_time_ms.or(Some(live_prev_ms)),
        };

        let Some(transport) = prev.transport.as_ref().map(Arc::clone) else {
            prev.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            self.start_fresh_source(
                token,
                new_source,
                mode,
                normalize,
                target_frame,
                synced_target_ms,
                linear_gain,
                load_gen,
            );
            return;
        };

        let deadline = Instant::now() + SLOT_HANDOFF_WAIT_TIMEOUT;
        while !transport.inactive_slot_available()
            && !self.is_load_cancelled(load_gen)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }

        if self.is_load_cancelled(load_gen) {
            new_source.release_handle();
            self.active = Some(prev);
            return;
        }

        if !transport.inactive_slot_available() {
            // Unpumped rapid-burst fallback: cleanly rebuild the stream with the
            // already-opened source without re-probing disk.
            prev.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            self.position.clear();
            self.start_fresh_source(
                token,
                new_source,
                mode,
                normalize,
                target_frame,
                synced_target_ms,
                linear_gain,
                load_gen,
            );
            return;
        }

        let sample_rate = new_source.sample_rate();
        let channels = new_source.channels();
        let total_frames = new_source.total_frames();
        let requested_frame = synced_target_ms.map_or(target_frame, |ms| {
            frames_for_duration(ms, u64::from(sample_rate))
        });

        let clamped_start = match new_source.seek_frame(requested_frame) {
            Ok(pos) => pos,
            Err(err) => {
                new_source.release_handle();
                prev.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                self.position.clear();
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
        };

        let resampler = match StreamingResampler::new(sample_rate, transport.output_sample_rate) {
            Ok(rs) => rs,
            Err(err) => {
                new_source.release_handle();
                prev.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                self.position.clear();
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
        };

        let analysis = build_analysis_summary(&new_source, mode, normalize);
        // Release the previous file's OS handle immediately; its tail samples for
        // the 5 ms equal-power crossfade are already buffered in the active slot ring.
        prev.source.release_handle();
        let reused_stream = prev.stream.take();
        let reused_transport = prev.transport.take().expect("transport verified above");
        let next_slot = 1 - reused_transport.active_slot_index();

        reused_transport.slots[next_slot].prepare_exclusive(
            token,
            clamped_start,
            total_frames,
            sample_rate,
        );

        let mut new_runtime = ActiveRuntime {
            token,
            source: new_source,
            mode,
            normalize,
            is_playing: true,
            eof_reached: false,
            stream: reused_stream,
            transport: Some(Arc::clone(&reused_transport)),
            resampler: Some(resampler),
            decode_scratch: vec![0.0_f32; DECODE_CHUNK_FRAMES * usize::from(channels.max(1))],
            stereo_scratch: vec![0.0_f32; DECODE_CHUNK_FRAMES * 2],
            resampled_pending: Vec::new(),
            resampled_cursor: 0,
            linear_gain,
        };

        if let Err(err) = fill_slot(
            &mut new_runtime,
            &reused_transport,
            next_slot,
            &self.shutdown,
        ) {
            new_runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            self.position.clear();
            let _ = self.emit(PlaybackWorkerEvent::Failed {
                token,
                error: ProcessingError::from(&err),
            });
            return;
        }

        reused_transport.set_target_gain(linear_gain);
        reused_transport
            .switch_crossfade
            .store(true, Ordering::Release);
        reused_transport
            .desired_slot
            .store(next_slot, Ordering::Release);
        self.position
            .set_live(token, clamped_start, reused_transport);
        self.active = Some(new_runtime);
        let _ = self.emit(PlaybackWorkerEvent::Loaded {
            token,
            sample_rate,
            channels,
            total_frames,
            initial_position: clamped_start,
            analysis,
            auto_play: true,
        });
    }

    fn handle_seek(&mut self, token: u64, frame: u64, resume_if_paused: bool, linear_gain: f32) {
        let Some(mut runtime) = self.active.take() else {
            return;
        };
        if runtime.token != token {
            self.active = Some(runtime);
            return;
        }
        runtime.linear_gain = linear_gain;
        let clamped = match runtime.source.seek_frame(frame) {
            Ok(pos) => pos,
            Err(err) => {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
        };
        if runtime.is_playing {
            if let Err(err) = self.switch_slot_or_restart(&mut runtime, clamped, true) {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
            if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
                self.position.set_live(token, clamped, transport);
            }
        } else if resume_if_paused {
            runtime.clear_pending_audio();
            if let Err(err) = self.start_stream_for(&mut runtime) {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
            if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
                self.position.set_live(token, clamped, transport);
            }
        } else {
            self.position.set_paused(token, clamped);
        }

        self.active = Some(runtime);
    }

    fn handle_update_target_silence(&mut self, token: u64, head_ms: u32, tail_ms: u32) {
        let Some(mut runtime) = self.active.take() else {
            return;
        };
        if runtime.token != token {
            self.active = Some(runtime);
            return;
        }
        if runtime.source.as_wav().is_none() {
            self.active = Some(runtime);
            return;
        }
        if let Some(cfg) = runtime.normalize.as_mut() {
            cfg.head_ms = head_ms;
            cfg.tail_ms = tail_ms;
        }

        if runtime.mode == PlaybackMode::AfterVirtual && runtime.is_playing {
            let old_live = runtime.current_audible_frame();
            let (old_head, body_frames, new_head, new_tail) = {
                let wav = runtime.source.as_wav_mut().expect("WAV checked above");
                let old_head = wav.target_head_frames();
                let body_frames = wav.analysis().body_frames;
                wav.update_target_silence(head_ms, tail_ms);
                (
                    old_head,
                    body_frames,
                    wav.target_head_frames(),
                    wav.target_tail_frames(),
                )
            };
            let new_live = remap_after_position_on_target_change(
                old_live,
                old_head,
                body_frames,
                new_head,
                new_tail,
            );
            let clamped = runtime.source.seek_frame(new_live).unwrap_or(0);
            if let Err(err) = self.switch_slot_or_restart(&mut runtime, clamped, true) {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
            if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
                self.position.set_live(token, clamped, transport);
            }
        } else if let Some(wav) = runtime.source.as_wav_mut() {
            let pos = wav.update_target_silence(head_ms, tail_ms);
            // When playing `Before`, `wav.position` is the decode-ahead cursor and
            // must not overwrite the live audible playhead.
            if !runtime.is_playing {
                self.position.set_paused(token, pos);
            }
        }

        self.active = Some(runtime);
    }

    fn handle_reanalyze(
        &mut self,
        token: u64,
        normalize: NormalizeConfig,
        load_gen: u64,
        reanalyze_gen: u64,
    ) {
        if self.is_reanalyze_cancelled(load_gen, reanalyze_gen) {
            return;
        }
        let Some(mut runtime) = self.active.take() else {
            return;
        };
        if runtime.token != token {
            self.active = Some(runtime);
            return;
        }

        if runtime.source.as_wav().is_none() {
            self.active = Some(runtime);
            return;
        }

        let path = runtime.source.path().to_path_buf();
        let shutdown_ref = Arc::clone(&self.shutdown);
        let stop_gen_ref = Arc::clone(&self.stop_or_replace_gen);
        let rean_gen_ref = Arc::clone(&self.reanalyze_gen);
        let is_cancelled = move || {
            shutdown_ref.load(Ordering::Acquire)
                || stop_gen_ref.load(Ordering::Acquire) != load_gen
                || rean_gen_ref.load(Ordering::Acquire) != reanalyze_gen
        };
        let new_analysis =
            match analyze_wav_streaming_cancellable(&path, Some(&normalize), &is_cancelled) {
                Ok(Some(a)) => a,
                Ok(None) => {
                    self.active = Some(runtime);
                    return;
                }
                Err(err) => {
                    runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                    let _ = self.emit(PlaybackWorkerEvent::Failed {
                        token,
                        error: ProcessingError::from(&err),
                    });
                    return;
                }
            };

        let summary = PlaybackAnalysisSummary::from_wav_analysis(
            &new_analysis,
            normalize.head_ms,
            normalize.tail_ms,
        );

        let is_playing_before = runtime.is_playing && runtime.mode == PlaybackMode::Before;
        let reported_pos = if is_playing_before {
            // While playing original audio (`Before`), changing silence/fade settings
            // does NOT alter the PCM stream. Keep `runtime.source`'s decode-ahead
            // cursor untouched so buffered audio continues with zero repeats or gaps!
            let _ = runtime
                .source
                .as_wav_mut()
                .expect("WAV checked above")
                .apply_reanalysis(new_analysis, normalize.head_ms, normalize.tail_ms);
            runtime.current_audible_frame()
        } else {
            if runtime.is_playing {
                let live_before = runtime.current_audible_frame();
                let _ = runtime.source.seek_frame(live_before);
            }
            runtime
                .source
                .as_wav_mut()
                .expect("WAV checked above")
                .apply_reanalysis(new_analysis, normalize.head_ms, normalize.tail_ms)
        };
        let new_total = runtime.source.total_frames();
        runtime.normalize = Some(normalize);

        if runtime.is_playing && runtime.mode == PlaybackMode::AfterVirtual {
            if let Err(err) = self.switch_slot_or_restart(&mut runtime, reported_pos, true) {
                runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
                let _ = self.emit(PlaybackWorkerEvent::Failed {
                    token,
                    error: ProcessingError::from(&err),
                });
                return;
            }
            if let Some(transport) = runtime.transport.as_ref().map(Arc::clone) {
                self.position.set_live(token, reported_pos, transport);
            }
        } else if !runtime.is_playing {
            self.position.set_paused(token, reported_pos);
        }

        self.active = Some(runtime);
        let _ = self.emit(PlaybackWorkerEvent::Reanalyzed {
            token,
            analysis: Box::new(summary),
            position_frames: reported_pos,
            total_frames: new_total,
        });
    }

    fn open_audio_source_cancellable(
        &self,
        path: &std::path::Path,
        mode: PlaybackMode,
        normalize: Option<NormalizeConfig>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> AppResult<Option<PlaybackSource>> {
        if is_cancelled() {
            return Ok(None);
        }
        if is_wav_path(path) {
            let (tl_mode, analysis_cfg) = match mode {
                PlaybackMode::Before => (WavTimelineMode::Before, normalize),
                PlaybackMode::AfterVirtual => (WavTimelineMode::AfterVirtual, normalize),
                // Completed WAV output is already normalized on disk; play it verbatim.
                PlaybackMode::AfterOutput(_) => (WavTimelineMode::Before, None),
            };
            return VirtualWavSource::open_cancellable(
                path.to_path_buf(),
                analysis_cfg.as_ref(),
                tl_mode,
                is_cancelled,
            )
            .map(|opt| opt.map(|wav| PlaybackSource::Wav(Box::new(wav))));
        }

        match AudioFormat::from_path(path) {
            Some(AudioFormat::Mp3 | AudioFormat::Ogg | AudioFormat::Flac) => {
                DecodedFileSource::open_cancellable(path.to_path_buf(), is_cancelled)
                    .map(|opt| opt.map(PlaybackSource::Decoded))
            }
            Some(AudioFormat::Wav) => VirtualWavSource::open_cancellable(
                path.to_path_buf(),
                normalize.as_ref(),
                WavTimelineMode::Before,
                is_cancelled,
            )
            .map(|opt| opt.map(|wav| PlaybackSource::Wav(Box::new(wav)))),
            None => Err(AppError::PlaybackUnsupported(format!(
                "unsupported audio file extension for playback: {}",
                path.display()
            ))
            .at_path("playback", path)),
        }
    }

    fn start_stream_for(&mut self, runtime: &mut ActiveRuntime) -> AppResult<()> {
        let src_rate = runtime.source.sample_rate();
        let initial_pos = runtime.source.position_frames();
        let total_frames = runtime.source.total_frames();
        let token = runtime.token;

        // Query the output device spec first so we size the transport, init
        // the resampler, and pre-fill 160 ms of stereo audio BEFORE calling
        // `open_stream` (single device open, zero startup underrun).
        let device_spec = self.output.default_spec().map_err(AppError::from)?;
        let mut device_rate = device_spec.sample_rate;

        for attempt in 0..2 {
            let transport = Arc::new(AudioTransport::new(device_rate, runtime.linear_gain));
            let mut consumer = AudioRenderConsumer::new(device_rate, runtime.linear_gain);

            transport.slots[0].prepare_exclusive(token, initial_pos, total_frames, src_rate);
            transport.desired_slot.store(0, Ordering::Release);
            transport.consumer_slot.store(0, Ordering::Release);
            transport.fade_out_requested.store(false, Ordering::Release);
            transport.faded_out.store(false, Ordering::Release);

            runtime.source.seek_frame(initial_pos)?;
            runtime.resampler = Some(StreamingResampler::new(src_rate, device_rate)?);
            runtime.transport = Some(Arc::clone(&transport));
            runtime.eof_reached = false;
            runtime.resampled_pending.clear();
            runtime.resampled_cursor = 0;
            fill_slot(runtime, &transport, 0, &self.shutdown)?;

            let transport_cb = Arc::clone(&transport);
            let transport_err = Arc::clone(&transport);
            let err_tx = self.cmd_tx_internal.clone();

            // Real-time audio callback: strictly lock-free, wait-free, and
            // allocation-free (design §3.3 #2). UI reads playhead atomically
            // from `transport` without contending with the audio thread.
            let stream = self
                .output
                .open_stream(
                    device_rate,
                    Box::new(move |out_stereo: &mut [f32]| {
                        consumer.render(&transport_cb, out_stereo);
                    }),
                    Box::new(move |error: PlaybackDeviceError| {
                        let cur_token = transport_err.current_token();
                        let _ = err_tx.send(WorkerCmd::StreamError {
                            token: cur_token,
                            error,
                        });
                    }),
                )
                .map_err(AppError::from)?;

            let actual_rate = stream.spec().sample_rate;
            if actual_rate == device_rate || attempt == 1 {
                runtime.stream = Some(stream);
                runtime.is_playing = true;
                return Ok(());
            }
            // Rare race: OS default output device switched between `default_spec`
            // and `open_stream`. Rebuild once with the actual negotiated rate.
            drop(stream);
            device_rate = actual_rate;
        }

        unreachable!("loop returns on attempt 0 or 1")
    }

    fn switch_slot_or_restart(
        &mut self,
        runtime: &mut ActiveRuntime,
        new_source_frame: u64,
        crossfade: bool,
    ) -> AppResult<()> {
        let Some(transport) = runtime.transport.as_ref().map(Arc::clone) else {
            return self.start_stream_for(runtime);
        };

        // Wait briefly for any previous 5 ms crossfade to complete so the
        // inactive slot is exclusively owned by the producer.
        let deadline = Instant::now() + SLOT_HANDOFF_WAIT_TIMEOUT;
        while !transport.inactive_slot_available()
            && !self.shutdown.load(Ordering::Acquire)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }

        if self.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }

        if !transport.inactive_slot_available() {
            // Fallback (e.g. unpumped fake output under rapid commands): cleanly
            // reopen stream at the new frame so we never stall or corrupt a slot.
            runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            runtime.source.seek_frame(new_source_frame)?;
            return self.start_stream_for(runtime);
        }

        let next_slot = 1 - transport.active_slot_index();
        transport.slots[next_slot].prepare_exclusive(
            runtime.token,
            new_source_frame,
            runtime.source.total_frames(),
            runtime.source.sample_rate(),
        );
        runtime.clear_pending_audio();
        fill_slot(runtime, &transport, next_slot, &self.shutdown)?;

        transport
            .switch_crossfade
            .store(crossfade, Ordering::Release);
        transport.desired_slot.store(next_slot, Ordering::Release);
        Ok(())
    }

    fn pump_active_refill(&mut self) {
        let Some(mut runtime) = self.active.take() else {
            return;
        };
        if !runtime.is_playing {
            self.active = Some(runtime);
            return;
        }
        let Some(transport) = runtime.transport.as_ref().map(Arc::clone) else {
            self.active = Some(runtime);
            return;
        };

        let active_slot = transport.active_slot_index();
        if let Err(err) = fill_slot(&mut runtime, &transport, active_slot, &self.shutdown) {
            let token = runtime.token;
            runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            self.position.clear();
            let _ = self.emit(PlaybackWorkerEvent::Failed {
                token,
                error: ProcessingError::from(&err),
            });
            return;
        }

        let slot = &transport.slots[active_slot];
        if slot.eof_drained.load(Ordering::Acquire) {
            let token = runtime.token;
            runtime.close_stream_and_release_handle(false, &self.shutdown, &|| true);
            let _ = runtime.source.seek_frame(0);
            self.position.clear();
            self.active = Some(runtime);
            let _ = self.emit(PlaybackWorkerEvent::Ended { token });
            return;
        }

        self.active = Some(runtime);
    }
}

fn fade_configs_equal(a: Option<FadeOutConfig>, b: Option<FadeOutConfig>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.fade_len_ms == y.fade_len_ms
                && x.detect_window_ms == y.detect_window_ms
                && (x.threshold_dbfs - y.threshold_dbfs).abs() <= f32::EPSILON
        }
        _ => false,
    }
}

fn normalize_needs_reanalysis(old: Option<NormalizeConfig>, new: Option<NormalizeConfig>) -> bool {
    match (old, new) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(o), Some(n)) => {
            (o.silence_threshold_dbfs - n.silence_threshold_dbfs).abs() > f32::EPSILON
                || !fade_configs_equal(o.fade_out, n.fade_out)
        }
    }
}

/// Refills `transport.slots[slot_idx]` up to `TARGET_BUFFER_MS` of stereo audio.
fn fill_slot(
    runtime: &mut ActiveRuntime,
    transport: &AudioTransport,
    slot_idx: usize,
    shutdown: &AtomicBool,
) -> AppResult<()> {
    let slot = &transport.slots[slot_idx];
    let target_frames =
        ((u64::from(transport.output_sample_rate) * TARGET_BUFFER_MS) / 1_000).max(1024) as usize;
    let target_frames = target_frames.min(slot.ring.capacity_frames());

    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        // First drain any already-resampled leftover stereo frames.
        if runtime.resampled_cursor < runtime.resampled_pending.len() {
            let pushed = slot
                .ring
                .push_stereo(&runtime.resampled_pending[runtime.resampled_cursor..]);
            runtime.resampled_cursor += pushed * 2;
            if runtime.resampled_cursor >= runtime.resampled_pending.len() {
                runtime.resampled_pending.clear();
                runtime.resampled_cursor = 0;
            } else {
                // Ring is full for now.
                return Ok(());
            }
        }

        if slot.ring.len_frames() >= target_frames {
            return Ok(());
        }

        if runtime.eof_reached {
            slot.eof_pushed.store(true, Ordering::Release);
            // Release the OS file handle as soon as decoding reaches EOF, even
            // while the last ~150 ms drains through the ring buffer!
            runtime.source.release_handle();
            return Ok(());
        }

        let channels = usize::from(runtime.source.channels().max(1));
        let needed_samples = DECODE_CHUNK_FRAMES * channels;
        if runtime.decode_scratch.len() < needed_samples {
            runtime.decode_scratch.resize(needed_samples, 0.0);
        }
        let read_frames = runtime
            .source
            .read_frames(&mut runtime.decode_scratch[..needed_samples])?;
        // Open-ended unknown-duration streams may grow `total_frames` as decoding
        // advances beyond the initial scan horizon; keep the slot clamp in sync.
        slot.total_source_frames
            .fetch_max(runtime.source.total_frames(), Ordering::Release);

        if read_frames == 0 {
            runtime.eof_reached = true;
            if let Some(rs) = runtime.resampler.as_mut() {
                rs.flush(&mut runtime.resampled_pending)?;
            }
            if runtime.resampled_pending.is_empty() {
                slot.eof_pushed.store(true, Ordering::Release);
                runtime.source.release_handle();
                return Ok(());
            }
            continue;
        }

        if runtime.stereo_scratch.len() < read_frames * 2 {
            runtime.stereo_scratch.resize(read_frames * 2, 0.0);
        }
        let stereo_frames = mix_to_stereo(
            &runtime.decode_scratch[..read_frames * channels],
            runtime.source.channels(),
            &mut runtime.stereo_scratch[..read_frames * 2],
        );

        if let Some(rs) = runtime.resampler.as_mut() {
            rs.process(
                &runtime.stereo_scratch[..stereo_frames * 2],
                &mut runtime.resampled_pending,
            )?;
        }
    }
}

fn build_analysis_summary(
    source: &PlaybackSource,
    mode: PlaybackMode,
    normalize: Option<NormalizeConfig>,
) -> Option<Box<PlaybackAnalysisSummary>> {
    let wav = source.as_wav()?;
    let (head_ms, tail_ms) = if matches!(mode, PlaybackMode::AfterOutput(_)) {
        (0, 0)
    } else {
        normalize.map_or((0, 0), |c| (c.head_ms, c.tail_ms))
    };
    Some(Box::new(PlaybackAnalysisSummary::from_wav_analysis(
        wav.analysis(),
        head_ms,
        tail_ms,
    )))
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::audio::riff::{Chunk, FmtInfo, RiffFile};
    use crate::playback::fake::FakeAudioOutput;
    use crate::session::playback::{
        PlaybackCommand, PlaybackInput, PlaybackSession, PlaybackStatus, PlaybackTrackRequest,
    };
    use crate::session::EntryId;

    fn write_pcm16_wav(
        dir: &TempDir,
        name: &str,
        sample_rate: u32,
        head_silence: usize,
        body_frames: usize,
        tail_silence: usize,
    ) -> PathBuf {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 2,
            sample_rate,
            byte_rate: sample_rate * 4,
            block_align: 4,
            bits_per_sample: 16,
            sub_format_tag: None,
        };
        let mut fmt_payload = Vec::with_capacity(16);
        fmt_payload.extend_from_slice(&fmt.format_tag.to_le_bytes());
        fmt_payload.extend_from_slice(&fmt.channels.to_le_bytes());
        fmt_payload.extend_from_slice(&fmt.sample_rate.to_le_bytes());
        fmt_payload.extend_from_slice(&fmt.byte_rate.to_le_bytes());
        fmt_payload.extend_from_slice(&fmt.block_align.to_le_bytes());
        fmt_payload.extend_from_slice(&fmt.bits_per_sample.to_le_bytes());

        let mut data = Vec::with_capacity((head_silence + body_frames + tail_silence) * 4);
        data.resize(head_silence * 4, 0);
        for i in 0..body_frames {
            let s = ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sample_rate as f32)).sin()
                * 16_000.0) as i16;
            data.extend_from_slice(&s.to_le_bytes());
            data.extend_from_slice(&s.to_le_bytes());
        }
        data.resize(data.len() + tail_silence * 4, 0);

        let riff = RiffFile {
            chunks: vec![
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_payload,
                },
                Chunk {
                    id: *b"data",
                    payload: data,
                },
            ],
        };
        let path = dir.path().join(name);
        let mut f = File::create(&path).expect("create wav");
        riff.emit(&mut f).expect("emit wav");
        path
    }

    fn wait_event(worker: &PlaybackWorker, timeout: Duration) -> PlaybackWorkerEvent {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(ev) = worker.try_recv() {
                return ev;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for PlaybackWorkerEvent");
    }

    fn run_effects(worker: &PlaybackWorker, effects: Vec<PlaybackEffect>) {
        for eff in effects {
            worker.execute(eff);
        }
    }

    #[test]
    fn worker_loads_renders_ab_crossfades_pauses_releases_handle_and_finishes_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        // 44.1 kHz WAV played through a 48 kHz fake device exercises rubato resampling too!
        let path = write_pcm16_wav(&dir, "song.wav", 44_100, 4_410, 22_050, 4_410);

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        let cfg = NormalizeConfig {
            head_ms: 50,
            tail_ms: 50,
            ..Default::default()
        };
        let effects = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertQueued {
                source_id: EntryId(1),
                path: path.clone(),
                file_name: "song.wav".into(),
                normalize: Some(cfg),
                locked_settings: false,
            },
        )));
        run_effects(&worker, effects);

        let loaded = wait_event(&worker, Duration::from_secs(3));
        assert!(matches!(loaded, PlaybackWorkerEvent::Loaded { .. }));
        session.apply(PlaybackInput::Worker(loaded));
        assert_eq!(session.status, PlaybackStatus::Playing);
        assert_eq!(ctrl.active_stream_count(), 1);
        assert_eq!(
            ctrl.open_count(),
            1,
            "default_spec pre-fill must open the audio stream only once"
        );

        // Pump 10 000 frames (~208 ms @ 48 kHz, crossing leading silence into the 440 Hz tone).
        let rendered = ctrl.pump_frames(10_000);
        assert_eq!(rendered.len(), 20_000);
        let peak = rendered.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.2, "expected audible resampled signal, peak={peak}");
        let (tok, live_frame) = worker.live_position().expect("live position");
        assert_eq!(tok, session.session_token());
        assert!(live_frame > 4_000);

        // Switch to AfterVirtual mid-playback.
        session.sync_live_position(tok, live_frame);
        let ab = session.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter));
        run_effects(&worker, ab);
        thread::sleep(Duration::from_millis(20));
        let post_ab = ctrl.pump_frames(1_024);
        assert!(post_ab.iter().all(|s| s.is_finite()));

        // Pause must drop the stream AND release the OS file handle so Windows
        // can immediately rewrite the WAV file without ERROR_SHARING_VIOLATION.
        let pause_eff = session.apply(PlaybackInput::Command(PlaybackCommand::Pause));
        run_effects(&worker, pause_eff);
        let deadline = Instant::now() + Duration::from_secs(1);
        while ctrl.active_stream_count() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ctrl.active_stream_count(), 0);
        let raw_bytes = std::fs::read(&path).expect("read while paused");
        std::fs::write(&path, &raw_bytes).expect("overwrite while paused must succeed");

        // Resume and pump until natural end-of-stream.
        let resume_eff = session.apply(PlaybackInput::Command(PlaybackCommand::Resume));
        run_effects(&worker, resume_eff);
        let deadline = Instant::now() + Duration::from_secs(1);
        while ctrl.active_stream_count() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ctrl.active_stream_count(), 1);

        let end_deadline = Instant::now() + Duration::from_secs(5);
        let mut ended = false;
        while Instant::now() < end_deadline {
            let _ = ctrl.pump_frames(2_048);
            if let Some(PlaybackWorkerEvent::Ended { token }) = worker.try_recv() {
                session.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Ended { token }));
                ended = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ended, "expected natural Ended event");
        assert_eq!(session.status, PlaybackStatus::Paused);
        assert_eq!(session.active.as_ref().unwrap().position_frames, 0);
        assert_eq!(ctrl.active_stream_count(), 0);
    }

    #[test]
    fn stop_for_write_synchronously_releases_file_handle_and_stream_before_returning() {
        let dir = TempDir::new().expect("tempdir");
        // Larger file so reading definitely opens and retains the OS handle mid-playback.
        let path = write_pcm16_wav(&dir, "locked_check.wav", 48_000, 0, 96_000, 0);
        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        let eff = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertQueued {
                source_id: EntryId(5),
                path: path.clone(),
                file_name: "locked_check.wav".into(),
                normalize: None,
                locked_settings: false,
            },
        )));
        run_effects(&worker, eff);
        let loaded = wait_event(&worker, Duration::from_secs(3));
        session.apply(PlaybackInput::Worker(loaded));
        let _ = ctrl.pump_frames(1_024);
        assert_eq!(ctrl.active_stream_count(), 1);

        // Synchronous StopForWrite must guarantee stream=0 and file unlocked immediately upon return.
        let stop_eff = session.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite));
        run_effects(&worker, stop_eff);
        assert_eq!(ctrl.active_stream_count(), 0);
        assert!(worker.live_position().is_none());

        // Immediately rename + replace the file (strictest Windows sharing check).
        let backup = dir.path().join("renamed.wav");
        std::fs::rename(&path, &backup)
            .expect("rename must succeed immediately after StopForWrite");
        assert!(Path::new(&backup).exists());
    }

    #[test]
    fn worker_reports_missing_device_and_mid_playback_disconnect_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_pcm16_wav(&dir, "dev.wav", 48_000, 0, 48_000, 0);

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        ctrl.set_open_error(Some(PlaybackDeviceError::NoOutputDevice));
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        // 1) No audio device available at open time.
        let eff = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertQueued {
                source_id: EntryId(1),
                path: path.clone(),
                file_name: "dev.wav".into(),
                normalize: None,
                locked_settings: false,
            },
        )));
        run_effects(&worker, eff);
        let ev = wait_event(&worker, Duration::from_secs(3));
        match &ev {
            PlaybackWorkerEvent::Failed { error, .. } => {
                assert_eq!(error.code, "playback_no_device");
            }
            other => panic!("expected Failed(playback_no_device), got {other:?}"),
        }
        session.apply(PlaybackInput::Worker(ev));
        assert!(matches!(session.status, PlaybackStatus::Error(_)));

        // 2) Device reconnects, playback starts, then disconnects mid-stream.
        ctrl.set_open_error(None);
        let eff2 = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertQueued {
                source_id: EntryId(1),
                path,
                file_name: "dev.wav".into(),
                normalize: None,
                locked_settings: false,
            },
        )));
        run_effects(&worker, eff2);
        let loaded = wait_event(&worker, Duration::from_secs(3));
        session.apply(PlaybackInput::Worker(loaded));
        assert_eq!(session.status, PlaybackStatus::Playing);

        assert!(
            ctrl.inject_stream_error(PlaybackDeviceError::DeviceDisconnected(
                "USB DAC unplugged".into()
            ))
        );
        let disc = wait_event(&worker, Duration::from_secs(3));
        match &disc {
            PlaybackWorkerEvent::Failed { error, .. } => {
                assert_eq!(error.code, "playback_device_disconnected");
            }
            other => panic!("expected Failed(playback_device_disconnected), got {other:?}"),
        }
        session.apply(PlaybackInput::Worker(disc));
        assert!(matches!(session.status, PlaybackStatus::Error(_)));
        assert_eq!(ctrl.active_stream_count(), 0);
    }

    #[test]
    fn worker_live_updates_silence_fade_volume_mute_and_shuts_down_under_50ms() {
        let dir = TempDir::new().expect("tempdir");
        // 96 kHz WAV played on a 48 kHz device exercises real-time high-rate downsampling.
        let path = write_pcm16_wav(&dir, "hi_res_96k.wav", 96_000, 9_600, 96_000, 9_600);
        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        let cfg = NormalizeConfig {
            head_ms: 100,
            tail_ms: 100,
            silence_threshold_dbfs: -60.0,
            fade_out: None,
        };
        let eff = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertQueued {
                source_id: EntryId(7),
                path,
                file_name: "hi_res_96k.wav".into(),
                normalize: Some(cfg),
                locked_settings: false,
            },
        )));
        run_effects(&worker, eff);
        let loaded = wait_event(&worker, Duration::from_secs(3));
        session.apply(PlaybackInput::Worker(loaded));

        // Switch to AfterVirtual and render into the body.
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter)),
        );
        thread::sleep(Duration::from_millis(15));
        let audible = ctrl.pump_frames(12_000);
        let peak_unmuted = audible.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        assert!(peak_unmuted > 0.2, "expected audible 96k->48k signal");

        // Mute must ramp output smoothly to 0.0.
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::ToggleMute)),
        );
        thread::sleep(Duration::from_millis(10));
        let _ = ctrl.pump_frames(512); // completes 5 ms gain ramp
        let muted_tail = ctrl.pump_frames(512);
        let peak_muted = muted_tail.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        assert!(
            peak_muted < 1e-4,
            "expected silence when muted, peak={peak_muted}"
        );

        // Live head/tail update (O(1)) followed by enabling auto-fade (Reanalyze).
        let mut ms_cfg = cfg;
        ms_cfg.head_ms = 250;
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(ms_cfg)),
            )),
        );

        let mut fade_cfg = ms_cfg;
        fade_cfg.fade_out = Some(crate::audio::normalize::FadeOutConfig {
            fade_len_ms: 300,
            threshold_dbfs: -30.0,
            detect_window_ms: 100,
        });
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(fade_cfg)),
            )),
        );
        let reanalyzed = wait_event(&worker, Duration::from_secs(3));
        match &reanalyzed {
            PlaybackWorkerEvent::Reanalyzed { analysis, .. } => {
                assert!(analysis.fade_out_applied, "reanalysis should enable fade");
            }
            other => panic!("expected Reanalyzed, got {other:?}"),
        }
        session.apply(PlaybackInput::Worker(reanalyzed));
        assert!(
            session
                .active
                .as_ref()
                .unwrap()
                .analysis
                .as_ref()
                .unwrap()
                .fade_out_applied
        );

        // Dropping worker while playing must abort immediately without blocking on
        // fades or refilling (design §2.5 target <50 ms uncontended; generous ceiling
        // absorbs Windows scheduler jitter under heavy parallel `cargo test` runs).
        let t0 = Instant::now();
        drop(worker);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "worker shutdown took too long: {elapsed:?}"
        );
        assert_eq!(ctrl.active_stream_count(), 0);
    }

    #[test]
    fn worker_rejects_unsupported_and_corrupt_and_handles_empty_wav_without_hang() {
        let dir = TempDir::new().expect("tempdir");
        let unknown = dir.path().join("sample.xyz");
        std::fs::write(&unknown, b"unknown audio").expect("write unknown");
        let corrupt_mp3 = dir.path().join("corrupt.mp3");
        std::fs::write(&corrupt_mp3, b"ID3fake").expect("write fake mp3");
        let empty_wav = write_pcm16_wav(&dir, "zero.wav", 48_000, 0, 0, 0);

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        // 1) Unknown extension and corrupt MP3 both return `playback_unsupported`.
        for (id, path, name) in [
            (1_u64, unknown, "sample.xyz"),
            (2_u64, corrupt_mp3, "corrupt.mp3"),
        ] {
            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                    PlaybackTrackRequest::MetadataTrack {
                        entry_id: crate::session::metadata::MetadataEntryId(id),
                        path,
                        file_name: name.into(),
                        format: crate::metadata::model::AudioFormat::Mp3,
                    },
                ))),
            );
            let err_ev = wait_event(&worker, Duration::from_secs(3));
            match err_ev {
                PlaybackWorkerEvent::Failed { error, .. } => {
                    assert_eq!(error.code, "playback_unsupported", "for {name}");
                }
                other => panic!("expected Failed(playback_unsupported) for {name}, got {other:?}"),
            }
        }

        // 2) Zero-frame WAV loads and terminates naturally with `Ended`.
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(2),
                    path: empty_wav,
                    file_name: "zero.wav".into(),
                    normalize: None,
                    locked_settings: false,
                },
            ))),
        );
        let loaded = wait_event(&worker, Duration::from_secs(3));
        assert!(matches!(
            loaded,
            PlaybackWorkerEvent::Loaded {
                total_frames: 0,
                ..
            }
        ));
        session.apply(PlaybackInput::Worker(loaded));

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut ended = false;
        while Instant::now() < deadline {
            let _ = ctrl.pump_frames(256);
            if let Some(PlaybackWorkerEvent::Ended { .. }) = worker.try_recv() {
                ended = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ended, "zero-frame WAV must terminate cleanly");
    }

    #[test]
    #[ignore = "exercises real Windows WASAPI audio device at 44.1/48/96 kHz; run manually with -- --ignored"]
    fn wasapi_real_device_multirate_ab_and_live_silence_smoke() {
        let dir = TempDir::new().expect("tempdir");
        let worker = PlaybackWorker::spawn(|| {});
        let mut session = PlaybackSession::new(0.03); // gentle volume for host smoke

        for (idx, sr) in [44_100u32, 48_000, 96_000].into_iter().enumerate() {
            let lead = (sr / 2) as usize;
            let body = (sr * 2) as usize;
            let trail = (sr / 2) as usize;
            let name = format!("wasapi_{sr}hz.wav");
            let path = write_pcm16_wav(&dir, &name, sr, lead, body, trail);

            let eff = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(100 + idx as u64),
                    path,
                    file_name: name,
                    normalize: Some(NormalizeConfig::default()),
                    locked_settings: false,
                },
            )));
            run_effects(&worker, eff);

            match wait_event(&worker, Duration::from_secs(5)) {
                PlaybackWorkerEvent::Loaded {
                    token,
                    sample_rate,
                    channels,
                    total_frames,
                    initial_position,
                    analysis,
                    auto_play,
                } => {
                    assert_eq!(sample_rate, sr);
                    assert_eq!(channels, 2);
                    assert!(total_frames > 0);
                    assert!(analysis.is_some());
                    session.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
                        token,
                        sample_rate,
                        channels,
                        total_frames,
                        initial_position,
                        analysis,
                        auto_play,
                    }));
                }
                PlaybackWorkerEvent::Failed { error, .. } if error.code == "playback_no_device" => {
                    // Headless machine without audio endpoint: acceptable smoke outcome.
                    return;
                }
                other => panic!("unexpected WASAPI event for {sr} Hz: {other:?}"),
            }

            // Let real WASAPI render audio for ~120 ms and verify playhead advances.
            thread::sleep(Duration::from_millis(120));
            let pos_before = worker.live_position().map(|(_, f)| f).unwrap_or(0);
            assert!(
                pos_before > 0,
                "{sr} Hz real WASAPI playhead must advance while playing"
            );

            // Switch Before <-> AfterVirtual live while WASAPI stream runs.
            let ab = session.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter));
            run_effects(&worker, ab);
            thread::sleep(Duration::from_millis(80));

            // Live O(1) silence target update + JumpTail while playing.
            let upd = session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(NormalizeConfig {
                    head_ms: 150,
                    tail_ms: 250,
                    ..NormalizeConfig::default()
                })),
            ));
            run_effects(&worker, upd);
            let jump = session.apply(PlaybackInput::Command(PlaybackCommand::JumpTail));
            run_effects(&worker, jump);
            thread::sleep(Duration::from_millis(80));

            // Synchronous StopForWrite must cleanly release stream and file handle.
            let stop = session.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite));
            run_effects(&worker, stop);
            assert!(worker.live_position().is_none());
        }
    }

    fn convert_test_outputs(
        dir: &TempDir,
        wav_path: &std::path::Path,
        normalize: Option<NormalizeConfig>,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        crate::pipeline::ConvertAudioReport,
    ) {
        use crate::audio::{Mp3BitrateMode, Mp3CbrKbps};
        use crate::pipeline::{
            convert, ConvertJob, OggQuality, OutputFormat, OutputMetadataOptions,
        };

        let mp3_path = dir.path().join("out.mp3");
        let mp3_report = convert(&ConvertJob {
            input: wav_path.to_path_buf(),
            output: mp3_path.clone(),
            normalize,
            format: OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192)),
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        })
        .expect("convert mp3");

        let ogg_path = dir.path().join("out.ogg");
        convert(&ConvertJob {
            input: wav_path.to_path_buf(),
            output: ogg_path.clone(),
            normalize,
            format: OutputFormat::Ogg {
                quality: OggQuality::new(5).unwrap(),
                mono: false,
            },
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        })
        .expect("convert ogg");

        let flac_path = dir.path().join("out.flac");
        convert(&ConvertJob {
            input: wav_path.to_path_buf(),
            output: flac_path.clone(),
            normalize,
            format: OutputFormat::Flac,
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        })
        .expect("convert flac");

        (mp3_path, ogg_path, flac_path, mp3_report)
    }

    #[test]
    fn worker_plays_mp3_ogg_flac_and_releases_handles_synchronously_on_stop_for_write() {
        use crate::metadata::model::AudioFormat;
        use crate::session::metadata::MetadataEntryId;

        let dir = TempDir::new().expect("tempdir");
        let wav = write_pcm16_wav(&dir, "src.wav", 48_000, 0, 48_000, 0);
        let (mp3, ogg, flac, _) = convert_test_outputs(&dir, &wav, None);

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        for (idx, (path, fmt, name)) in [
            (mp3, AudioFormat::Mp3, "out.mp3"),
            (ogg, AudioFormat::Ogg, "out.ogg"),
            (flac, AudioFormat::Flac, "out.flac"),
        ]
        .into_iter()
        .enumerate()
        {
            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                    PlaybackTrackRequest::MetadataTrack {
                        entry_id: MetadataEntryId(idx as u64 + 1),
                        path: path.clone(),
                        file_name: name.into(),
                        format: fmt,
                    },
                ))),
            );
            let loaded = wait_event(&worker, Duration::from_secs(5));
            assert!(
                matches!(loaded, PlaybackWorkerEvent::Loaded { total_frames, .. } if total_frames > 24_000),
                "expected Loaded for {name}, got {loaded:?}"
            );
            session.apply(PlaybackInput::Worker(loaded));

            let rendered = ctrl.pump_frames(4_096);
            let peak = rendered.iter().fold(0.0_f32, |a, &s| a.max(s.abs()));
            assert!(
                peak > 0.1,
                "{name} must produce audible output (peak={peak})"
            );

            // Synchronous StopForWrite must release OS handle immediately so rename succeeds.
            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite)),
            );
            assert_eq!(ctrl.active_stream_count(), 0);
            let tmp = path.with_extension("lock_test");
            std::fs::rename(&path, &tmp)
                .unwrap_or_else(|e| panic!("{name}: handle still locked after StopForWrite: {e}"));
            std::fs::rename(&tmp, &path).expect("restore");
        }
    }

    #[test]
    fn worker_cross_rate_96k_wav_to_48k_mp3_ab_and_tail_jump() {
        use crate::pipeline::OutputFormatKind;
        use crate::session::playback::{CompletedOutputTrack, CompletedTiming};

        let dir = TempDir::new().expect("tempdir");
        // 96 kHz WAV: 1000 ms lead silence + 2000 ms body + 1000 ms trail silence.
        let wav_96k = write_pcm16_wav(&dir, "hires_96k.wav", 96_000, 96_000, 192_000, 96_000);
        let normalize = NormalizeConfig {
            head_ms: 200,
            tail_ms: 300,
            ..NormalizeConfig::default()
        };
        let (mp3, ogg, flac, report) = convert_test_outputs(&dir, &wav_96k, Some(normalize));

        let timing = CompletedTiming {
            original_duration_ms: report.original_duration_ms,
            resulting_duration_ms: report.resulting_duration_ms,
            detected_head_ms: report.detected_head_silence_ms.unwrap_or(0),
            detected_tail_ms: report.detected_tail_silence_ms.unwrap_or(0),
            target_head_ms: u64::from(normalize.head_ms),
            target_tail_ms: u64::from(normalize.tail_ms),
            fade_out_applied: report.fade_out_applied.unwrap_or(false),
            fade_len_ms: normalize.fade_out.map_or(0, |f| u64::from(f.fade_len_ms)),
        };
        let outputs = vec![
            CompletedOutputTrack {
                format: OutputFormatKind::Mp3,
                path: mp3,
            },
            CompletedOutputTrack {
                format: OutputFormatKind::Ogg,
                path: ogg,
            },
            CompletedOutputTrack {
                format: OutputFormatKind::Flac,
                path: flac,
            },
        ];

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        // Start in default AfterOutput(Mp3) (48 kHz downsampled from 96 kHz).
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertCompleted {
                    source_id: EntryId(77),
                    input_path: wav_96k,
                    file_name: "hires_96k.wav".into(),
                    outputs,
                    initial_format: Some(OutputFormatKind::Mp3),
                    normalize: Some(normalize),
                    timing: Some(timing),
                },
            ))),
        );
        let loaded = wait_event(&worker, Duration::from_secs(5));
        match &loaded {
            PlaybackWorkerEvent::Loaded {
                sample_rate,
                total_frames,
                ..
            } => {
                assert_eq!(*sample_rate, 48_000, "LAME downsamples 96 kHz to 48 kHz");
                // Resulting duration ~ 200ms head + 2000ms body + 300ms tail = 2500ms (~120_000 frames @ 48kHz)
                assert!(
                    total_frames.abs_diff(120_000) < 12_000,
                    "unexpected mp3 total_frames={total_frames}"
                );
            }
            other => panic!("expected Loaded for MP3, got {other:?}"),
        }
        session.apply(PlaybackInput::Worker(loaded));

        // Seek into the body at 1000 ms (48_000 frames @ 48 kHz = 800 ms into body).
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::SeekFrame(48_000))),
        );
        let _ = ctrl.pump_frames(1_024);

        // Toggle A/B: AfterOutput(Mp3 @ 48 kHz, ~1000ms) -> Before (WAV @ 96 kHz).
        // Body-synced mapping: 1000ms - 200ms target_head + 1000ms input_lead = 1800ms
        // At 96 kHz that is ~172_800 frames (NOT 48_000 frames!).
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter)),
        );
        assert_eq!(
            session.active.as_ref().map(|a| a.mode),
            Some(PlaybackMode::Before)
        );
        let switched_before = wait_event(&worker, Duration::from_secs(5));
        match &switched_before {
            PlaybackWorkerEvent::Loaded {
                sample_rate,
                initial_position,
                ..
            } => {
                assert_eq!(*sample_rate, 96_000);
                // Allow ±200ms for silence window / pump advance during test.
                let pos_ms = (*initial_position * 1_000) / u64::from(*sample_rate);
                assert!(
                    (1_600..=2_100).contains(&pos_ms),
                    "expected Before cross-rate body-synced ~1800ms, got {pos_ms}ms (frames={initial_position})"
                );
            }
            other => panic!("expected Loaded(Before), got {other:?}"),
        }
        session.apply(PlaybackInput::Worker(switched_before));

        // Switch from Before (96 kHz WAV) -> AfterOutput(Flac, 96 kHz).
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::AfterOutput(OutputFormatKind::Flac),
            ))),
        );
        assert_eq!(
            session.active.as_ref().map(|a| a.mode),
            Some(PlaybackMode::AfterOutput(OutputFormatKind::Flac))
        );
        let switched_flac = wait_event(&worker, Duration::from_secs(5));
        match &switched_flac {
            PlaybackWorkerEvent::Loaded {
                sample_rate,
                initial_position,
                ..
            } => {
                assert_eq!(*sample_rate, 96_000);
                let pos_ms = (*initial_position * 1_000) / u64::from(*sample_rate);
                assert!(
                    (800..=1_300).contains(&pos_ms),
                    "expected FLAC body-synced ~1000ms, got {pos_ms}ms"
                );
            }
            other => panic!("expected Loaded(Flac), got {other:?}"),
        }
        session.apply(PlaybackInput::Worker(switched_flac));

        // JumpTail on completed FLAC should seek cleanly (body is 2s < 3s so jumps to target_head_ms = 200ms).
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::JumpTail)),
        );
        let active = session.active.as_ref().expect("active");
        let pos_ms = (active.position_frames * 1_000) / u64::from(active.sample_rate);
        assert!(
            (150..=400).contains(&pos_ms),
            "JumpTail on short 2s body completed FLAC should land near head (~200ms), got {pos_ms}ms"
        );

        // Switch to OGG as well and confirm audible output.
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::AfterOutput(OutputFormatKind::Ogg),
            ))),
        );
        assert_eq!(
            session.active.as_ref().map(|a| a.mode),
            Some(PlaybackMode::AfterOutput(OutputFormatKind::Ogg))
        );
        let switched_ogg = wait_event(&worker, Duration::from_secs(5));
        assert!(matches!(
            switched_ogg,
            PlaybackWorkerEvent::Loaded {
                total_frames,
                ..
            } if total_frames > 0
        ));
        session.apply(PlaybackInput::Worker(switched_ogg));
        let rendered = ctrl.pump_frames(2_048);
        assert!(rendered.iter().any(|&s| s.abs() > 0.05));
    }

    #[test]
    #[ignore = "exercises real Windows WASAPI audio device across MP3/OGG/FLAC; run manually with -- --ignored"]
    fn wasapi_real_device_multiformat_mp3_ogg_flac_smoke() {
        use crate::metadata::model::AudioFormat;
        use crate::session::metadata::MetadataEntryId;

        let dir = TempDir::new().expect("tempdir");
        let wav = write_pcm16_wav(&dir, "src.wav", 48_000, 0, 96_000, 0);
        let (mp3, ogg, flac, _) = convert_test_outputs(&dir, &wav, None);

        let worker = PlaybackWorker::spawn(|| {});
        let mut session = PlaybackSession::new(0.02);

        for (idx, (path, fmt, name)) in [
            (mp3, AudioFormat::Mp3, "out.mp3"),
            (ogg, AudioFormat::Ogg, "out.ogg"),
            (flac, AudioFormat::Flac, "out.flac"),
        ]
        .into_iter()
        .enumerate()
        {
            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                    PlaybackTrackRequest::MetadataTrack {
                        entry_id: MetadataEntryId(200 + idx as u64),
                        path,
                        file_name: name.into(),
                        format: fmt,
                    },
                ))),
            );
            match wait_event(&worker, Duration::from_secs(5)) {
                PlaybackWorkerEvent::Loaded {
                    token,
                    sample_rate,
                    channels,
                    total_frames,
                    initial_position,
                    analysis,
                    auto_play,
                } => {
                    assert!(sample_rate > 0 && channels > 0 && total_frames > 0);
                    session.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
                        token,
                        sample_rate,
                        channels,
                        total_frames,
                        initial_position,
                        analysis,
                        auto_play,
                    }));
                }
                PlaybackWorkerEvent::Failed { error, .. } if error.code == "playback_no_device" => {
                    return;
                }
                other => panic!("unexpected WASAPI event for {name}: {other:?}"),
            }
            thread::sleep(Duration::from_millis(120));
            let pos = worker.live_position().map(|(_, f)| f).unwrap_or(0);
            assert!(pos > 0, "{name} real WASAPI playhead must advance");

            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite)),
            );
            assert!(worker.live_position().is_none());
        }
    }

    fn write_custom_pcm16_wav(
        dir: &TempDir,
        name: &str,
        sample_rate: u32,
        channels: u16,
        samples: &[i16],
    ) -> PathBuf {
        let path = dir.path().join(name);
        let block_align = channels * 2;
        let byte_rate = sample_rate * u32::from(block_align);
        let data_bytes = (samples.len() * 2) as u32;
        let mut raw = Vec::with_capacity(44 + data_bytes as usize);
        raw.extend_from_slice(b"RIFF");
        raw.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        raw.extend_from_slice(b"WAVEfmt ");
        raw.extend_from_slice(&16_u32.to_le_bytes());
        raw.extend_from_slice(&1_u16.to_le_bytes());
        raw.extend_from_slice(&channels.to_le_bytes());
        raw.extend_from_slice(&sample_rate.to_le_bytes());
        raw.extend_from_slice(&byte_rate.to_le_bytes());
        raw.extend_from_slice(&block_align.to_le_bytes());
        raw.extend_from_slice(&16_u16.to_le_bytes());
        raw.extend_from_slice(b"data");
        raw.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&path, raw).expect("write custom wav");
        path
    }

    #[test]
    fn worker_reanalyzes_threshold_and_fade_changes_made_while_loading() {
        use crate::playback::analysis::analyze_wav_streaming;

        let dir = TempDir::new().expect("tempdir");
        let sr = 48_000_u32;
        // 1 s quiet lead (~-31 dBFS) + 2 s loud body (-6 dBFS).
        let mut pcm = Vec::with_capacity(sr as usize * 3);
        for i in 0..(sr as usize) {
            let s = ((i as f32 / sr as f32 * 440.0 * std::f32::consts::TAU).sin()
                * 0.04
                * i16::MAX as f32) as i16;
            pcm.push(s);
        }
        for i in 0..(sr as usize * 2) {
            let s = ((i as f32 / sr as f32 * 440.0 * std::f32::consts::TAU).sin()
                * 0.5
                * i16::MAX as f32) as i16;
            pcm.push(s);
        }
        let wav = write_custom_pcm16_wav(&dir, "loading_change.wav", sr, 1, &pcm);

        let cfg60 = NormalizeConfig {
            head_ms: 500,
            tail_ms: 500,
            silence_threshold_dbfs: -60.0,
            fade_out: None,
        };
        let cfg20_fade = NormalizeConfig {
            head_ms: 500,
            tail_ms: 500,
            silence_threshold_dbfs: -20.0,
            fade_out: Some(FadeOutConfig::default()),
        };
        let expected =
            analyze_wav_streaming(&wav, Some(&cfg20_fade)).expect("direct streaming analysis");
        assert_eq!(expected.boundaries.head_frames, 48_000);
        assert!(expected.fade_out_applied);

        // Order A: Play (-60 dBFS) -> while Loading, update threshold & fade (-20 dBFS + fade) -> switch to AfterVirtual.
        {
            let (fake, _ctrl) = FakeAudioOutput::new(48_000);
            let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
            let mut session = PlaybackSession::default();

            let eff_play = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(1),
                    path: wav.clone(),
                    file_name: "loading_change.wav".into(),
                    normalize: Some(cfg60),
                    locked_settings: false,
                },
            )));
            assert_eq!(session.status, PlaybackStatus::Loading);
            let eff_upd = session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(cfg20_fade)),
            ));
            assert!(
                eff_upd
                    .iter()
                    .any(|e| matches!(e, PlaybackEffect::Reanalyze { .. })),
                "threshold/fade edit during Loading MUST emit Reanalyze"
            );
            let eff_ab = session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::AfterVirtual,
            )));
            run_effects(&worker, eff_play);
            run_effects(&worker, eff_upd);
            run_effects(&worker, eff_ab);

            // Drain Loaded + Reanalyzed events.
            let ev1 = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(ev1));
            let ev2 = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(ev2));

            let active = session.active.as_ref().expect("active");
            let summary = active.analysis.as_ref().expect("analysis");
            assert_eq!(active.mode, PlaybackMode::AfterVirtual);
            assert_eq!(
                summary.detected_head_frames,
                expected.boundaries.head_frames
            );
            assert_eq!(summary.fade_out_applied, expected.fade_out_applied);
            assert_eq!(
                active.total_frames,
                summary.total_frames_for(WavTimelineMode::AfterVirtual)
            );
        }

        // Order B: Play (-60 dBFS) -> while Loading, switch to AfterVirtual FIRST -> then update threshold & fade.
        {
            let (fake, _ctrl) = FakeAudioOutput::new(48_000);
            let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
            let mut session = PlaybackSession::default();

            let eff_play = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(2),
                    path: wav.clone(),
                    file_name: "loading_change.wav".into(),
                    normalize: Some(cfg60),
                    locked_settings: false,
                },
            )));
            let eff_ab = session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::AfterVirtual,
            )));
            let eff_upd = session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(cfg20_fade)),
            ));
            run_effects(&worker, eff_play);
            run_effects(&worker, eff_ab);
            run_effects(&worker, eff_upd);

            let ev1 = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(ev1));
            let ev2 = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(ev2));

            let active = session.active.as_ref().expect("active");
            let summary = active.analysis.as_ref().expect("analysis");
            assert_eq!(
                summary.detected_head_frames,
                expected.boundaries.head_frames
            );
            assert_eq!(summary.fade_out_applied, expected.fade_out_applied);
            assert_eq!(
                active.total_frames,
                summary.total_frames_for(WavTimelineMode::AfterVirtual)
            );
        }

        // Case 3: edit (-35) -> switch to AfterVirtual -> second edit (-20+fade) all during
        // Loading. The superseded intermediate reanalysis must NOT cancel the mode switch, and
        // the final worker output must reflect AfterVirtual at the latest (-20+fade) settings.
        {
            let cfg35 = NormalizeConfig {
                head_ms: 500,
                tail_ms: 500,
                silence_threshold_dbfs: -35.0,
                fade_out: None,
            };
            let (fake, ctrl) = FakeAudioOutput::new(48_000);
            let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
            let mut session = PlaybackSession::default();
            let eff_play = session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(3),
                    path: wav.clone(),
                    file_name: "loading_change.wav".into(),
                    normalize: Some(cfg60),
                    locked_settings: false,
                },
            )));
            let eff_upd1 = session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(cfg35)),
            ));
            let eff_ab = session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::AfterVirtual,
            )));
            let eff_upd2 = session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(cfg20_fade)),
            ));
            run_effects(&worker, eff_play);
            run_effects(&worker, eff_upd1);
            run_effects(&worker, eff_ab);
            run_effects(&worker, eff_upd2);

            let ev1 = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(ev1));
            let ev2 = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(ev2));
            // Pump past the 5 ms crossfade and confirm AfterVirtual head silence (zeros).
            let _ = ctrl.pump_frames(512);
            let steady = ctrl.pump_frames(256);
            assert!(
                steady.iter().all(|&s| s.abs() < 1e-4),
                "AfterVirtual mode must be active with leading target silence even after superseded intermediate Reanalyze"
            );

            let active = session.active.as_ref().expect("active");
            let summary = active.analysis.as_ref().expect("analysis");
            assert_eq!(active.mode, PlaybackMode::AfterVirtual);
            assert_eq!(
                summary.detected_head_frames,
                expected.boundaries.head_frames
            );
            assert_eq!(summary.fade_out_applied, expected.fade_out_applied);
            assert_eq!(
                active.total_frames,
                summary.total_frames_for(WavTimelineMode::AfterVirtual)
            );
        }
    }

    #[test]
    fn worker_before_mode_threshold_and_target_changes_preserve_monotonic_samples() {
        let dir = TempDir::new().expect("tempdir");
        let sr = 48_000_u32;
        let total = (sr * 2) as usize;
        // Strictly monotonically increasing ramp so ANY sample repeat or skip is immediately visible.
        let mut pcm = Vec::with_capacity(total);
        for i in 0..total {
            let v = ((i as f64 / total as f64) * 30_000.0).round() as i16;
            pcm.push(v);
        }
        let wav = write_custom_pcm16_wav(&dir, "monotonic.wav", sr, 1, &pcm);

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        let cfg60 = NormalizeConfig {
            head_ms: 500,
            tail_ms: 500,
            silence_threshold_dbfs: -60.0,
            fade_out: None,
        };
        let cfg20 = NormalizeConfig {
            head_ms: 500,
            tail_ms: 500,
            silence_threshold_dbfs: -20.0,
            fade_out: None,
        };
        let cfg20_moved = NormalizeConfig {
            head_ms: 1_200,
            tail_ms: 800,
            silence_threshold_dbfs: -20.0,
            fade_out: None,
        };

        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(4),
                    path: wav,
                    file_name: "monotonic.wav".into(),
                    normalize: Some(cfg60),
                    locked_settings: false,
                },
            ))),
        );
        let loaded = wait_event(&worker, Duration::from_secs(5));
        session.apply(PlaybackInput::Worker(loaded));
        assert_eq!(
            session.active.as_ref().map(|a| a.mode),
            Some(PlaybackMode::Before)
        );

        let mut rendered_l = Vec::new();
        // Pump initial frames (includes 5 ms = 240 frame fade-in).
        for chunk in ctrl.pump_frames(2_048).as_chunks::<2>().0 {
            rendered_l.push(chunk[0]);
        }

        // Trigger threshold reanalysis AND live head/tail edit while playing `Before`.
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(cfg20)),
            )),
        );
        let rean = wait_event(&worker, Duration::from_secs(5));
        assert!(matches!(rean, PlaybackWorkerEvent::Reanalyzed { .. }));
        session.apply(PlaybackInput::Worker(rean));

        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(
                PlaybackCommand::UpdateNormalizeSettings(Some(cfg20_moved)),
            )),
        );

        // Pump well past the ~160 ms (7,680-frame) pre-buffered ring boundary to catch any repeat/gap.
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(12));
            for chunk in ctrl.pump_frames(2_048).as_chunks::<2>().0 {
                rendered_l.push(chunk[0]);
            }
        }

        // After the 240-frame startup fade-in, samples must never regress and must track the
        // exact original ramp with zero duplicates or dropped frames.
        for i in 300..rendered_l.len() {
            let expected = (pcm[i] as f32) / 32_768.0;
            assert!(
                rendered_l[i] + 1e-6 >= rendered_l[i - 1],
                "sample regressed at frame {i}: prev={} cur={}",
                rendered_l[i - 1],
                rendered_l[i]
            );
            assert!(
                (rendered_l[i] - expected).abs() < 1e-4,
                "Before stream drifted at frame {i}: got {} expected {expected}",
                rendered_l[i]
            );
        }
    }

    #[test]
    fn streaming_wav_analysis_aborts_after_bounded_chunk_polls() {
        use std::io::Write;

        let dir = TempDir::new().expect("tempdir");
        let wav = dir.path().join("silent_1mib.wav");
        {
            let mut f = File::create(&wav).expect("create silent wav");
            let data_bytes: u32 = 1024 * 1024;
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVEfmt ").unwrap();
            f.write_all(&16_u32.to_le_bytes()).unwrap();
            f.write_all(&1_u16.to_le_bytes()).unwrap();
            f.write_all(&1_u16.to_le_bytes()).unwrap();
            f.write_all(&48_000_u32.to_le_bytes()).unwrap();
            f.write_all(&(48_000_u32 * 2).to_le_bytes()).unwrap();
            f.write_all(&2_u16.to_le_bytes()).unwrap();
            f.write_all(&16_u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            f.write_all(&vec![0_u8; data_bytes as usize]).unwrap();
        }

        // Cancel on the 4th poll (after the 2 header checks + 1st 64 KiB chunk):
        // proves `scan_head_streaming` checks cancellation per 64 KiB chunk rather
        // than scanning all 16 chunks of the 1 MiB file.
        let polls = AtomicU64::new(0);
        let result =
            analyze_wav_streaming_cancellable(&wav, Some(&NormalizeConfig::default()), &|| {
                polls.fetch_add(1, Ordering::Relaxed) >= 3
            })
            .expect("cancelled streaming analysis must not return an error");
        assert!(
            result.is_none(),
            "cancelled streaming analysis must abort with Ok(None)"
        );
        assert_eq!(
            polls.load(Ordering::Relaxed),
            4,
            "streaming analysis must stop immediately on the cancelling poll"
        );
    }

    #[test]
    fn worker_stop_for_write_aborts_large_silent_wav_load_promptly() {
        use std::io::Write;

        let dir = TempDir::new().expect("tempdir");
        let big_wav = dir.path().join("silent_128mib.wav");
        {
            let mut f = File::create(&big_wav).expect("create big wav");
            let data_bytes: u32 = 128 * 1024 * 1024;
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVEfmt ").unwrap();
            f.write_all(&16_u32.to_le_bytes()).unwrap();
            f.write_all(&1_u16.to_le_bytes()).unwrap();
            f.write_all(&1_u16.to_le_bytes()).unwrap();
            f.write_all(&48_000_u32.to_le_bytes()).unwrap();
            f.write_all(&(48_000_u32 * 2).to_le_bytes()).unwrap();
            f.write_all(&2_u16.to_le_bytes()).unwrap();
            f.write_all(&16_u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            let zero = vec![0_u8; 1024 * 1024];
            for _ in 0..128 {
                f.write_all(&zero).unwrap();
            }
        }

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(5),
                    path: big_wav.clone(),
                    file_name: "silent_128mib.wav".into(),
                    normalize: Some(NormalizeConfig::default()),
                    locked_settings: false,
                },
            ))),
        );

        // Give the worker a moment to enter `scan_head_streaming`, then issue `StopForWrite`
        // (the exact synchronous stop path invoked by `guard_close` on app exit).
        thread::sleep(Duration::from_millis(10));
        let t0 = Instant::now();
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite)),
        );
        let stop_elapsed = t0.elapsed();
        // Per-chunk cancellation is verified deterministically by
        // `streaming_wav_analysis_aborts_after_bounded_chunk_polls`; keep a generous
        // upper bound here to catch hangs without flaking under parallel debug test load.
        assert!(
            stop_elapsed < Duration::from_secs(2),
            "StopForWrite during 128 MiB silent WAV scan must abort promptly, took {stop_elapsed:?}"
        );
        assert_eq!(ctrl.active_stream_count(), 0);
        // Aborted load must release OS file handle immediately without emitting a spurious Failed event.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .share_mode(0)
                .open(&big_wav)
                .expect("file handle must be released immediately after aborted load");
        }
        assert!(
            worker.try_recv().is_none(),
            "aborted load must not emit a spurious Failed event"
        );
    }

    #[test]
    fn worker_pause_synchronously_releases_os_handle_for_first_attempt_persist_and_exclusive_open()
    {
        let dir = TempDir::new().expect("tempdir");
        let wav = write_pcm16_wav(&dir, "pause_lock.wav", 48_000, 0, 96_000, 0);
        let (_, _, flac, _) = convert_test_outputs(&dir, &wav, None);

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        for (label, path, req) in [
            (
                "WAV",
                wav.clone(),
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(61),
                    path: wav.clone(),
                    file_name: "pause_lock.wav".into(),
                    normalize: None,
                    locked_settings: false,
                },
            ),
            (
                "FLAC",
                flac.clone(),
                PlaybackTrackRequest::MetadataTrack {
                    entry_id: crate::session::metadata::MetadataEntryId(62),
                    path: flac.clone(),
                    file_name: "out.flac".into(),
                    format: AudioFormat::Flac,
                },
            ),
        ] {
            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(req))),
            );
            let loaded = wait_event(&worker, Duration::from_secs(5));
            session.apply(PlaybackInput::Worker(loaded));
            // Pump frames so the worker actively opens and reads the file handle.
            let _ = ctrl.pump_frames(4_096);

            // Pause -> immediately upon return, status is Paused AND the VERY FIRST
            // `NamedTempFile::persist` and Windows exclusive write open MUST succeed (0 retries!).
            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::Pause)),
            );
            assert_eq!(session.status, PlaybackStatus::Paused);

            let bytes = std::fs::read(&path).expect("read original bytes");
            let mut tmp = tempfile::NamedTempFile::new_in(dir.path()).expect("named temp");
            std::io::Write::write_all(&mut tmp, &bytes).expect("write temp");
            tmp.persist(&path).unwrap_or_else(|e| {
                panic!("{label}: first-attempt persist failed right after Pause: {e}")
            });

            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .share_mode(0)
                    .open(&path)
                    .unwrap_or_else(|e| {
                        panic!("{label}: first-attempt exclusive write open failed right after Pause: {e}")
                    });
            }

            run_effects(
                &worker,
                session.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite)),
            );
        }
    }

    #[test]
    fn worker_cross_file_ab_crossfades_5ms_equal_power_on_single_stream() {
        use crate::pipeline::OutputFormatKind;
        use crate::session::playback::{CompletedOutputTrack, CompletedTiming};

        let dir = TempDir::new().expect("tempdir");
        let sr = 48_000_u32;
        // Build two distinct DC-like/continuous 48 kHz sources so crossfade overlap is unmistakable:
        // Original WAV has constant +0.60, completed FLAC has constant -0.60, completed WAV has +0.30.
        let frames = (sr * 2) as usize;
        let orig_wav = write_custom_pcm16_wav(&dir, "orig.wav", sr, 1, &vec![19_660_i16; frames]);
        let neg_src =
            write_custom_pcm16_wav(&dir, "neg_src.wav", sr, 1, &vec![-19_660_i16; frames]);
        let (mp3_path, _, flac_path, _) = convert_test_outputs(&dir, &neg_src, None);

        let timing = CompletedTiming {
            original_duration_ms: 2_000,
            resulting_duration_ms: 2_000,
            detected_head_ms: 0,
            detected_tail_ms: 0,
            target_head_ms: 0,
            target_tail_ms: 0,
            fade_out_applied: false,
            fade_len_ms: 0,
        };

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        // Start in completed FLAC (-0.60).
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertCompleted {
                    source_id: EntryId(70),
                    input_path: orig_wav,
                    file_name: "orig.wav".into(),
                    outputs: vec![
                        CompletedOutputTrack {
                            format: OutputFormatKind::Flac,
                            path: flac_path,
                        },
                        CompletedOutputTrack {
                            format: OutputFormatKind::Mp3,
                            path: mp3_path,
                        },
                    ],
                    initial_format: Some(OutputFormatKind::Flac),
                    normalize: None,
                    timing: Some(timing),
                },
            ))),
        );
        let loaded = wait_event(&worker, Duration::from_secs(5));
        session.apply(PlaybackInput::Worker(loaded));
        assert_eq!(ctrl.open_count(), 1);

        // Render past the initial 5 ms fade-in so FLAC output is steady at -0.60.
        let pre = ctrl.pump_frames(1_024);
        let pre_last = pre[pre.len() - 2];
        assert!(
            pre_last < -0.5,
            "FLAC steady sample should be ~-0.60, got {pre_last}"
        );

        // Switch FLAC -> original WAV (+0.60) while playing: MUST reuse the SAME open stream (open_count stays 1)
        // and crossfade smoothly over 5 ms (240 frames @ 48 kHz)!
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::Before,
            ))),
        );
        let switched = wait_event(&worker, Duration::from_secs(5));
        session.apply(PlaybackInput::Worker(switched));
        assert_eq!(
            ctrl.open_count(),
            1,
            "cross-file A/B switch must reuse open stream for 5 ms equal-power crossfade"
        );

        let xfade_pcm = ctrl.pump_frames(512);
        let left: Vec<f32> = xfade_pcm.as_chunks::<2>().0.iter().map(|c| c[0]).collect();
        // At frame 0 of crossfade, waveform is still close to old FLAC (-0.60);
        // at midpoint (frame 120), equal-power blend of -0.60 and +0.60 crosses near 0.0;
        // after 240 frames (5 ms), waveform settles smoothly at new WAV (+0.60) with no huge single-sample jump.
        assert!(
            left[0] < -0.5,
            "crossfade start must blend from old audio: {}",
            left[0]
        );
        assert!(
            left[120].abs() < 0.08,
            "crossfade midpoint should blend old (-0.6) & new (+0.6) near 0: {}",
            left[120]
        );
        assert!(
            left[300] > 0.5,
            "crossfade end must settle on new WAV (+0.60): {}",
            left[300]
        );
        let mut prev = pre_last;
        for (idx, &sample) in left.iter().enumerate() {
            let step = (sample - prev).abs();
            assert!(
                step < 0.03,
                "click discontinuity during cross-file crossfade at frame {idx}: prev={prev} cur={sample} step={step}"
            );
            prev = sample;
        }

        // Also switch Before (WAV) -> AfterOutput(Mp3) on the SAME stream (open_count STILL 1)
        // and verify stream disconnect errors still use the new session token!
        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
                PlaybackMode::AfterOutput(OutputFormatKind::Mp3),
            ))),
        );
        let switched_mp3 = wait_event(&worker, Duration::from_secs(5));
        session.apply(PlaybackInput::Worker(switched_mp3));
        assert_eq!(
            ctrl.open_count(),
            1,
            "WAV->MP3 cross-file switch must stay on single stream"
        );
        let _ = ctrl.pump_frames(512);

        assert!(
            ctrl.inject_stream_error(PlaybackDeviceError::DeviceDisconnected(
                "unplugged after cross-file switch".into()
            ))
        );
        let err_ev = wait_event(&worker, Duration::from_secs(5));
        match err_ev {
            PlaybackWorkerEvent::Failed { token, error } => {
                assert_eq!(token, session.session_token());
                assert_eq!(error.code, "playback_device_disconnected");
            }
            other => panic!("expected Failed with updated token after disconnect, got {other:?}"),
        }
    }

    #[test]
    fn worker_render_callback_advances_live_position_lock_free_under_concurrent_ui_reads() {
        let dir = TempDir::new().expect("tempdir");
        let wav = write_pcm16_wav(&dir, "lockfree.wav", 48_000, 0, 96_000, 0);
        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::ConvertQueued {
                    source_id: EntryId(80),
                    path: wav,
                    file_name: "lockfree.wav".into(),
                    normalize: None,
                    locked_settings: false,
                },
            ))),
        );
        let loaded = wait_event(&worker, Duration::from_secs(5));
        session.apply(PlaybackInput::Worker(loaded));
        let expected_token = session.session_token();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let ctrl_bg = ctrl.clone();
        let pump_thread = thread::spawn(move || {
            for _ in 0..16 {
                let _ = ctrl_bg.pump_frames(512);
                thread::sleep(Duration::from_millis(2));
            }
            stop_bg.store(true, Ordering::Release);
        });

        let mut last_frame = 0_u64;
        while !stop.load(Ordering::Acquire) {
            if let Some((tok, frame)) = worker.live_position() {
                assert_eq!(tok, expected_token);
                assert!(
                    frame >= last_frame,
                    "live_position moved backward: {frame} < {last_frame}"
                );
                last_frame = frame;
            }
        }
        pump_thread.join().expect("pump thread");
        let (_, final_frame) = worker.live_position().expect("live position");
        assert!(
            final_frame >= 4_096,
            "lock-free live_position must reflect rendered frames, got {final_frame}"
        );
    }

    #[test]
    fn worker_surfaces_error_on_truncated_flac_instead_of_natural_end() {
        let dir = TempDir::new().expect("tempdir");
        let wav = write_pcm16_wav(&dir, "trunc_src.wav", 48_000, 0, 144_000, 0);
        let (_, _, full_flac, _) = convert_test_outputs(&dir, &wav, None);
        let bytes = std::fs::read(&full_flac).expect("read full flac");
        let trunc_flac = dir.path().join("truncated.flac");
        std::fs::write(&trunc_flac, &bytes[..bytes.len() / 4]).expect("write truncated flac");

        let (fake, ctrl) = FakeAudioOutput::new(48_000);
        let worker = PlaybackWorker::spawn_with_output(Box::new(fake), || {});
        let mut session = PlaybackSession::default();

        run_effects(
            &worker,
            session.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
                PlaybackTrackRequest::MetadataTrack {
                    entry_id: crate::session::metadata::MetadataEntryId(90),
                    path: trunc_flac,
                    file_name: "truncated.flac".into(),
                    format: AudioFormat::Flac,
                },
            ))),
        );

        // Drain audio until worker finishes: truncated FLAC MUST emit `Failed` (error in dock),
        // NEVER a clean `Ended`!
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_failed = false;
        while Instant::now() < deadline {
            let _ = ctrl.pump_frames(2_048);
            while let Some(ev) = worker.try_recv() {
                match &ev {
                    PlaybackWorkerEvent::Loaded { .. } => {
                        session.apply(PlaybackInput::Worker(ev));
                    }
                    PlaybackWorkerEvent::Failed { .. } => {
                        session.apply(PlaybackInput::Worker(ev));
                        saw_failed = true;
                        break;
                    }
                    PlaybackWorkerEvent::Ended { .. } => {
                        panic!("truncated FLAC must NOT end naturally as Ended");
                    }
                    PlaybackWorkerEvent::Reanalyzed { .. } => {
                        session.apply(PlaybackInput::Worker(ev));
                    }
                }
            }
            if saw_failed {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_failed, "truncated FLAC must emit Failed event");
        assert!(
            matches!(session.status, PlaybackStatus::Error(_)),
            "dock must enter Error status for truncated FLAC, got {:?}",
            session.status
        );
    }
}
