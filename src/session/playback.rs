//! Pure state machine (`PlaybackSession`) for audio preview and playback
//! (design `2026-12-playback-preview-design.md`).
//!
//! [`PlaybackSession::apply`] is a pure reducer matching [`crate::session::Session`]
//! and [`crate::session::metadata::MetadataSession`]: it performs zero file I/O,
//! spawns zero threads, and reads no wall-clock time. It updates playback state
//! and returns [`PlaybackEffect`]s for [`crate::playback::worker::PlaybackWorker`].

use std::path::PathBuf;

use crate::audio::normalize::{frames_for_duration, ms_for_frames, NormalizeConfig};
use crate::error::ProcessingError;
use crate::metadata::model::AudioFormat;
use crate::pipeline::OutputFormatKind;
use crate::playback::analysis::{project_after_envelope, WavAnalysis, ENVELOPE_BINS};
use crate::playback::source::{
    compute_jump_tail_frame, map_after_to_before, map_before_to_after,
    remap_after_position_on_target_change, TailJumpParams, WavTimelineMode,
};
use crate::session::metadata::MetadataEntryId;
use crate::session::EntryId;

/// Default initial playback volume (`1.0` = unity gain, 100%).
pub const DEFAULT_PLAYBACK_VOLUME: f32 = 1.0;

/// Relative seek step in milliseconds (`J` / `L` keys, design §4.1).
pub const SEEK_STEP_MS: i64 = 2_000;

/// Coarse relative seek step in milliseconds (`Shift+J` / `Shift+L`, design §4.1).
pub const SEEK_STEP_COARSE_MS: i64 = 10_000;

/// Volume step (`↑` / `↓` on volume slider, design §4.3).
pub const VOLUME_STEP: f32 = 0.05;

/// Reason displayed in tooltips and AccessKit descriptions when `変換後` virtual
/// preview is unavailable because silence normalization is turned off (design §1.3, A19).
pub const AFTER_DISABLED_NORMALIZE_OFF_JA: &str =
    "無音正規化がオフのため、変換前と同じ音になります";

/// Honest disclaimer when previewing virtual silence/fade while a lossy output
/// format (MP3 / OGG) is selected (design §1.3, C7-v2).
pub const VIRTUAL_PREVIEW_LOSSY_NOTE_JA: &str =
    "無音とフェードの結果を試聴中（MP3・OGG の圧縮音質は変換後に試聴できます）";

/// Notice displayed when the analyzed WAV contains no non-silent body frames (design §3.2).
pub const ALL_SILENT_NOTICE_JA: &str = "全区間が無音と判定されました";

/// One generated output file belonging to a completed conversion row (`SC-13` / `SC-16`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedOutputTrack {
    pub format: OutputFormatKind,
    pub path: PathBuf,
}

/// Optional silence and auto-fade timing captured from a completed conversion
/// report (`SC-13` / `SC-16`). Keeps A/B switching between the original WAV and
/// encoded outputs (`WAV` / `MP3` / `OGG` / `FLAC`) body-synchronized even
/// across sample-rate changes (e.g. 96 kHz WAV <-> 48 kHz MP3) and aligns
/// `[末尾]` jumps with the fade/tail boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedTiming {
    pub original_duration_ms: u64,
    pub resulting_duration_ms: u64,
    pub detected_head_ms: u64,
    pub detected_tail_ms: u64,
    pub target_head_ms: u64,
    pub target_tail_ms: u64,
    pub fade_out_applied: bool,
    pub fade_len_ms: u64,
}

impl CompletedTiming {
    #[must_use]
    pub const fn body_ms(&self) -> u64 {
        self.original_duration_ms
            .saturating_sub(self.detected_head_ms)
            .saturating_sub(self.detected_tail_ms)
    }

    #[must_use]
    pub fn map_before_ms_to_after_ms(&self, pos_before_ms: u64) -> u64 {
        map_before_to_after(
            pos_before_ms,
            self.detected_head_ms,
            self.body_ms(),
            self.target_head_ms,
        )
        .min(self.resulting_duration_ms)
    }

    #[must_use]
    pub fn map_after_ms_to_before_ms(&self, pos_after_ms: u64) -> u64 {
        map_after_to_before(
            pos_after_ms,
            self.detected_head_ms,
            self.body_ms(),
            self.target_head_ms,
            self.original_duration_ms,
        )
    }

    /// Computes the `[末尾]` jump position (in ms) on a completed encoded output.
    #[must_use]
    pub fn jump_tail_ms_after(&self, total_ms: u64) -> u64 {
        let body = self.body_ms();
        if body == 0 {
            return 0;
        }
        if body < 3_000 {
            return self.target_head_ms.min(total_ms);
        }
        let target = if self.fade_out_applied && self.fade_len_ms > 0 {
            let fade_start = self
                .target_head_ms
                .saturating_add(body.saturating_sub(self.fade_len_ms));
            fade_start.saturating_sub(1_000)
        } else {
            let body_end = self.target_head_ms.saturating_add(body).min(total_ms);
            body_end.saturating_sub(3_000)
        };
        target.min(total_ms)
    }
}

/// Identifies the track currently loaded in the playback dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackTrackKey {
    ConvertTrack(EntryId),
    MetadataTrack(MetadataEntryId),
}

/// Workspace context of the track requested for playback.
#[derive(Debug, Clone)]
pub enum PlaybackTrackRequest {
    /// Queued conversion row (waiting / TagAdjust / `SC-11` confirm preview).
    ConvertQueued {
        /// Stable track ID (`source_id` of the conversion queue row).
        source_id: EntryId,
        path: PathBuf,
        file_name: String,
        normalize: Option<NormalizeConfig>,
        /// `true` on `SC-11` confirmation where `Plan.settings` is frozen and
        /// must not drift with live sidebar edits (design §2.3 (2)).
        locked_settings: bool,
    },
    /// Completed conversion row (`SC-13` / `SC-16` / completion detail drawer).
    ConvertCompleted {
        source_id: EntryId,
        input_path: PathBuf,
        file_name: String,
        outputs: Vec<CompletedOutputTrack>,
        /// Initial output format to preview (falls back to first available output).
        initial_format: Option<OutputFormatKind>,
        /// Normalization config used during conversion (if any) for A/B mapping.
        normalize: Option<NormalizeConfig>,
        /// Optional silence/fade timing from the conversion report for cross-rate A/B sync.
        timing: Option<CompletedTiming>,
    },
    /// Metadata editor tab simple playback (`SM-03`..`SM-12`, no A/B or head/tail jumps).
    MetadataTrack {
        entry_id: MetadataEntryId,
        path: PathBuf,
        file_name: String,
        format: AudioFormat,
    },
}

/// Active A/B preview mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackMode {
    /// Original WAV (`変換前`) or simple metadata playback.
    Before,
    /// Zero-write in-memory normalized + auto-faded virtual timeline (`変換後`).
    AfterVirtual,
    /// Actual encoded output file written by conversion (`SC-13` / `SC-16`).
    AfterOutput(OutputFormatKind),
}

/// Lifecycle state of the playback dock.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PlaybackStatus {
    /// Dock is hidden (height `0 pt`, zero repaints).
    #[default]
    Stopped,
    /// Worker is analyzing/opening the track (dock visible, no polling repaint).
    Loading,
    /// Audio is actively playing (only state where periodic repaint runs; Gate A24/H12).
    Playing,
    /// Paused or finished-at-start: dock stays open, OS file handle released, zero repaints.
    Paused,
    /// Recoverable error shown inside the dock with `✕` close affordance, zero repaints.
    Error(ProcessingError),
}

/// Pure data snapshot of WAV analysis carried by [`PlaybackSession`] for the
/// seek-bar silence-zone visualizer (PR 2) and exact A/B coordinate sync.
#[derive(Debug, Clone)]
pub struct PlaybackAnalysisSummary {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub original_frames: u64,
    pub detected_head_frames: u64,
    pub detected_tail_frames: u64,
    pub body_frames: u64,
    pub target_head_frames: u64,
    pub target_tail_frames: u64,
    pub fade_out_applied: bool,
    pub fade_out_detect_rms_dbfs: Option<f32>,
    pub fade_start_body_frame: u64,
    pub fade_len_frames: u64,
    pub before_envelope: [u8; ENVELOPE_BINS],
    pub body_envelope: [u8; ENVELOPE_BINS],
}

impl PlaybackAnalysisSummary {
    #[must_use]
    pub fn from_wav_analysis(analysis: &WavAnalysis, head_ms: u32, tail_ms: u32) -> Self {
        let sr = u64::from(analysis.fmt.sample_rate);
        Self {
            sample_rate: analysis.fmt.sample_rate,
            channels: analysis.fmt.channels,
            bits_per_sample: analysis.fmt.bits_per_sample,
            original_frames: analysis.original_frames,
            detected_head_frames: analysis.boundaries.head_frames,
            detected_tail_frames: analysis.boundaries.tail_frames,
            body_frames: analysis.body_frames,
            target_head_frames: frames_for_duration(u64::from(head_ms), sr),
            target_tail_frames: frames_for_duration(u64::from(tail_ms), sr),
            fade_out_applied: analysis.fade_out_applied,
            fade_out_detect_rms_dbfs: analysis.fade_out_detect_rms_dbfs,
            fade_start_body_frame: analysis.fade_start_body_frame,
            fade_len_frames: analysis.fade_len_frames,
            before_envelope: analysis.before_envelope,
            body_envelope: analysis.body_envelope,
        }
    }

    #[must_use]
    pub const fn is_all_silent(&self) -> bool {
        self.body_frames == 0
    }

    #[must_use]
    pub const fn total_frames_for(&self, mode: WavTimelineMode) -> u64 {
        match mode {
            WavTimelineMode::Before => self.original_frames,
            WavTimelineMode::AfterVirtual => self
                .target_head_frames
                .saturating_add(self.body_frames)
                .saturating_add(self.target_tail_frames),
        }
    }

    #[must_use]
    pub fn duration_ms_for(&self, mode: WavTimelineMode) -> u64 {
        ms_for_frames(self.total_frames_for(mode), u64::from(self.sample_rate))
    }

    /// Leading and trailing silence zone lengths (in frames) for the seek-bar
    /// dashed visualization (design §2.4).
    #[must_use]
    pub const fn silence_zones_for(&self, mode: WavTimelineMode) -> (u64, u64) {
        match mode {
            WavTimelineMode::Before => (self.detected_head_frames, self.detected_tail_frames),
            WavTimelineMode::AfterVirtual => (self.target_head_frames, self.target_tail_frames),
        }
    }

    /// Cut-line frame positions shown on the `Before` seek bar (`detected_head`, `body_end`).
    #[must_use]
    pub const fn cut_markers_before(&self) -> (u64, u64) {
        (
            self.detected_head_frames,
            self.detected_head_frames.saturating_add(self.body_frames),
        )
    }

    /// Fade-out start/end frame range in the active virtual timeline, if active.
    #[must_use]
    pub const fn fade_range_after(&self) -> Option<(u64, u64)> {
        if !self.fade_out_applied || self.fade_len_frames == 0 {
            return None;
        }
        let start = self
            .target_head_frames
            .saturating_add(self.fade_start_body_frame);
        let end = start.saturating_add(self.fade_len_frames);
        Some((start, end))
    }

    /// 160-bin waveform envelope for the requested mode (O(1) projection for `AfterVirtual`).
    #[must_use]
    pub fn envelope_for(&self, mode: WavTimelineMode) -> [u8; ENVELOPE_BINS] {
        match mode {
            WavTimelineMode::Before => self.before_envelope,
            WavTimelineMode::AfterVirtual => project_after_envelope(
                &self.body_envelope,
                self.target_head_frames,
                self.body_frames,
                self.target_tail_frames,
                self.fade_out_applied,
                self.fade_start_body_frame,
                self.fade_len_frames,
            ),
        }
    }

    /// Updates target head/tail silence lengths in O(1) without disk I/O.
    pub fn set_target_silence(&mut self, head_ms: u32, tail_ms: u32) {
        let sr = u64::from(self.sample_rate);
        self.target_head_frames = frames_for_duration(u64::from(head_ms), sr);
        self.target_tail_frames = frames_for_duration(u64::from(tail_ms), sr);
    }
}

/// Active track state owned by [`PlaybackSession`] while the dock is open.
#[derive(Debug, Clone)]
pub struct ActivePlayback {
    pub key: PlaybackTrackKey,
    pub file_name: String,
    pub mode: PlaybackMode,
    pub context: ActivePlaybackContext,
    pub sample_rate: u32,
    pub channels: u16,
    pub position_frames: u64,
    pub total_frames: u64,
    pub analysis: Option<PlaybackAnalysisSummary>,
    /// True once the track reached EOF naturally and reset to `0:00.0`.
    pub ended_naturally: bool,
}

#[derive(Debug, Clone)]
pub enum ActivePlaybackContext {
    ConvertQueued {
        source_id: EntryId,
        path: PathBuf,
        normalize: Option<NormalizeConfig>,
        locked_settings: bool,
    },
    ConvertCompleted {
        source_id: EntryId,
        input_path: PathBuf,
        outputs: Vec<CompletedOutputTrack>,
        selected_format: OutputFormatKind,
        normalize: Option<NormalizeConfig>,
        timing: Option<CompletedTiming>,
    },
    MetadataTrack {
        entry_id: MetadataEntryId,
        path: PathBuf,
        format: AudioFormat,
    },
}

impl ActivePlayback {
    /// Whether the dock should show `[変換前 | 変換後]` and `[冒頭] [末尾]` controls.
    #[must_use]
    pub fn supports_ab_and_jumps(&self) -> bool {
        !matches!(self.context, ActivePlaybackContext::MetadataTrack { .. })
    }

    /// Whether switching to `変換後` is currently permitted.
    #[must_use]
    pub fn can_select_after(&self) -> bool {
        match &self.context {
            ActivePlaybackContext::ConvertQueued { normalize, .. } => normalize.is_some(),
            ActivePlaybackContext::ConvertCompleted { outputs, .. } => !outputs.is_empty(),
            ActivePlaybackContext::MetadataTrack { .. } => false,
        }
    }

    /// Returns the Japanese disabled reason for `変換後` when unavailable (`A19`).
    #[must_use]
    pub fn after_disabled_reason_ja(&self) -> Option<&'static str> {
        match &self.context {
            ActivePlaybackContext::ConvertQueued {
                normalize: None, ..
            } => Some(AFTER_DISABLED_NORMALIZE_OFF_JA),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_virtual_after(&self) -> bool {
        self.mode == PlaybackMode::AfterVirtual
    }

    #[must_use]
    pub fn position_ms(&self) -> u64 {
        ms_for_frames(self.position_frames, u64::from(self.sample_rate))
    }

    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        ms_for_frames(self.total_frames, u64::from(self.sample_rate))
    }

    /// Resolves the filesystem path for `mode`.
    #[must_use]
    pub fn path_for_mode(&self, mode: PlaybackMode) -> Option<PathBuf> {
        match (&self.context, mode) {
            (ActivePlaybackContext::ConvertQueued { path, .. }, _) => Some(path.clone()),
            (
                ActivePlaybackContext::ConvertCompleted { input_path, .. },
                PlaybackMode::Before | PlaybackMode::AfterVirtual,
            ) => Some(input_path.clone()),
            (
                ActivePlaybackContext::ConvertCompleted { outputs, .. },
                PlaybackMode::AfterOutput(fmt),
            ) => outputs
                .iter()
                .find(|item| item.format == fmt)
                .map(|item| item.path.clone()),
            (ActivePlaybackContext::MetadataTrack { path, .. }, _) => Some(path.clone()),
        }
    }
}

/// User and lifecycle commands processed by [`PlaybackSession::apply`].
#[derive(Debug, Clone)]
pub enum PlaybackCommand {
    /// Triggered by a row `[▷]` button or `Ctrl+Space` / `P` on a selected row.
    /// Pressing on the currently playing track pauses; on the paused track resumes;
    /// otherwise loads and starts playing the requested track.
    PlayTrack(PlaybackTrackRequest),
    TogglePlayPause,
    Pause,
    Resume,
    /// Graceful stop with 5 ms fade-out and dock close (`[✕]`, trailing `Esc`, tab switch).
    Stop,
    /// Synchronous stop + OS file handle release guarantee before conversion start,
    /// tag save, disk Undo, or application close (design §2.5, Gate A25).
    StopForWrite,
    SetMode(PlaybackMode),
    /// `B` key: toggles between `Before` and `AfterVirtual` (or `AfterOutput`).
    ToggleBeforeAfter,
    /// Selects a specific encoded output format on a completed row (`SC-13` / `SC-16`).
    SelectOutputFormat(OutputFormatKind),
    SeekFrame(u64),
    SeekRelativeMs(i64),
    /// `[` key / `[冒頭]` button: seeks to `0.0 s` and starts playing.
    JumpHead,
    /// `]` key / `[末尾]` button: jumps to tail-check position and starts playing.
    JumpTail,
    /// Sets volume (`0.0..=1.0`). Raising volume above `0` unmutes automatically.
    SetVolume(f32),
    /// Steps volume by `delta` (e.g. `±0.05`).
    StepVolume(f32),
    /// `M` key: toggles mute without losing the remembered volume level.
    ToggleMute,
    /// Live conversion sidebar setting change (`冒頭`/`末尾` ms, threshold, auto-fade, on/off).
    UpdateNormalizeSettings(Option<NormalizeConfig>),
    /// Completed track was sent back to queued state (`RequeueTrack`).
    OnTrackRequeued {
        source_id: EntryId,
        input_path: PathBuf,
        normalize: Option<NormalizeConfig>,
    },
    /// Conversion tracks were removed from the queue.
    OnConvertTracksRemoved(Vec<EntryId>),
    /// Metadata tracks were removed from the table.
    OnMetadataTracksRemoved(Vec<MetadataEntryId>),
    /// Queue or workspace cleared / workspace switched.
    OnWorkspaceReset,
    /// Clears the one-shot AccessKit `Role::Status` announcement after UI consumes it.
    ClearAnnouncement,
}

/// Asynchronous notifications sent back from [`crate::playback::worker::PlaybackWorker`].
#[derive(Debug, Clone)]
pub enum PlaybackWorkerEvent {
    Loaded {
        token: u64,
        sample_rate: u32,
        channels: u16,
        total_frames: u64,
        initial_position: u64,
        analysis: Option<Box<PlaybackAnalysisSummary>>,
        /// `true` when the worker started streaming audio; `false` when metadata
        /// was refreshed while staying paused (e.g. format switch while paused).
        auto_play: bool,
    },
    Reanalyzed {
        token: u64,
        analysis: Box<PlaybackAnalysisSummary>,
        position_frames: u64,
        total_frames: u64,
    },
    Ended {
        token: u64,
    },
    Failed {
        token: u64,
        error: ProcessingError,
    },
}

/// Input to [`PlaybackSession::apply`].
#[derive(Debug, Clone)]
pub enum PlaybackInput {
    Command(PlaybackCommand),
    Worker(PlaybackWorkerEvent),
}

impl From<PlaybackCommand> for PlaybackInput {
    fn from(command: PlaybackCommand) -> Self {
        Self::Command(command)
    }
}

impl From<PlaybackWorkerEvent> for PlaybackInput {
    fn from(event: PlaybackWorkerEvent) -> Self {
        Self::Worker(event)
    }
}

/// Side effects emitted by [`PlaybackSession::apply`] for execution by
/// [`crate::playback::worker::PlaybackWorker`].
#[derive(Debug, Clone)]
pub enum PlaybackEffect {
    LoadAndPlay {
        token: u64,
        path: PathBuf,
        mode: PlaybackMode,
        normalize: Option<NormalizeConfig>,
        start_frame: u64,
        linear_gain: f32,
    },
    Resume {
        token: u64,
        position_frames: u64,
        linear_gain: f32,
    },
    Pause,
    Stop,
    /// Must block until both the audio stream and any open OS `File` handle are dropped.
    StopAndReleaseSync,
    /// Switches A/B mode or completed output format with a 5 ms crossfade when playing.
    SwitchMode {
        token: u64,
        mode: PlaybackMode,
        target_frame: u64,
        /// Optional millisecond seek target used when switching across distinct
        /// files that may have different sample rates (e.g. 96 kHz WAV <-> 48 kHz MP3).
        target_time_ms: Option<u64>,
        /// Present when switching between distinct files (e.g. original WAV <-> encoded MP3).
        path_override: Option<PathBuf>,
        normalize: Option<NormalizeConfig>,
        /// Completed-conversion timing used by the worker for sample-accurate live
        /// body-synchronized cross-file A/B crossfades (design §1.2).
        completed_timing: Option<CompletedTiming>,
        start_playing: bool,
        linear_gain: f32,
    },
    Seek {
        token: u64,
        frame: u64,
        resume_if_paused: bool,
        linear_gain: f32,
    },
    /// O(1) virtual silence target length update without stopping or re-analyzing.
    UpdateTargetSilence {
        token: u64,
        head_ms: u32,
        tail_ms: u32,
        new_position_frames: u64,
    },
    /// Non-stopping background reanalysis after threshold or auto-fade change.
    Reanalyze {
        token: u64,
        normalize: NormalizeConfig,
    },
    SetGain {
        linear_gain: f32,
    },
}

/// Pure reducer owning all playback UI/domain state.
#[derive(Debug, Clone)]
pub struct PlaybackSession {
    pub status: PlaybackStatus,
    pub active: Option<ActivePlayback>,
    /// Remembered A/B choice across queued conversion tracks (design §1.3 & §8 #2):
    /// defaults to `Before` on first play; once switched to `AfterVirtual`, inherits
    /// `AfterVirtual` on subsequent queued tracks.
    pub preferred_queued_mode: WavTimelineMode,
    pub volume: f32,
    pub muted: bool,
    session_token: u64,
    /// Discrete Japanese announcement for AccessKit `Role::Status` (never updated by
    /// continuous position ticks; design §4.3).
    status_announcement: Option<String>,
}

impl Default for PlaybackSession {
    fn default() -> Self {
        Self::new(DEFAULT_PLAYBACK_VOLUME)
    }
}

impl PlaybackSession {
    #[must_use]
    pub fn new(initial_volume: f32) -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            active: None,
            preferred_queued_mode: WavTimelineMode::Before,
            volume: clamp_volume(initial_volume),
            muted: false,
            session_token: 0,
            status_announcement: None,
        }
    }

    #[must_use]
    pub const fn session_token(&self) -> u64 {
        self.session_token
    }

    #[must_use]
    pub fn is_dock_visible(&self) -> bool {
        self.active.is_some() && self.status != PlaybackStatus::Stopped
    }

    /// Gate A24 / H12: periodic UI repaints must run ONLY while actively playing.
    #[must_use]
    pub fn needs_periodic_repaint(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }

    #[must_use]
    pub fn effective_gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.volume
        }
    }

    #[must_use]
    pub fn status_announcement(&self) -> Option<&str> {
        self.status_announcement.as_deref()
    }

    /// Returns whether `key` is currently loaded and actively playing.
    #[must_use]
    pub fn is_playing_track(&self, key: &PlaybackTrackKey) -> bool {
        self.status == PlaybackStatus::Playing
            && self.active.as_ref().is_some_and(|a| &a.key == key)
    }

    /// Returns whether `key` is currently loaded and paused.
    #[must_use]
    pub fn is_paused_track(&self, key: &PlaybackTrackKey) -> bool {
        self.status == PlaybackStatus::Paused && self.active.as_ref().is_some_and(|a| &a.key == key)
    }

    /// Updates the displayed playhead from the worker's lock-free atomic tracker.
    /// Deliberately leaves `status_announcement` untouched so screen readers are
    /// never flooded with continuous progress updates (design §4.3).
    pub fn sync_live_position(&mut self, token: u64, frame: u64) {
        if token != self.session_token || self.status != PlaybackStatus::Playing {
            return;
        }
        if let Some(active) = self.active.as_mut() {
            // Open-ended unknown-duration decoded streams may legitimately play past
            // their initial scan lower bound; allow `total_frames` to grow smoothly.
            if active.analysis.is_none() && frame > active.total_frames {
                active.total_frames = frame;
            }
            active.position_frames = frame.min(active.total_frames);
        }
    }

    /// Pure reducer entry point.
    pub fn apply(&mut self, input: PlaybackInput) -> Vec<PlaybackEffect> {
        match input {
            PlaybackInput::Command(cmd) => self.apply_command(cmd),
            PlaybackInput::Worker(ev) => self.apply_worker_event(ev),
        }
    }

    fn next_token(&mut self) -> u64 {
        self.session_token = self.session_token.wrapping_add(1).max(1);
        self.session_token
    }

    fn apply_command(&mut self, cmd: PlaybackCommand) -> Vec<PlaybackEffect> {
        match cmd {
            PlaybackCommand::PlayTrack(req) => self.handle_play_track(req),
            PlaybackCommand::TogglePlayPause => match self.status {
                PlaybackStatus::Playing => self.apply_command(PlaybackCommand::Pause),
                PlaybackStatus::Paused => self.apply_command(PlaybackCommand::Resume),
                _ => Vec::new(),
            },
            PlaybackCommand::Pause => self.handle_pause(),
            PlaybackCommand::Resume => self.handle_resume(),
            PlaybackCommand::Stop => self.handle_stop(false),
            PlaybackCommand::StopForWrite => self.handle_stop(true),
            PlaybackCommand::SetMode(mode) => self.handle_set_mode(mode),
            PlaybackCommand::ToggleBeforeAfter => self.handle_toggle_before_after(),
            PlaybackCommand::SelectOutputFormat(fmt) => self.handle_select_output_format(fmt),
            PlaybackCommand::SeekFrame(frame) => self.handle_seek_frame(frame, false),
            PlaybackCommand::SeekRelativeMs(delta_ms) => self.handle_seek_relative(delta_ms),
            PlaybackCommand::JumpHead => self.handle_jump_head(),
            PlaybackCommand::JumpTail => self.handle_jump_tail(),
            PlaybackCommand::SetVolume(vol) => self.handle_set_volume(vol),
            PlaybackCommand::StepVolume(delta) => self.handle_set_volume(self.volume + delta),
            PlaybackCommand::ToggleMute => self.handle_toggle_mute(),
            PlaybackCommand::UpdateNormalizeSettings(cfg) => {
                self.handle_update_normalize_settings(cfg)
            }
            PlaybackCommand::OnTrackRequeued {
                source_id,
                input_path,
                normalize,
            } => self.handle_track_requeued(source_id, input_path, normalize),
            PlaybackCommand::OnConvertTracksRemoved(ids) => {
                let affected = self.active.as_ref().is_some_and(|a| match a.key {
                    PlaybackTrackKey::ConvertTrack(id) => ids.contains(&id),
                    PlaybackTrackKey::MetadataTrack(_) => false,
                });
                if affected {
                    self.handle_stop(false)
                } else {
                    Vec::new()
                }
            }
            PlaybackCommand::OnMetadataTracksRemoved(ids) => {
                let affected = self.active.as_ref().is_some_and(|a| match a.key {
                    PlaybackTrackKey::MetadataTrack(id) => ids.contains(&id),
                    PlaybackTrackKey::ConvertTrack(_) => false,
                });
                if affected {
                    self.handle_stop(false)
                } else {
                    Vec::new()
                }
            }
            PlaybackCommand::OnWorkspaceReset => {
                if self.active.is_some() || self.status != PlaybackStatus::Stopped {
                    self.handle_stop(false)
                } else {
                    Vec::new()
                }
            }
            PlaybackCommand::ClearAnnouncement => {
                self.status_announcement = None;
                Vec::new()
            }
        }
    }

    fn handle_play_track(&mut self, req: PlaybackTrackRequest) -> Vec<PlaybackEffect> {
        let req_key = match &req {
            PlaybackTrackRequest::ConvertQueued { source_id, .. }
            | PlaybackTrackRequest::ConvertCompleted { source_id, .. } => {
                PlaybackTrackKey::ConvertTrack(*source_id)
            }
            PlaybackTrackRequest::MetadataTrack { entry_id, .. } => {
                PlaybackTrackKey::MetadataTrack(*entry_id)
            }
        };

        // Clicking play on the already-loaded track toggles Pause / Resume
        // (unless the active row was in Error, switched queued/completed, or
        // explicitly requested a different output format from the detail drawer).
        if let Some(active) = &self.active {
            let same_target = match (&active.context, &req) {
                (
                    ActivePlaybackContext::ConvertQueued { .. },
                    PlaybackTrackRequest::ConvertQueued { .. },
                )
                | (
                    ActivePlaybackContext::MetadataTrack { .. },
                    PlaybackTrackRequest::MetadataTrack { .. },
                ) => true,
                (
                    ActivePlaybackContext::ConvertCompleted { .. },
                    PlaybackTrackRequest::ConvertCompleted { initial_format, .. },
                ) => match (initial_format, active.mode) {
                    (None, _) => true,
                    (Some(fmt), PlaybackMode::AfterOutput(cur)) => *fmt == cur,
                    (Some(_), _) => false,
                },
                _ => false,
            };
            if active.key == req_key && same_target {
                match self.status {
                    PlaybackStatus::Playing => return self.handle_pause(),
                    PlaybackStatus::Paused => return self.handle_resume(),
                    PlaybackStatus::Loading => return Vec::new(),
                    PlaybackStatus::Stopped | PlaybackStatus::Error(_) => {}
                }
            }
        }

        let token = self.next_token();
        let gain = self.effective_gain();

        let (active, load_path, load_normalize) = match req {
            PlaybackTrackRequest::ConvertQueued {
                source_id,
                path,
                file_name,
                normalize,
                locked_settings,
            } => {
                let mode = if normalize.is_some()
                    && self.preferred_queued_mode == WavTimelineMode::AfterVirtual
                {
                    PlaybackMode::AfterVirtual
                } else {
                    PlaybackMode::Before
                };
                let active = ActivePlayback {
                    key: PlaybackTrackKey::ConvertTrack(source_id),
                    file_name,
                    mode,
                    context: ActivePlaybackContext::ConvertQueued {
                        source_id,
                        path: path.clone(),
                        normalize,
                        locked_settings,
                    },
                    sample_rate: 0,
                    channels: 0,
                    position_frames: 0,
                    total_frames: 0,
                    analysis: None,
                    ended_naturally: false,
                };
                (active, path, normalize)
            }
            PlaybackTrackRequest::ConvertCompleted {
                source_id,
                input_path,
                file_name,
                outputs,
                initial_format,
                normalize,
                timing,
            } => {
                let selected_output = initial_format
                    .and_then(|fmt| outputs.iter().find(|o| o.format == fmt))
                    .or_else(|| outputs.first());
                let (mode, load_path, selected_format) = match selected_output {
                    Some(out) => (
                        PlaybackMode::AfterOutput(out.format),
                        out.path.clone(),
                        out.format,
                    ),
                    None => (
                        PlaybackMode::Before,
                        input_path.clone(),
                        OutputFormatKind::Wav,
                    ),
                };
                let active = ActivePlayback {
                    key: PlaybackTrackKey::ConvertTrack(source_id),
                    file_name,
                    mode,
                    context: ActivePlaybackContext::ConvertCompleted {
                        source_id,
                        input_path,
                        outputs,
                        selected_format,
                        normalize,
                        timing,
                    },
                    sample_rate: 0,
                    channels: 0,
                    position_frames: 0,
                    total_frames: 0,
                    analysis: None,
                    ended_naturally: false,
                };
                (active, load_path, normalize)
            }
            PlaybackTrackRequest::MetadataTrack {
                entry_id,
                path,
                file_name,
                format,
            } => {
                let active = ActivePlayback {
                    key: PlaybackTrackKey::MetadataTrack(entry_id),
                    file_name,
                    mode: PlaybackMode::Before,
                    context: ActivePlaybackContext::MetadataTrack {
                        entry_id,
                        path: path.clone(),
                        format,
                    },
                    sample_rate: 0,
                    channels: 0,
                    position_frames: 0,
                    total_frames: 0,
                    analysis: None,
                    ended_naturally: false,
                };
                (active, path, None)
            }
        };

        let mode = active.mode;
        let announce_name = active.file_name.clone();
        self.active = Some(active);
        self.status = PlaybackStatus::Loading;
        self.status_announcement = Some(format!("{announce_name} の再生を開始します"));

        vec![PlaybackEffect::LoadAndPlay {
            token,
            path: load_path,
            mode,
            normalize: load_normalize,
            start_frame: 0,
            linear_gain: gain,
        }]
    }

    fn handle_pause(&mut self) -> Vec<PlaybackEffect> {
        if self.status != PlaybackStatus::Playing {
            return Vec::new();
        }
        self.status = PlaybackStatus::Paused;
        self.status_announcement = Some("一時停止しました".to_owned());
        vec![PlaybackEffect::Pause]
    }

    fn handle_resume(&mut self) -> Vec<PlaybackEffect> {
        if self.status != PlaybackStatus::Paused {
            return Vec::new();
        }
        let Some(active) = self.active.as_mut() else {
            return Vec::new();
        };
        if active.ended_naturally || active.position_frames >= active.total_frames {
            active.position_frames = 0;
            active.ended_naturally = false;
        }
        // If the worker unloaded the source (e.g. after `OnTrackRequeued`),
        // trigger a fresh `LoadAndPlay` instead of a no-op `Resume`.
        if active.sample_rate == 0 {
            let Some(path) = active.path_for_mode(active.mode) else {
                return Vec::new();
            };
            let mode = active.mode;
            let normalize = match &active.context {
                ActivePlaybackContext::ConvertQueued { normalize, .. }
                | ActivePlaybackContext::ConvertCompleted { normalize, .. } => *normalize,
                ActivePlaybackContext::MetadataTrack { .. } => None,
            };
            let start_frame = active.position_frames;
            let token = self.next_token();
            let gain = self.effective_gain();
            self.status = PlaybackStatus::Loading;
            self.status_announcement = Some("再生を再開します".to_owned());
            return vec![PlaybackEffect::LoadAndPlay {
                token,
                path,
                mode,
                normalize,
                start_frame,
                linear_gain: gain,
            }];
        }
        let pos = active.position_frames;
        let token = self.session_token;
        let gain = self.effective_gain();
        self.status = PlaybackStatus::Playing;
        self.status_announcement = Some("再生を再開しました".to_owned());
        vec![PlaybackEffect::Resume {
            token,
            position_frames: pos,
            linear_gain: gain,
        }]
    }

    fn handle_stop(&mut self, sync_release: bool) -> Vec<PlaybackEffect> {
        let was_active = self.active.is_some() || self.status != PlaybackStatus::Stopped;
        let is_metadata = self
            .active
            .as_ref()
            .is_some_and(|a| !a.supports_ab_and_jumps());
        self.next_token();
        self.status = PlaybackStatus::Stopped;
        self.active = None;
        if was_active {
            self.status_announcement = Some(if is_metadata {
                "再生を停止しました".to_owned()
            } else {
                "試聴を停止しました".to_owned()
            });
        }
        if sync_release {
            vec![PlaybackEffect::StopAndReleaseSync]
        } else if was_active {
            vec![PlaybackEffect::Stop]
        } else {
            Vec::new()
        }
    }

    fn handle_toggle_before_after(&mut self) -> Vec<PlaybackEffect> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        let target = match (&active.context, active.mode) {
            (ActivePlaybackContext::ConvertQueued { .. }, PlaybackMode::Before) => {
                PlaybackMode::AfterVirtual
            }
            (ActivePlaybackContext::ConvertQueued { .. }, PlaybackMode::AfterVirtual) => {
                PlaybackMode::Before
            }
            (
                ActivePlaybackContext::ConvertCompleted {
                    selected_format, ..
                },
                PlaybackMode::Before,
            ) => PlaybackMode::AfterOutput(*selected_format),
            (ActivePlaybackContext::ConvertCompleted { .. }, PlaybackMode::AfterOutput(_)) => {
                PlaybackMode::Before
            }
            _ => return Vec::new(),
        };
        self.handle_set_mode(target)
    }

    fn handle_select_output_format(&mut self, fmt: OutputFormatKind) -> Vec<PlaybackEffect> {
        let can_select = self.active.as_ref().is_some_and(|a| {
            matches!(
                &a.context,
                ActivePlaybackContext::ConvertCompleted { outputs, .. }
                    if outputs.iter().any(|o| o.format == fmt)
            )
        });
        if !can_select {
            return Vec::new();
        }
        if let Some(active) = self.active.as_mut() {
            if let ActivePlaybackContext::ConvertCompleted {
                selected_format, ..
            } = &mut active.context
            {
                *selected_format = fmt;
            }
        }
        self.handle_set_mode(PlaybackMode::AfterOutput(fmt))
    }

    fn handle_set_mode(&mut self, new_mode: PlaybackMode) -> Vec<PlaybackEffect> {
        let Some(active) = self.active.as_mut() else {
            return Vec::new();
        };
        if active.mode == new_mode {
            return Vec::new();
        }
        if !active.supports_ab_and_jumps() {
            return Vec::new();
        }
        if matches!(
            new_mode,
            PlaybackMode::AfterVirtual | PlaybackMode::AfterOutput(_)
        ) && !active.can_select_after()
        {
            return Vec::new();
        }

        let was_playing = matches!(
            self.status,
            PlaybackStatus::Playing | PlaybackStatus::Loading
        );
        let was_error = matches!(self.status, PlaybackStatus::Error(_));
        let gain = if self.muted { 0.0 } else { self.volume };

        match &mut active.context {
            ActivePlaybackContext::ConvertQueued { normalize, .. } => {
                let (old_tl, new_tl) = match (active.mode, new_mode) {
                    (PlaybackMode::Before, PlaybackMode::AfterVirtual) => {
                        (WavTimelineMode::Before, WavTimelineMode::AfterVirtual)
                    }
                    (PlaybackMode::AfterVirtual, PlaybackMode::Before) => {
                        (WavTimelineMode::AfterVirtual, WavTimelineMode::Before)
                    }
                    _ => return Vec::new(),
                };
                self.preferred_queued_mode = new_tl;

                let (next_pos, next_total) = if let Some(summary) = &active.analysis {
                    let mapped = match (old_tl, new_tl) {
                        (WavTimelineMode::Before, WavTimelineMode::AfterVirtual) => {
                            map_before_to_after(
                                active.position_frames,
                                summary.detected_head_frames,
                                summary.body_frames,
                                summary.target_head_frames,
                            )
                        }
                        (WavTimelineMode::AfterVirtual, WavTimelineMode::Before) => {
                            map_after_to_before(
                                active.position_frames,
                                summary.detected_head_frames,
                                summary.body_frames,
                                summary.target_head_frames,
                                summary.original_frames,
                            )
                        }
                        _ => active.position_frames,
                    };
                    let total = summary.total_frames_for(new_tl);
                    (mapped.min(total), total)
                } else {
                    (active.position_frames, active.total_frames)
                };

                active.mode = new_mode;
                active.position_frames = next_pos;
                active.total_frames = next_total;
                active.ended_naturally = false;

                let norm_cfg = *normalize;
                let token = self.session_token;
                self.status_announcement = Some(match new_mode {
                    PlaybackMode::Before => "変換前（元の音）に切り替えました".to_owned(),
                    PlaybackMode::AfterVirtual => "変換後（無音調整後）に切り替えました".to_owned(),
                    PlaybackMode::AfterOutput(_) => unreachable!(),
                });

                vec![PlaybackEffect::SwitchMode {
                    token,
                    mode: new_mode,
                    target_frame: next_pos,
                    target_time_ms: None,
                    path_override: None,
                    normalize: norm_cfg,
                    completed_timing: None,
                    start_playing: was_playing,
                    linear_gain: gain,
                }]
            }
            ActivePlaybackContext::ConvertCompleted {
                input_path,
                outputs,
                selected_format,
                normalize,
                timing,
                ..
            } => {
                let old_mode = active.mode;
                let target_path = match new_mode {
                    PlaybackMode::Before => input_path.clone(),
                    PlaybackMode::AfterOutput(fmt) => {
                        let Some(found) = outputs.iter().find(|o| o.format == fmt) else {
                            return Vec::new();
                        };
                        *selected_format = fmt;
                        found.path.clone()
                    }
                    PlaybackMode::AfterVirtual => return Vec::new(),
                };

                // Map position in milliseconds so switching across formats or sample rates
                // (e.g. 96 kHz original WAV <-> 48 kHz MP3) stays body-synchronized; recover
                // cleanly to 0 ms when recovering from a missing-output error.
                let cur_ms = if was_error {
                    0
                } else {
                    ms_for_frames(active.position_frames, u64::from(active.sample_rate))
                };
                let target_ms = if was_error {
                    0
                } else {
                    match (old_mode, new_mode, *timing) {
                        (PlaybackMode::Before, PlaybackMode::AfterOutput(_), Some(t)) => {
                            t.map_before_ms_to_after_ms(cur_ms)
                        }
                        (PlaybackMode::AfterOutput(_), PlaybackMode::Before, Some(t)) => {
                            t.map_after_ms_to_before_ms(cur_ms)
                        }
                        _ => cur_ms,
                    }
                };
                let target_frame = if was_error {
                    0
                } else if active.sample_rate > 0 {
                    frames_for_duration(target_ms, u64::from(active.sample_rate))
                } else {
                    0
                };
                active.mode = new_mode;
                active.position_frames = target_frame;
                active.ended_naturally = false;
                let norm_cfg = *normalize;
                let completed_timing = if was_error { None } else { *timing };
                let start_playing = was_playing || was_error;
                if start_playing {
                    self.status = PlaybackStatus::Loading;
                }
                // Always advance session_token on cross-file switches so stale
                // worker events or live ticks from the previous file are ignored.
                let token = self.next_token();

                self.status_announcement = Some(match new_mode {
                    PlaybackMode::Before => "変換前（元の音）に切り替えました".to_owned(),
                    PlaybackMode::AfterOutput(fmt) => {
                        format!("変換後（{}）に切り替えました", format_kind_display(fmt))
                    }
                    PlaybackMode::AfterVirtual => unreachable!(),
                });

                vec![PlaybackEffect::SwitchMode {
                    token,
                    mode: new_mode,
                    target_frame,
                    target_time_ms: Some(target_ms),
                    path_override: Some(target_path),
                    normalize: norm_cfg,
                    completed_timing,
                    start_playing,
                    linear_gain: gain,
                }]
            }
            ActivePlaybackContext::MetadataTrack { .. } => Vec::new(),
        }
    }

    fn handle_seek_frame(&mut self, frame: u64, resume_if_paused: bool) -> Vec<PlaybackEffect> {
        let Some(active) = self.active.as_mut() else {
            return Vec::new();
        };
        if matches!(
            self.status,
            PlaybackStatus::Stopped | PlaybackStatus::Loading | PlaybackStatus::Error(_)
        ) {
            return Vec::new();
        }
        if active.sample_rate == 0 {
            // Track has not been loaded into the worker yet (e.g. paused after requeue).
            if resume_if_paused {
                return self.handle_resume();
            }
            return Vec::new();
        }
        let clamped = frame.min(active.total_frames);
        active.position_frames = clamped;
        active.ended_naturally = false;
        let should_play = resume_if_paused && self.status == PlaybackStatus::Paused;
        if should_play {
            self.status = PlaybackStatus::Playing;
        }
        let token = self.session_token;
        let gain = self.effective_gain();
        vec![PlaybackEffect::Seek {
            token,
            frame: clamped,
            resume_if_paused,
            linear_gain: gain,
        }]
    }

    fn handle_seek_relative(&mut self, delta_ms: i64) -> Vec<PlaybackEffect> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        if active.sample_rate == 0 {
            return Vec::new();
        }
        let delta_frames =
            frames_for_duration(delta_ms.unsigned_abs(), u64::from(active.sample_rate));
        let next = if delta_ms >= 0 {
            active
                .position_frames
                .saturating_add(delta_frames)
                .min(active.total_frames)
        } else {
            active.position_frames.saturating_sub(delta_frames)
        };
        self.handle_seek_frame(next, false)
    }

    fn handle_jump_head(&mut self) -> Vec<PlaybackEffect> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        if !active.supports_ab_and_jumps() {
            return Vec::new();
        }
        let effects = self.handle_seek_frame(0, true);
        if !effects.is_empty() {
            self.status_announcement = Some("冒頭から試聴します".to_owned());
        }
        effects
    }

    fn handle_jump_tail(&mut self) -> Vec<PlaybackEffect> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        if !active.supports_ab_and_jumps() {
            return Vec::new();
        }
        let target = match (&active.analysis, active.mode) {
            (Some(summary), PlaybackMode::Before) => compute_jump_tail_frame(&TailJumpParams {
                mode: WavTimelineMode::Before,
                sample_rate: summary.sample_rate,
                detected_head_frames: summary.detected_head_frames,
                body_frames: summary.body_frames,
                target_head_frames: summary.target_head_frames,
                target_tail_frames: summary.target_tail_frames,
                original_frames: summary.original_frames,
                fade_out_applied: summary.fade_out_applied,
                fade_start_body_frame: summary.fade_start_body_frame,
            }),
            (Some(summary), PlaybackMode::AfterVirtual) => {
                compute_jump_tail_frame(&TailJumpParams {
                    mode: WavTimelineMode::AfterVirtual,
                    sample_rate: summary.sample_rate,
                    detected_head_frames: summary.detected_head_frames,
                    body_frames: summary.body_frames,
                    target_head_frames: summary.target_head_frames,
                    target_tail_frames: summary.target_tail_frames,
                    original_frames: summary.original_frames,
                    fade_out_applied: summary.fade_out_applied,
                    fade_start_body_frame: summary.fade_start_body_frame,
                })
            }
            (_, PlaybackMode::AfterOutput(_)) => match &active.context {
                ActivePlaybackContext::ConvertCompleted {
                    timing: Some(timing),
                    ..
                } => {
                    let target_ms = timing.jump_tail_ms_after(active.duration_ms());
                    frames_for_duration(target_ms, u64::from(active.sample_rate))
                        .min(active.total_frames)
                }
                _ => {
                    let three_secs = frames_for_duration(3_000, u64::from(active.sample_rate));
                    active.total_frames.saturating_sub(three_secs)
                }
            },
            _ => {
                let three_secs = frames_for_duration(3_000, u64::from(active.sample_rate));
                active.total_frames.saturating_sub(three_secs)
            }
        };
        let effects = self.handle_seek_frame(target, true);
        if !effects.is_empty() {
            self.status_announcement = Some("末尾付近から試聴します".to_owned());
        }
        effects
    }

    fn handle_set_volume(&mut self, vol: f32) -> Vec<PlaybackEffect> {
        let clamped = clamp_volume(vol);
        let changed = (self.volume - clamped).abs() > f32::EPSILON;
        self.volume = clamped;
        let unmuted = if clamped > 0.0 && self.muted {
            self.muted = false;
            true
        } else {
            false
        };
        if changed || unmuted {
            vec![PlaybackEffect::SetGain {
                linear_gain: self.effective_gain(),
            }]
        } else {
            Vec::new()
        }
    }

    fn handle_toggle_mute(&mut self) -> Vec<PlaybackEffect> {
        self.muted = !self.muted;
        self.status_announcement = Some(if self.muted {
            "ミュートにしました".to_owned()
        } else {
            "ミュートを解除しました".to_owned()
        });
        vec![PlaybackEffect::SetGain {
            linear_gain: self.effective_gain(),
        }]
    }

    fn handle_update_normalize_settings(
        &mut self,
        new_normalize: Option<NormalizeConfig>,
    ) -> Vec<PlaybackEffect> {
        let Some(active) = self.active.as_mut() else {
            return Vec::new();
        };
        let ActivePlaybackContext::ConvertQueued {
            normalize,
            locked_settings,
            ..
        } = &mut active.context
        else {
            return Vec::new();
        };
        if *locked_settings {
            return Vec::new();
        }

        let old_normalize = *normalize;
        *normalize = new_normalize;

        match (old_normalize, new_normalize) {
            (None, None) => Vec::new(),
            // Normalization switched OFF while previewing AfterVirtual -> smoothly switch to Before.
            (Some(_), None) => {
                if active.mode == PlaybackMode::AfterVirtual {
                    let was_playing = matches!(
                        self.status,
                        PlaybackStatus::Playing | PlaybackStatus::Loading
                    );
                    let gain = if self.muted { 0.0 } else { self.volume };
                    let (next_pos, next_total) = if let Some(summary) = &active.analysis {
                        let mapped = map_after_to_before(
                            active.position_frames,
                            summary.detected_head_frames,
                            summary.body_frames,
                            summary.target_head_frames,
                            summary.original_frames,
                        );
                        (mapped, summary.original_frames)
                    } else {
                        (active.position_frames, active.total_frames)
                    };
                    active.mode = PlaybackMode::Before;
                    active.position_frames = next_pos;
                    active.total_frames = next_total;
                    let token = self.session_token;
                    self.status_announcement =
                        Some("無音正規化がオフのため、変換前に切り替えました".to_owned());
                    vec![PlaybackEffect::SwitchMode {
                        token,
                        mode: PlaybackMode::Before,
                        target_frame: next_pos,
                        target_time_ms: None,
                        path_override: None,
                        normalize: None,
                        completed_timing: None,
                        start_playing: was_playing,
                        linear_gain: gain,
                    }]
                } else {
                    Vec::new()
                }
            }
            // Normalization switched ON (was None) -> background reanalysis needed
            // (including while `Loading`, so settings edited during initial load are
            // guaranteed to take effect before or immediately after load completes).
            (None, Some(new_cfg)) => {
                if matches!(
                    self.status,
                    PlaybackStatus::Loading | PlaybackStatus::Playing | PlaybackStatus::Paused
                ) {
                    vec![PlaybackEffect::Reanalyze {
                        token: self.session_token,
                        normalize: new_cfg,
                    }]
                } else {
                    Vec::new()
                }
            }
            (Some(old_cfg), Some(new_cfg)) => {
                let threshold_changed =
                    (old_cfg.silence_threshold_dbfs - new_cfg.silence_threshold_dbfs).abs()
                        > f32::EPSILON;
                let fade_changed = !fade_configs_equal(old_cfg.fade_out, new_cfg.fade_out);

                if threshold_changed || fade_changed {
                    if matches!(
                        self.status,
                        PlaybackStatus::Loading | PlaybackStatus::Playing | PlaybackStatus::Paused
                    ) {
                        vec![PlaybackEffect::Reanalyze {
                            token: self.session_token,
                            normalize: new_cfg,
                        }]
                    } else {
                        Vec::new()
                    }
                } else if old_cfg.head_ms != new_cfg.head_ms || old_cfg.tail_ms != new_cfg.tail_ms {
                    // O(1) live head/tail update — zero I/O, zero reanalysis, zero interruption!
                    let new_pos = if let Some(summary) = active.analysis.as_mut() {
                        let old_head = summary.target_head_frames;
                        summary.set_target_silence(new_cfg.head_ms, new_cfg.tail_ms);
                        if active.mode == PlaybackMode::AfterVirtual {
                            let remapped = remap_after_position_on_target_change(
                                active.position_frames,
                                old_head,
                                summary.body_frames,
                                summary.target_head_frames,
                                summary.target_tail_frames,
                            );
                            active.total_frames =
                                summary.total_frames_for(WavTimelineMode::AfterVirtual);
                            active.position_frames = remapped.min(active.total_frames);
                            active.position_frames
                        } else {
                            active.position_frames
                        }
                    } else {
                        active.position_frames
                    };
                    vec![PlaybackEffect::UpdateTargetSilence {
                        token: self.session_token,
                        head_ms: new_cfg.head_ms,
                        tail_ms: new_cfg.tail_ms,
                        new_position_frames: new_pos,
                    }]
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn handle_track_requeued(
        &mut self,
        source_id: EntryId,
        input_path: PathBuf,
        normalize: Option<NormalizeConfig>,
    ) -> Vec<PlaybackEffect> {
        let matches_active = self.active.as_ref().is_some_and(|a| {
            a.key == PlaybackTrackKey::ConvertTrack(source_id)
                && matches!(a.context, ActivePlaybackContext::ConvertCompleted { .. })
        });
        if !matches_active {
            return Vec::new();
        }
        let was_playing = matches!(
            self.status,
            PlaybackStatus::Playing | PlaybackStatus::Loading
        );
        // Release any open handle on the completed output file immediately and
        // transition into queued-row virtual preview rules (design §2.5).
        let token = self.next_token();
        let file_name = self
            .active
            .as_ref()
            .map(|a| a.file_name.clone())
            .unwrap_or_default();
        let mode =
            if normalize.is_some() && self.preferred_queued_mode == WavTimelineMode::AfterVirtual {
                PlaybackMode::AfterVirtual
            } else {
                PlaybackMode::Before
            };
        self.active = Some(ActivePlayback {
            key: PlaybackTrackKey::ConvertTrack(source_id),
            file_name,
            mode,
            context: ActivePlaybackContext::ConvertQueued {
                source_id,
                path: input_path.clone(),
                normalize,
                locked_settings: false,
            },
            sample_rate: 0,
            channels: 0,
            position_frames: 0,
            total_frames: 0,
            analysis: None,
            ended_naturally: false,
        });
        if was_playing {
            self.status = PlaybackStatus::Loading;
            vec![
                PlaybackEffect::StopAndReleaseSync,
                PlaybackEffect::LoadAndPlay {
                    token,
                    path: input_path,
                    mode,
                    normalize,
                    start_frame: 0,
                    linear_gain: self.effective_gain(),
                },
            ]
        } else {
            self.status = PlaybackStatus::Paused;
            vec![PlaybackEffect::StopAndReleaseSync]
        }
    }

    fn apply_worker_event(&mut self, event: PlaybackWorkerEvent) -> Vec<PlaybackEffect> {
        match event {
            PlaybackWorkerEvent::Loaded {
                token,
                sample_rate,
                channels,
                total_frames,
                initial_position,
                analysis,
                auto_play,
            } => {
                if token != self.session_token {
                    return Vec::new();
                }
                if let Some(active) = self.active.as_mut() {
                    active.sample_rate = sample_rate;
                    active.channels = channels;
                    let mut summary = analysis.map(|b| *b);
                    if let (
                        Some(ref mut s),
                        ActivePlaybackContext::ConvertQueued {
                            normalize: Some(cur_cfg),
                            ..
                        },
                    ) = (&mut summary, &active.context)
                    {
                        // Keep target silence in sync if head/tail changed while `Loading`.
                        s.set_target_silence(cur_cfg.head_ms, cur_cfg.tail_ms);
                    }
                    let effective_total = match (&summary, active.mode) {
                        (Some(s), PlaybackMode::Before) => s.original_frames,
                        (Some(s), PlaybackMode::AfterVirtual) => {
                            s.total_frames_for(WavTimelineMode::AfterVirtual)
                        }
                        _ => total_frames,
                    };
                    active.total_frames = effective_total;
                    active.position_frames = initial_position.min(effective_total);
                    active.ended_naturally = false;
                    let is_silent = summary.as_ref().is_some_and(|a| a.is_all_silent());
                    active.analysis = summary;
                    self.status = if auto_play {
                        PlaybackStatus::Playing
                    } else {
                        PlaybackStatus::Paused
                    };
                    if is_silent {
                        self.status_announcement = Some(ALL_SILENT_NOTICE_JA.to_owned());
                    }
                }
                Vec::new()
            }
            PlaybackWorkerEvent::Reanalyzed {
                token,
                mut analysis,
                position_frames,
                total_frames,
            } => {
                if token != self.session_token {
                    return Vec::new();
                }
                if let Some(active) = self.active.as_mut() {
                    if let ActivePlaybackContext::ConvertQueued {
                        normalize: Some(cur_cfg),
                        ..
                    } = &active.context
                    {
                        // Preserve any newer head/tail ruler edits made while reanalysis ran.
                        analysis.set_target_silence(cur_cfg.head_ms, cur_cfg.tail_ms);
                    }
                    let effective_total = match active.mode {
                        PlaybackMode::Before => analysis.original_frames,
                        PlaybackMode::AfterVirtual => {
                            analysis.total_frames_for(WavTimelineMode::AfterVirtual)
                        }
                        PlaybackMode::AfterOutput(_) => total_frames,
                    };
                    active.total_frames = effective_total;
                    active.position_frames = position_frames.min(effective_total);
                    active.analysis = Some(*analysis);
                }
                Vec::new()
            }
            PlaybackWorkerEvent::Ended { token } => {
                if token != self.session_token {
                    return Vec::new();
                }
                if let Some(active) = self.active.as_mut() {
                    // Natural end resets position to 0:00.0 while keeping dock open
                    // so the user can replay immediately (design §2.5).
                    active.position_frames = 0;
                    active.ended_naturally = true;
                }
                self.status = PlaybackStatus::Paused;
                self.status_announcement = Some("再生が終わりました".to_owned());
                Vec::new()
            }
            PlaybackWorkerEvent::Failed { token, error } => {
                if token != self.session_token {
                    return Vec::new();
                }
                let reason = error.reason_ja();
                self.status = PlaybackStatus::Error(error);
                self.status_announcement = Some(reason);
                Vec::new()
            }
        }
    }
}

fn format_kind_display(fmt: OutputFormatKind) -> &'static str {
    match fmt {
        OutputFormatKind::Wav => "WAV",
        OutputFormatKind::Mp3 => "MP3",
        OutputFormatKind::Ogg => "OGG",
        OutputFormatKind::Flac => "FLAC",
    }
}

fn clamp_volume(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        DEFAULT_PLAYBACK_VOLUME
    }
}

fn fade_configs_equal(
    a: Option<crate::audio::normalize::FadeOutConfig>,
    b: Option<crate::audio::normalize::FadeOutConfig>,
) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::normalize::FadeOutConfig;
    use crate::error::AppError;

    fn sample_analysis(sr: u32) -> PlaybackAnalysisSummary {
        PlaybackAnalysisSummary {
            sample_rate: sr,
            channels: 2,
            bits_per_sample: 16,
            original_frames: u64::from(sr) * 12,     // 12 s
            detected_head_frames: u64::from(sr) * 2, // 2 s head silence
            detected_tail_frames: u64::from(sr) * 2, // 2 s tail silence
            body_frames: u64::from(sr) * 8,          // 8 s body
            target_head_frames: u64::from(sr) / 2,   // 0.5 s
            target_tail_frames: u64::from(sr),       // 1.0 s
            fade_out_applied: true,
            fade_out_detect_rms_dbfs: Some(-12.0),
            fade_start_body_frame: u64::from(sr) * 6, // last 2 s of 8 s body
            fade_len_frames: u64::from(sr) * 2,
            before_envelope: [128; ENVELOPE_BINS],
            body_envelope: [200; ENVELOPE_BINS],
        }
    }

    fn queued_req(id: u64, normalize: Option<NormalizeConfig>) -> PlaybackTrackRequest {
        PlaybackTrackRequest::ConvertQueued {
            source_id: EntryId(id),
            path: PathBuf::from(format!("C:/music/track_{id}.wav")),
            file_name: format!("track_{id}.wav"),
            normalize,
            locked_settings: false,
        }
    }

    #[test]
    fn queued_first_play_defaults_to_before_and_inherits_after_once_switched() {
        let mut s = PlaybackSession::default();
        assert!(!s.is_dock_visible());
        assert!(!s.needs_periodic_repaint());

        // First play on a queued track starts in `Before` (decision #2).
        let effects = s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, Some(NormalizeConfig::default())),
        )));
        assert_eq!(s.status, PlaybackStatus::Loading);
        assert!(s.is_dock_visible());
        assert!(!s.needs_periodic_repaint());
        assert_eq!(s.active.as_ref().unwrap().mode, PlaybackMode::Before);
        let token1 = s.session_token();
        assert!(matches!(
            effects.as_slice(),
            [PlaybackEffect::LoadAndPlay {
                token,
                mode: PlaybackMode::Before,
                ..
            }] if *token == token1
        ));

        // Finish loading.
        let summary = sample_analysis(48_000);
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token: token1,
            sample_rate: 48_000,
            channels: 2,
            total_frames: summary.original_frames,
            initial_position: 0,
            analysis: Some(Box::new(summary)),
            auto_play: true,
        }));
        assert_eq!(s.status, PlaybackStatus::Playing);
        assert!(s.needs_periodic_repaint());

        // Advance into the body (4 s = 2 s head + 2 s body) and switch to AfterVirtual.
        s.sync_live_position(token1, 48_000 * 4);
        let sw = s.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter));
        assert_eq!(s.preferred_queued_mode, WavTimelineMode::AfterVirtual);
        assert_eq!(s.active.as_ref().unwrap().mode, PlaybackMode::AfterVirtual);
        // Body offset 2 s + target_head 0.5 s = 2.5 s (120 000 frames).
        assert_eq!(s.active.as_ref().unwrap().position_frames, 120_000);
        assert!(matches!(
            sw.as_slice(),
            [PlaybackEffect::SwitchMode {
                mode: PlaybackMode::AfterVirtual,
                target_frame: 120_000,
                start_playing: true,
                ..
            }]
        ));

        // Playing a different queued track now inherits `AfterVirtual`!
        let next = s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(2, Some(NormalizeConfig::default())),
        )));
        assert_eq!(s.active.as_ref().unwrap().mode, PlaybackMode::AfterVirtual);
        assert!(matches!(
            next.as_slice(),
            [PlaybackEffect::LoadAndPlay {
                mode: PlaybackMode::AfterVirtual,
                ..
            }]
        ));
    }

    #[test]
    fn normalize_off_disables_after_virtual_with_clear_japanese_reason() {
        let mut s = PlaybackSession {
            preferred_queued_mode: WavTimelineMode::AfterVirtual,
            ..Default::default()
        };
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, None),
        )));
        let active = s.active.as_ref().unwrap();
        assert_eq!(active.mode, PlaybackMode::Before);
        assert!(!active.can_select_after());
        assert_eq!(
            active.after_disabled_reason_ja(),
            Some(AFTER_DISABLED_NORMALIZE_OFF_JA)
        );
        // Attempting to toggle A/B is a safe no-op.
        let effects = s.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter));
        assert!(effects.is_empty());
        assert_eq!(s.active.as_ref().unwrap().mode, PlaybackMode::Before);
    }

    #[test]
    fn completed_track_defaults_to_after_output_and_switches_formats_and_before() {
        let mut s = PlaybackSession::default();
        let req = PlaybackTrackRequest::ConvertCompleted {
            source_id: EntryId(10),
            input_path: PathBuf::from("C:/music/orig.wav"),
            file_name: "orig.wav".into(),
            outputs: vec![
                CompletedOutputTrack {
                    format: OutputFormatKind::Wav,
                    path: PathBuf::from("C:/music/orig.nomayeah.wav"),
                },
                CompletedOutputTrack {
                    format: OutputFormatKind::Mp3,
                    path: PathBuf::from("C:/music/orig.nomayeah.mp3"),
                },
            ],
            initial_format: Some(OutputFormatKind::Mp3),
            normalize: None, // even with normalize off, real MP3 output can be previewed!
            timing: None,
        };
        let eff = s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(req)));
        assert_eq!(
            s.active.as_ref().unwrap().mode,
            PlaybackMode::AfterOutput(OutputFormatKind::Mp3)
        );
        assert!(s.active.as_ref().unwrap().can_select_after());
        assert!(matches!(
            eff.as_slice(),
            [PlaybackEffect::LoadAndPlay {
                mode: PlaybackMode::AfterOutput(OutputFormatKind::Mp3),
                path,
                ..
            }] if path.ends_with("orig.nomayeah.mp3")
        ));

        let token = s.session_token();
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token,
            sample_rate: 48_000,
            channels: 2,
            total_frames: 480_000,
            initial_position: 0,
            analysis: None,
            auto_play: true,
        }));

        // Switch to WAV output format.
        let sw_wav = s.apply(PlaybackInput::Command(PlaybackCommand::SelectOutputFormat(
            OutputFormatKind::Wav,
        )));
        assert!(matches!(
            sw_wav.as_slice(),
            [PlaybackEffect::SwitchMode {
                mode: PlaybackMode::AfterOutput(OutputFormatKind::Wav),
                path_override: Some(p),
                ..
            }] if p.ends_with("orig.nomayeah.wav")
        ));

        // Toggle to Before (original WAV).
        let sw_before = s.apply(PlaybackInput::Command(PlaybackCommand::ToggleBeforeAfter));
        assert!(matches!(
            sw_before.as_slice(),
            [PlaybackEffect::SwitchMode {
                mode: PlaybackMode::Before,
                path_override: Some(p),
                ..
            }] if p.ends_with("orig.wav")
        ));
    }

    #[test]
    fn jump_head_and_jump_tail_seek_and_resume_from_pause() {
        let mut s = PlaybackSession::default();
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, Some(NormalizeConfig::default())),
        )));
        let token = s.session_token();
        let summary = sample_analysis(48_000);
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token,
            sample_rate: 48_000,
            channels: 2,
            total_frames: summary.original_frames,
            initial_position: 0,
            analysis: Some(Box::new(summary)),
            auto_play: true,
        }));
        s.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
            PlaybackMode::AfterVirtual,
        )));
        s.apply(PlaybackInput::Command(PlaybackCommand::Pause));
        assert_eq!(s.status, PlaybackStatus::Paused);
        assert!(!s.needs_periodic_repaint());

        // JumpTail resumes playback at fade_start (0.5 s + 6 s) - 1 s = 5.5 s = 264 000 frames.
        let tail_eff = s.apply(PlaybackInput::Command(PlaybackCommand::JumpTail));
        assert_eq!(s.status, PlaybackStatus::Playing);
        assert_eq!(s.active.as_ref().unwrap().position_frames, 264_000);
        assert!(matches!(
            tail_eff.as_slice(),
            [PlaybackEffect::Seek {
                frame: 264_000,
                resume_if_paused: true,
                ..
            }]
        ));

        // JumpHead seeks to 0.
        let head_eff = s.apply(PlaybackInput::Command(PlaybackCommand::JumpHead));
        assert_eq!(s.active.as_ref().unwrap().position_frames, 0);
        assert!(matches!(
            head_eff.as_slice(),
            [PlaybackEffect::Seek {
                frame: 0,
                resume_if_paused: true,
                ..
            }]
        ));
    }

    #[test]
    fn live_settings_update_uses_o1_for_ms_and_reanalyze_for_fade_and_falls_back_on_off() {
        let mut s = PlaybackSession::default();
        let cfg = NormalizeConfig::default();
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, Some(cfg)),
        )));
        let token = s.session_token();
        let summary = sample_analysis(48_000);
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token,
            sample_rate: 48_000,
            channels: 2,
            total_frames: summary.original_frames,
            initial_position: 0,
            analysis: Some(Box::new(summary)),
            auto_play: true,
        }));
        s.apply(PlaybackInput::Command(PlaybackCommand::SetMode(
            PlaybackMode::AfterVirtual,
        )));
        // Move to 1.5 s (0.5 s head + 1.0 s into body).
        s.sync_live_position(token, 72_000);

        // 1) Change head_ms from 500 -> 250 ms: O(1) UpdateTargetSilence, body pos kept!
        let mut ms_cfg = cfg;
        ms_cfg.head_ms = 250;
        let eff = s.apply(PlaybackInput::Command(
            PlaybackCommand::UpdateNormalizeSettings(Some(ms_cfg)),
        ));
        assert!(matches!(
            eff.as_slice(),
            [PlaybackEffect::UpdateTargetSilence {
                head_ms: 250,
                tail_ms: 1000,
                new_position_frames: 60_000,
                ..
            }]
        ));
        assert_eq!(s.active.as_ref().unwrap().position_frames, 60_000);

        // 2) Enable auto fade-out -> background Reanalyze without stopping.
        let mut fade_cfg = ms_cfg;
        fade_cfg.fade_out = Some(FadeOutConfig::default());
        let eff = s.apply(PlaybackInput::Command(
            PlaybackCommand::UpdateNormalizeSettings(Some(fade_cfg)),
        ));
        assert_eq!(s.status, PlaybackStatus::Playing);
        assert!(matches!(eff.as_slice(), [PlaybackEffect::Reanalyze { .. }]));

        // 3) Disable normalization -> smoothly switch back to Before without stopping.
        let eff = s.apply(PlaybackInput::Command(
            PlaybackCommand::UpdateNormalizeSettings(None),
        ));
        assert_eq!(s.status, PlaybackStatus::Playing);
        assert_eq!(s.active.as_ref().unwrap().mode, PlaybackMode::Before);
        assert!(matches!(
            eff.as_slice(),
            [PlaybackEffect::SwitchMode {
                mode: PlaybackMode::Before,
                start_playing: true,
                ..
            }]
        ));
    }

    #[test]
    fn stop_for_write_and_stale_worker_events_and_device_errors_behave_safely() {
        let mut s = PlaybackSession::default();
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, Some(NormalizeConfig::default())),
        )));
        let stale_token = s.session_token();

        // StopForWrite emits synchronous handle-release effect and closes dock.
        let stop_eff = s.apply(PlaybackInput::Command(PlaybackCommand::StopForWrite));
        assert_eq!(s.status, PlaybackStatus::Stopped);
        assert!(!s.is_dock_visible());
        assert!(!s.needs_periodic_repaint());
        assert!(matches!(
            stop_eff.as_slice(),
            [PlaybackEffect::StopAndReleaseSync]
        ));

        // Stale Loaded / Failed events from the previous token are ignored.
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token: stale_token,
            sample_rate: 48_000,
            channels: 2,
            total_frames: 48_000,
            initial_position: 0,
            analysis: None,
            auto_play: true,
        }));
        assert_eq!(s.status, PlaybackStatus::Stopped);

        // Start a new track and simulate device disconnect error.
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(2, None),
        )));
        let live_token = s.session_token();
        let err = ProcessingError::from(&AppError::PlaybackDeviceDisconnected("unplugged".into()));
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Failed {
            token: live_token,
            error: err.clone(),
        }));
        assert_eq!(s.status, PlaybackStatus::Error(err));
        assert!(s.is_dock_visible()); // Error stays visible in dock until user closes.
        assert!(!s.needs_periodic_repaint()); // Gate A24: zero repaints in Error state.
        assert!(s.status_announcement().unwrap().contains("切断されました"));
    }

    #[test]
    fn natural_end_resets_position_to_zero_and_keeps_dock_open_with_zero_repaints() {
        let mut s = PlaybackSession::default();
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, None),
        )));
        let token = s.session_token();
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token,
            sample_rate: 48_000,
            channels: 2,
            total_frames: 48_000,
            initial_position: 0,
            analysis: None,
            auto_play: true,
        }));
        s.sync_live_position(token, 47_000);
        // Live position sync must not overwrite discrete screen-reader announcements.
        s.apply(PlaybackInput::Command(PlaybackCommand::ClearAnnouncement));
        s.sync_live_position(token, 47_500);
        assert!(s.status_announcement().is_none());

        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Ended { token }));
        assert_eq!(s.status, PlaybackStatus::Paused);
        assert!(s.is_dock_visible());
        assert!(!s.needs_periodic_repaint());
        assert_eq!(s.active.as_ref().unwrap().position_frames, 0);

        // Pressing PlayTrack on the same track resumes from 0 cleanly.
        let eff = s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            queued_req(1, None),
        )));
        assert_eq!(s.status, PlaybackStatus::Playing);
        assert!(matches!(
            eff.as_slice(),
            [PlaybackEffect::Resume {
                position_frames: 0,
                ..
            }]
        ));
    }

    #[test]
    fn metadata_track_disables_ab_and_jumps_and_stops_on_removal() {
        let mut s = PlaybackSession::default();
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::MetadataTrack {
                entry_id: MetadataEntryId(7),
                path: PathBuf::from("C:/music/song.wav"),
                file_name: "song.wav".into(),
                format: AudioFormat::Wav,
            },
        )));
        let active = s.active.as_ref().unwrap();
        assert!(!active.supports_ab_and_jumps());
        assert!(!active.can_select_after());
        assert!(s
            .apply(PlaybackInput::Command(PlaybackCommand::JumpHead))
            .is_empty());
        assert!(s
            .apply(PlaybackInput::Command(PlaybackCommand::JumpTail))
            .is_empty());

        let eff = s.apply(PlaybackInput::Command(
            PlaybackCommand::OnMetadataTracksRemoved(vec![MetadataEntryId(7)]),
        ));
        assert_eq!(s.status, PlaybackStatus::Stopped);
        assert!(matches!(eff.as_slice(), [PlaybackEffect::Stop]));
    }

    #[test]
    fn requeue_track_releases_output_and_resumes_cleanly_as_queued_preview() {
        let mut s = PlaybackSession::default();
        let req = PlaybackTrackRequest::ConvertCompleted {
            source_id: EntryId(9),
            input_path: PathBuf::from("C:/music/orig.wav"),
            file_name: "orig.wav".into(),
            outputs: vec![CompletedOutputTrack {
                format: OutputFormatKind::Wav,
                path: PathBuf::from("C:/music/orig.nomayeah.wav"),
            }],
            initial_format: Some(OutputFormatKind::Wav),
            normalize: Some(NormalizeConfig::default()),
            timing: None,
        };
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(req)));
        let tok = s.session_token();
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token: tok,
            sample_rate: 48_000,
            channels: 2,
            total_frames: 48_000,
            initial_position: 0,
            analysis: None,
            auto_play: true,
        }));
        s.apply(PlaybackInput::Command(PlaybackCommand::Pause));

        // Requeue while paused: emits StopAndReleaseSync and stays paused in queued context.
        let eff = s.apply(PlaybackInput::Command(PlaybackCommand::OnTrackRequeued {
            source_id: EntryId(9),
            input_path: PathBuf::from("C:/music/orig.wav"),
            normalize: Some(NormalizeConfig::default()),
        }));
        assert!(matches!(
            eff.as_slice(),
            [PlaybackEffect::StopAndReleaseSync]
        ));
        assert_eq!(s.status, PlaybackStatus::Paused);

        // Resuming after requeue must issue a fresh LoadAndPlay (never a dead Resume).
        let resume_eff = s.apply(PlaybackInput::Command(PlaybackCommand::Resume));
        assert_eq!(s.status, PlaybackStatus::Loading);
        assert!(matches!(
            resume_eff.as_slice(),
            [PlaybackEffect::LoadAndPlay { path, .. }] if path.ends_with("orig.wav")
        ));
    }

    #[test]
    fn detail_drawer_play_of_another_format_switches_instead_of_pausing() {
        let mut s = PlaybackSession::default();
        let outputs = vec![
            CompletedOutputTrack {
                format: OutputFormatKind::Wav,
                path: PathBuf::from("C:/music/a.nomayeah.wav"),
            },
            CompletedOutputTrack {
                format: OutputFormatKind::Mp3,
                path: PathBuf::from("C:/music/a.nomayeah.mp3"),
            },
        ];
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertCompleted {
                source_id: EntryId(3),
                input_path: PathBuf::from("C:/music/a.wav"),
                file_name: "a.wav".into(),
                outputs: outputs.clone(),
                initial_format: Some(OutputFormatKind::Wav),
                normalize: None,
                timing: None,
            },
        )));
        let tok = s.session_token();
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token: tok,
            sample_rate: 48_000,
            channels: 2,
            total_frames: 48_000,
            initial_position: 0,
            analysis: None,
            auto_play: true,
        }));

        // Clicking play on MP3 inside the detail drawer for the SAME source_id switches to MP3.
        let eff = s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertCompleted {
                source_id: EntryId(3),
                input_path: PathBuf::from("C:/music/a.wav"),
                file_name: "a.wav".into(),
                outputs,
                initial_format: Some(OutputFormatKind::Mp3),
                normalize: None,
                timing: None,
            },
        )));
        assert_eq!(
            s.active.as_ref().unwrap().mode,
            PlaybackMode::AfterOutput(OutputFormatKind::Mp3)
        );
        assert!(matches!(
            eff.as_slice(),
            [PlaybackEffect::LoadAndPlay {
                mode: PlaybackMode::AfterOutput(OutputFormatKind::Mp3),
                ..
            }]
        ));
    }

    #[test]
    fn locked_plan_settings_in_sc11_ignore_live_sidebar_updates() {
        let mut s = PlaybackSession::default();
        let cfg = NormalizeConfig::default();
        s.apply(PlaybackInput::Command(PlaybackCommand::PlayTrack(
            PlaybackTrackRequest::ConvertQueued {
                source_id: EntryId(4),
                path: PathBuf::from("C:/music/a.wav"),
                file_name: "a.wav".into(),
                normalize: Some(cfg),
                locked_settings: true,
            },
        )));
        let tok = s.session_token();
        let summary = sample_analysis(48_000);
        s.apply(PlaybackInput::Worker(PlaybackWorkerEvent::Loaded {
            token: tok,
            sample_rate: 48_000,
            channels: 2,
            total_frames: summary.original_frames,
            initial_position: 0,
            analysis: Some(Box::new(summary)),
            auto_play: true,
        }));

        let mut modified = cfg;
        modified.head_ms = 2_000;
        let eff = s.apply(PlaybackInput::Command(
            PlaybackCommand::UpdateNormalizeSettings(Some(modified)),
        ));
        assert!(
            eff.is_empty(),
            "SC-11 locked preview must ignore sidebar edits"
        );
    }
}
