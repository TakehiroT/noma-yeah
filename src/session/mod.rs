//! The queue's domain model, ported from `src/hooks/useWavProcessor.ts`.
//!
//! [`Session::apply`] is a pure reducer: it takes what the user did
//! ([`Command`]) or what the background thread reported ([`WorkerEvent`]),
//! updates the state and returns the [`Effect`]s the caller must run. It
//! never touches the filesystem or a thread; [`worker`] executes the effects.

pub mod metadata;
pub mod playback;
mod settings;
#[cfg(not(nomayeah_shard_skip_session_tests))]
#[cfg(test)]
mod tests;
pub mod tracksheet;
pub mod worker;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use crate::audio::normalize::NormalizeConfig;
use crate::error::{AppResult, ProcessingError};
use crate::metadata::actions::{evaluate_actions, ActionSkipNotice, TagAction};
use crate::metadata::model::{FieldPatch, FileMetadataSnapshot, TagPatch, TrackMetadata};
use crate::metadata::template::Template;
use crate::pipeline::plan::windows_path_key;
use crate::pipeline::{
    compose_conversion_patch, ConvertAudioReport, ConvertJob, OutputFormatKind,
    OutputMetadataOptions, PlannedConversionMetadata, PlannedOutput,
};
use crate::selection::{InputIssue, WavItem};

pub use settings::{FadeOut, FormatSet, Mp3Mode, Settings, SilenceMs};
pub use tracksheet::{
    inherits_input_tags, mismatch_reason_ja, prune_noop_patch, render_output_stem,
    resolve_track_metadata, rule_label_ja, text_metadata, EditScope, InputMetadata,
    MetadataFieldKey, OutputNameError, ResolvedArtwork, ResolvedField, ResolvedTrackMetadata,
    SilenceChangeKind, SilenceEdgeResult, SilenceOutcome, SilenceTarget, SlotState, TagLayer,
    TrackFailure, TrackFormatSlot, TrackRow, TrackSelection, TrackSilenceResult,
    OUTPUT_NAME_REPLACEMENT,
};

/// Undo depth of conversion-side tag edits (the Tag Edit workspace keeps 200 too).
const MAX_EDIT_UNDO: usize = 200;

/// One track's result under the conversion rules: the rule layer of §4.1.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleOutcome {
    /// Changes the rules make, relative to the base tags the outputs inherit.
    pub patch: TagPatch,
    /// Rules that could not be applied to this track, with machine-readable reasons.
    pub skipped: Vec<ActionSkipNotice>,
}

/// The tag-editing state that conversion-side Undo and Redo restore (§4.6, §8.2 #7).
#[derive(Debug, Clone, Default)]
struct EditSnapshot {
    batch: TagPatch,
    overrides: HashMap<EntryId, TagPatch>,
    rules: Vec<TagAction>,
    output_name_template: Option<String>,
}

/// Checks that rules parse (patterns, formats, regexes) before they enter a session.
pub fn check_rules(rules: &[TagAction]) -> AppResult<()> {
    evaluate_actions(&[], rules).map(|_| ())
}

/// Stable for the life of the session; never reused after a row is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryId(pub u64);

/// Where a row came from. `path` is `None` for a selection issue that carried none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub path: Option<PathBuf>,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub id: EntryId,
    /// Original track ID before per-format expansion; shared by all format rows of one track.
    pub source_id: EntryId,
    pub source: Source,
    pub size: u64,
    /// Input WAV metadata and audio stream info read asynchronously on the worker (§8.2 #1).
    pub input_metadata: InputMetadata,
    /// Fixed at planning time; a row that was never planned has none.
    pub output_format: Option<OutputFormatKind>,
    pub planned_output: Option<PathBuf>,
    /// Target head/tail silence applied when this entry finished with normalization on (§7 #2).
    pub applied_silence_target: Option<SilenceTarget>,
    /// Full normalization config (target silence, threshold, auto-fade) captured when this
    /// entry finished so completed-row A/B playback and `[末尾]` jumps stay pinned to this
    /// row's own conversion settings even after later batches run with different settings.
    pub applied_normalize: Option<NormalizeConfig>,
    pub status: Status,
}

/// A report and an error can never be held at once.
#[derive(Debug, Clone)]
pub enum Status {
    Queued,
    Processing,
    Done(ConvertAudioReport),
    Failed(ProcessingError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
}

/// Totals of the latest run over the whole queue. Rows never attempted
/// (still queued, or rejected at selection) are not counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub succeeded: usize,
    pub failed: usize,
    pub total: usize,
    /// Output file (not folder) of the first success, for "reveal in Explorer".
    pub output_path: Option<PathBuf>,
    /// `true` when the user stopped a conversion while queued items remained unstarted.
    pub stopped: bool,
}

#[derive(Debug, Clone)]
pub struct PlannedEntry {
    pub id: EntryId,
    pub input: PathBuf,
    pub output: PathBuf,
    pub format: OutputFormatKind,
    /// Conversion-time metadata patch snapshotted when this entry was planned.
    pub metadata_patch: Option<TagPatch>,
    /// Planned before/after metadata diff, resolved tags, warnings, and C2PA removals (§8.2 #5).
    pub planned_metadata: Option<PlannedConversionMetadata>,
}

/// A previewed run. `settings` is the snapshot the run will use, whatever the
/// live settings become before it starts.
#[derive(Debug, Clone)]
pub struct Plan {
    pub settings: Settings,
    pub entries: Vec<PlannedEntry>,
    /// Whether this preview started from a fresh run (`true`) or a retry (`false`).
    fresh: bool,
    /// The queue before per-format expansion; `CancelPlan` puts it back.
    restore: Vec<FileEntry>,
    /// Previous snapshotted per-entry patches before this preview; `CancelPlan` puts them back.
    restore_patches: HashMap<EntryId, TagPatch>,
}

/// Previous `Phase::Ready` state held while `Command::ReplanOutputDir` is in flight,
/// so a planning failure or stop restores the confirmation screen cleanly.
#[derive(Debug, Clone)]
struct ReplanRollback {
    plan: Plan,
    files: Vec<FileEntry>,
    last_run_patches: HashMap<EntryId, TagPatch>,
    last_run_settings: Option<Settings>,
}

/// One row of an in-flight planning request, after per-format expansion.
#[derive(Debug, Clone)]
struct PlanRow {
    /// The queue row this one came from; the first row of a source keeps its id.
    source: EntryId,
    id: EntryId,
    format: OutputFormatKind,
    input: PathBuf,
    input_metadata: InputMetadata,
    metadata_patch: Option<TagPatch>,
    output_stem: Option<String>,
    /// Japanese notes for the confirm view (rules that did not apply to this track).
    notes: Vec<String>,
}

/// Context of the planning request a `Planned` event answers. The React hook
/// kept this in a closure.
#[derive(Debug, Clone)]
pub struct PendingPlan {
    settings: Settings,
    rows: Vec<PlanRow>,
    fresh: bool,
    /// When `true`, a clean plan transitions straight through `Ready` into `Running`.
    auto_start: bool,
    rollback: Option<Box<ReplanRollback>>,
}

#[derive(Debug, Clone, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// Output names are being planned; `stop_requested` is React's `stopping`.
    Planning {
        stop_requested: bool,
        pending: PendingPlan,
    },
    Ready(Plan),
    Running {
        plan: Plan,
        /// Index of the item in flight (all earlier ones are finished).
        cursor: usize,
        progress: Progress,
        stop_requested: bool,
    },
}

#[derive(Debug, Default)]
pub struct Session {
    pub files: Vec<FileEntry>,
    pub phase: Phase,
    pub last_summary: Option<RunSummary>,
    /// Snapshot of the latest fresh (non-retry) plan; retries reuse it.
    pub last_run_settings: Option<Settings>,
    /// Selected track IDs (`source_id`) in the conversion track sheet (§4.4).
    pub selection: TrackSelection,
    /// Batch-wide metadata patch applied to every queued file during conversion.
    pub batch_metadata_patch: TagPatch,
    /// Per-track metadata patch overrides overlaid on top of `batch_metadata_patch` (keyed by `source_id`).
    pub metadata_overrides: HashMap<EntryId, TagPatch>,
    /// Per-row snapshotted patches from the latest plan so retries reuse them.
    last_run_patches: HashMap<EntryId, TagPatch>,
    /// Output name format of the latest fresh plan; retries reuse it like the settings.
    last_run_output_template: Option<String>,
    /// Rules that also apply to tracks added later (`transform_actions`, §4.6).
    rules: Vec<TagAction>,
    /// Output file name format (`filename_template`, §4.9); `None` keeps input names.
    output_name_template: Option<String>,
    /// `rules` evaluated over the whole queue, keyed by track (`source_id`).
    rule_outcomes: HashMap<EntryId, RuleOutcome>,
    /// Outputs inherit no input tags (copy off, no WAV), so rules read blank tags.
    rules_read_blank_tags: bool,
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    /// Consecutive edits with the same key (one inspector field) form one Undo step.
    undo_coalesce: Option<String>,
    next_id: u64,
    /// Counts the inputs that may have changed what the UI derives from the session.
    revision: u64,
    /// Planning error captured when `ReplanOutputDir` rolls back to the previous `Ready` plan.
    last_plan_error: Option<ProcessingError>,
}

#[derive(Debug)]
pub enum Command {
    Add(Vec<WavItem>, Vec<InputIssue>),
    Remove(EntryId),
    /// Removes all currently selected tracks from the queue (idle only).
    RemoveSelected,
    /// Updates the batch-wide conversion metadata patch directly (idle only).
    SetBatchMetadataPatch(Box<TagPatch>),
    /// Sets or clears a per-file conversion metadata patch override directly (idle only).
    SetFileMetadataOverride(EntryId, Option<Box<TagPatch>>),
    /// Applies a tag edit to either the common batch layer or selected editable tracks,
    /// automatically normalizing unchanged values back to `Keep` (idle only; A15, A17).
    ApplyMetadataEdit {
        scope: EditScope,
        patch: Box<TagPatch>,
    },
    /// Reverts a single field back to the input WAV's value (idle only; §4.5).
    RevertMetadataField {
        scope: EditScope,
        field: MetadataFieldKey,
    },
    /// Reverts a custom tag key back to the input WAV's value (idle only).
    RevertCustomTag {
        scope: EditScope,
        key: String,
    },
    /// Clears both batch and per-file conversion metadata patches (idle only).
    ClearMetadataPatches,
    /// Puts a tool's per-track results into each track's individual layer, as one
    /// Undo step (idle only; §4.6).
    ApplyTrackPatches(Vec<(EntryId, TagPatch)>),
    /// Adds a rule that also applies to tracks added later (idle only; §4.6).
    AddRule(TagAction),
    /// Removes the rule at this index (idle only).
    RemoveRule(usize),
    /// Sets or clears the output file name format (idle only; §4.9).
    SetOutputNameTemplate(Option<String>),
    /// Replaces every rule and the output name format, as a preset does (idle only; G5).
    SetRules {
        rules: Vec<TagAction>,
        output_name_template: Option<String>,
    },
    /// Whether outputs inherit input tags (`copy_metadata` or a WAV output); rules read
    /// the same base so the table shows what will be written.
    SetInputTagsInherited(bool),
    /// Conversion-side Undo and Redo of tag edits, tool results and rules (idle only).
    Undo,
    Redo,
    /// Track sheet selection commands (§4.4).
    SelectOnly(EntryId),
    ToggleSelect(EntryId),
    SelectRange(EntryId),
    SelectAll,
    ClearSelection,
    /// Plans the queued rows when idle, starts the previewed run when ready.
    ProcessAll(Settings),
    /// Plans the queued rows with optional immediate execution (`auto_start = true` for v2
    /// 「変換を開始」; `auto_start = false` for optional 「出力内容を確認…」 preview).
    BeginPlan {
        settings: Settings,
        auto_start: bool,
    },
    RetryFailed(Settings),
    /// Plans retryable failures and starts converting immediately once the plan succeeds.
    RetryFailedDirect(Settings),
    /// Changes the destination folder while previewing `Phase::Ready` and replans live.
    ReplanOutputDir(Option<PathBuf>),
    Stop,
    CancelPlan,
    /// Returns one completed or failed-conversion track back to the queued state (idle only; §2.7 #3).
    RequeueTrack(EntryId),
    /// Returns every completed or failed-conversion track back to the queued state (idle only; §2.7 #3).
    RequeueAllCompleted,
    Reset,
}

#[derive(Debug)]
pub enum WorkerEvent {
    MetadataRead(Vec<(EntryId, Result<Box<FileMetadataSnapshot>, String>)>),
    Planned(Result<Vec<PlannedBatch>, ProcessingError>),
    ItemStarted(EntryId),
    ItemFinished(EntryId, Result<ConvertAudioReport, ProcessingError>),
    RunEnded,
}

#[derive(Debug)]
pub enum Input {
    Command(Command),
    Event(WorkerEvent),
}

impl From<Command> for Input {
    fn from(command: Command) -> Self {
        Self::Command(command)
    }
}

impl From<WorkerEvent> for Input {
    fn from(event: WorkerEvent) -> Self {
        Self::Event(event)
    }
}

/// Work the caller must hand to the [`worker::Worker`].
#[derive(Debug)]
pub enum Effect {
    ReadMetadata(Vec<(EntryId, PathBuf)>),
    Plan(PlanRequest),
    Run(RunRequest),
    SignalStop,
}

/// Inputs to plan, one batch per output format in order of first appearance.
#[derive(Debug, Clone)]
pub struct PlanRequest {
    pub batches: Vec<PlanBatch>,
    pub append_suffix: bool,
    pub output_dir: Option<PathBuf>,
    pub copy_metadata: bool,
    pub keep_c2pa: bool,
    pub metadata_options: OutputMetadataOptions,
}

#[derive(Debug, Clone)]
pub struct PlanBatch {
    pub format: OutputFormatKind,
    pub inputs: Vec<PathBuf>,
    /// Pre-loaded input metadata snapshots aligned with `inputs`.
    pub snapshots: Vec<InputMetadata>,
    /// Effective per-entry metadata patches aligned with `inputs`.
    pub metadata_patches: Vec<Option<TagPatch>>,
    /// Output file stems rendered from the name format, aligned with `inputs`;
    /// `None` keeps the input names (§4.9).
    pub output_stems: Option<Vec<String>>,
}

/// The planner's answer for one batch, one output per input, in input order.
#[derive(Debug, Clone)]
pub struct PlannedBatch {
    pub format: OutputFormatKind,
    pub outputs: Vec<PlannedOutput>,
    /// Planned per-input metadata diffs aligned with `outputs` (§8.2 #5).
    pub metadata: Vec<PlannedConversionMetadata>,
}

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub jobs: Vec<RunJob>,
}

#[derive(Debug, Clone)]
pub struct RunJob {
    pub id: EntryId,
    pub job: ConvertJob,
}

/// A row that planning or retrying acts on.
struct Target {
    id: EntryId,
    source_id: EntryId,
    path: PathBuf,
    format: Option<OutputFormatKind>,
    input_metadata: InputMetadata,
}

impl Target {
    fn of(file: &FileEntry) -> Option<Self> {
        Some(Self {
            id: file.id,
            source_id: file.source_id,
            path: file.source.path.clone()?,
            format: file.output_format,
            input_metadata: file.input_metadata.clone(),
        })
    }
}

fn invalid_plan(path: Option<PathBuf>, detail: &str) -> ProcessingError {
    ProcessingError {
        code: "invalid_plan",
        stage: "planning",
        path,
        detail: detail.to_owned(),
        retryable: true,
    }
}

impl PendingPlan {
    /// Checks the planner's answer against the rows. `Ok(None)` means a stop
    /// was requested, so the answer is discarded.
    fn resolve(
        &self,
        result: Result<Vec<PlannedBatch>, ProcessingError>,
        stop_requested: bool,
    ) -> Result<Option<Vec<(EntryId, PlannedEntry)>>, ProcessingError> {
        let mut outputs = HashMap::new();
        let mut metadata_map: HashMap<(OutputFormatKind, String), PlannedConversionMetadata> =
            HashMap::new();
        for batch in result? {
            let expected = self
                .rows
                .iter()
                .filter(|row| row.format == batch.format)
                .count();
            if batch.outputs.len() != expected {
                return Err(invalid_plan(None, "出力計画の項目数が一覧と一致しません。"));
            }
            let paired_metadata = batch.metadata.len() == batch.outputs.len();
            let mut meta_iter = batch.metadata.into_iter();
            for planned in batch.outputs {
                let key = (batch.format, windows_path_key(&planned.input));
                outputs.insert(key.clone(), planned.output);
                if paired_metadata {
                    if let Some(meta) = meta_iter.next() {
                        metadata_map.insert(key, meta);
                    }
                }
            }
            if !paired_metadata {
                for meta in meta_iter {
                    metadata_map.insert((batch.format, windows_path_key(&meta.input)), meta);
                }
            }
        }
        if stop_requested {
            return Ok(None);
        }
        self.rows
            .iter()
            .map(|row| {
                let key = (row.format, windows_path_key(&row.input));
                let output = outputs.get(&key).ok_or_else(|| {
                    invalid_plan(
                        Some(row.input.clone()),
                        "出力計画に入力ファイルが含まれていません。",
                    )
                })?;
                let mut planned_metadata = metadata_map.remove(&key);
                if let Some(meta) = planned_metadata.as_mut() {
                    for note in &row.notes {
                        if !meta.warnings.contains(note) {
                            meta.warnings.push(note.clone());
                        }
                        if !meta.diff.warnings.contains(note) {
                            meta.diff.warnings.push(note.clone());
                        }
                    }
                }
                let entry = PlannedEntry {
                    id: row.id,
                    input: row.input.clone(),
                    output: output.clone(),
                    format: row.format,
                    metadata_patch: row.metadata_patch.clone(),
                    planned_metadata,
                };
                Ok((row.source, entry))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }
}

impl Plan {
    fn run_request(&self) -> RunRequest {
        let settings = &self.settings;
        RunRequest {
            jobs: self
                .entries
                .iter()
                .map(|entry| RunJob {
                    id: entry.id,
                    job: ConvertJob {
                        input: entry.input.clone(),
                        output: entry.output.clone(),
                        normalize: settings.normalize_config(),
                        format: settings.output_format(entry.format),
                        copy_metadata: settings.copy_metadata,
                        keep_c2pa: settings.keep_c2pa,
                        metadata_patch: entry.metadata_patch.clone(),
                        metadata_options: settings.metadata_options,
                    },
                })
                .collect(),
        }
    }
}

/// Undo key of one inspector edit: the inspector sends an edit per keystroke, and
/// consecutive edits of the same fields in the same scope form one Undo step.
/// Artwork changes never merge.
fn edit_coalesce_key(scope: &EditScope, patch: &TagPatch) -> Option<String> {
    if !patch.pictures.is_keep() {
        return None;
    }
    let mut fields: Vec<&str> = Vec::new();
    macro_rules! touched {
        ($($name:ident),*) => {
            $(if !patch.$name.is_keep() {
                fields.push(stringify!($name));
            })*
        };
    }
    touched!(
        title,
        artist,
        album,
        album_artist,
        track_number,
        track_total,
        disc_number,
        disc_total,
        date,
        genre,
        composer,
        comment,
        lyrics,
        bpm,
        initial_key,
        copyright,
        publisher,
        isrc,
        encoder
    );
    fields.extend(
        patch
            .custom
            .iter()
            .filter(|(_, value)| !value.is_keep())
            .map(|(key, _)| key.as_str()),
    );
    Some(format!("{scope:?}|{}", fields.join(",")))
}

/// Rows rejected while selecting (duplicates, non-WAV, folders); rules skip them.
fn is_selection_error(file: &FileEntry) -> bool {
    matches!(&file.status, Status::Failed(error) if error.stage == "selection")
}

/// Rows that went through the pipeline. Selection-stage errors (duplicates,
/// non-WAV, folders) never did, and queued rows were not reached.
fn was_attempted(file: &FileEntry) -> bool {
    match &file.status {
        Status::Done(_) => true,
        Status::Failed(error) => error.stage != "selection",
        Status::Queued | Status::Processing => false,
    }
}

fn trim_trailing_win_sep(key: &str) -> &str {
    // Preserve drive root (`c:\`) while normalizing trailing slashes on ordinary paths.
    if key.len() > 3 {
        key.trim_end_matches('\\')
    } else {
        key
    }
}

fn path_is_same_or_ancestor(dir: &std::path::Path, candidate: &std::path::Path) -> bool {
    let dir_key = windows_path_key(dir);
    let cand_key = windows_path_key(candidate);
    let dir_norm = trim_trailing_win_sep(&dir_key);
    let cand_norm = trim_trailing_win_sep(&cand_key);
    dir_norm == cand_norm
        || dir_norm
            .strip_prefix(cand_norm)
            .is_some_and(|rest| rest.starts_with('\\') || cand_norm.ends_with('\\'))
}

/// Returns `true` when a planning-stage error was caused by the configured output
/// directory (missing, replaced by a file, symlink, unwritable, or invalid path) rather
/// than an input WAV file.
#[must_use]
pub(crate) fn is_output_dir_plan_error(
    output_dir: Option<&std::path::Path>,
    error: &ProcessingError,
) -> bool {
    if error.stage != "planning" {
        return false;
    }
    if error.code == "output_dir_not_writable" {
        return true;
    }
    let Some(dir) = output_dir else {
        return false;
    };
    if error.detail.starts_with("output directory") {
        return true;
    }
    error
        .path
        .as_deref()
        .is_some_and(|err_path| path_is_same_or_ancestor(dir, err_path))
}

fn summarize(files: &[FileEntry], stopped: bool) -> RunSummary {
    let attempted: Vec<&FileEntry> = files.iter().filter(|file| was_attempted(file)).collect();
    let succeeded = attempted
        .iter()
        .filter(|file| matches!(file.status, Status::Done(_)))
        .count();
    RunSummary {
        succeeded,
        failed: attempted.len() - succeeded,
        total: attempted.len(),
        output_path: files.iter().find_map(|file| match &file.status {
            Status::Done(report) => Some(PathBuf::from(&report.output_path)),
            _ => None,
        }),
        stopped,
    }
}

impl Session {
    pub fn apply(&mut self, input: impl Into<Input>) -> Vec<Effect> {
        let input = input.into();
        // The UI re-sends this every frame; only a real change counts.
        let unchanged = matches!(
            &input,
            Input::Command(Command::SetInputTagsInherited(inherited))
                if self.rules_read_blank_tags != *inherited
        );
        if !unchanged {
            self.revision += 1;
        }
        match input {
            Input::Command(command) => self.command(command),
            Input::Event(event) => self.event(event),
        }
    }

    fn command(&mut self, command: Command) -> Vec<Effect> {
        match command {
            Command::Add(items, issues) => return self.add(items, issues),
            Command::Remove(id) => {
                if self.is_idle() {
                    self.remove_track(id);
                }
            }
            Command::RemoveSelected => {
                if self.is_idle() {
                    let ids: Vec<EntryId> = self.selection.iter().collect();
                    self.remove_tracks(&ids);
                }
            }
            Command::SetBatchMetadataPatch(patch) => {
                self.record_edit(None, |s| s.batch_metadata_patch = *patch);
            }
            Command::SetFileMetadataOverride(id, patch) => {
                self.record_edit(None, |s| match patch.filter(|p| !p.is_empty()) {
                    Some(p)
                        if s.files
                            .iter()
                            .any(|file| file.id == id || file.source_id == id) =>
                    {
                        s.metadata_overrides.insert(id, *p);
                    }
                    _ => {
                        s.metadata_overrides.remove(&id);
                    }
                })
            }
            Command::ApplyMetadataEdit { scope, patch } => {
                let key = edit_coalesce_key(&scope, &patch);
                self.record_edit(key, |s| s.apply_metadata_edit(scope, *patch));
            }
            Command::RevertMetadataField { scope, field } => {
                self.record_edit(None, |s| s.revert_metadata_field(scope, field));
            }
            Command::RevertCustomTag { scope, key } => {
                self.record_edit(None, |s| s.revert_custom_tag(scope, &key));
            }
            Command::ClearMetadataPatches => self.record_edit(None, |s| {
                s.batch_metadata_patch = TagPatch::default();
                s.metadata_overrides.clear();
            }),
            Command::ApplyTrackPatches(patches) => self.record_edit(None, |s| {
                for (id, patch) in patches {
                    s.apply_metadata_edit(EditScope::Tracks(vec![id]), patch);
                }
            }),
            Command::AddRule(rule) => {
                if check_rules(std::slice::from_ref(&rule)).is_ok() {
                    self.record_edit(None, |s| s.rules.push(rule));
                }
            }
            Command::RemoveRule(index) => self.record_edit(None, |s| {
                if index < s.rules.len() {
                    s.rules.remove(index);
                }
            }),
            Command::SetOutputNameTemplate(template) => {
                let template = template.filter(|t| !t.trim().is_empty());
                if template
                    .as_deref()
                    .is_none_or(|t| Template::parse(t).is_ok())
                {
                    self.record_edit(None, |s| s.output_name_template = template);
                }
            }
            Command::SetRules {
                rules,
                output_name_template,
            } => {
                let template = output_name_template.filter(|t| !t.trim().is_empty());
                let valid = check_rules(&rules).is_ok()
                    && template
                        .as_deref()
                        .is_none_or(|t| Template::parse(t).is_ok());
                if valid {
                    self.record_edit(None, |s| {
                        s.rules = rules;
                        s.output_name_template = template;
                    });
                }
            }
            Command::SetInputTagsInherited(inherited) => {
                if self.rules_read_blank_tags == inherited {
                    self.rules_read_blank_tags = !inherited;
                    self.refresh_rules();
                }
            }
            Command::Undo => self.undo(),
            Command::Redo => self.redo(),
            Command::SelectOnly(id) => {
                if self.track_ids().contains(&id) {
                    self.selection.select_only(id);
                }
            }
            Command::ToggleSelect(id) => {
                if self.track_ids().contains(&id) {
                    self.selection.toggle(id);
                }
            }
            Command::SelectRange(id) => {
                let ids = self.track_ids();
                if ids.contains(&id) {
                    self.selection.select_range(&ids, id);
                }
            }
            Command::SelectAll => {
                let ids = self.track_ids();
                self.selection.select_all(&ids);
            }
            Command::ClearSelection => {
                self.selection.clear();
            }
            Command::Reset => self.reset(),
            Command::ProcessAll(settings) => return self.process_all(settings),
            Command::BeginPlan {
                settings,
                auto_start,
            } => return self.begin_plan_command(settings, auto_start),
            Command::RetryFailed(settings) => return self.retry_failed(settings, false),
            Command::RetryFailedDirect(settings) => return self.retry_failed(settings, true),
            Command::ReplanOutputDir(output_dir) => return self.replan_output_dir(output_dir),
            Command::Stop => return self.stop(),
            Command::CancelPlan => self.cancel_plan(),
            Command::RequeueTrack(id) => self.requeue_tracks(Some(id)),
            Command::RequeueAllCompleted => self.requeue_tracks(None),
        }
        Vec::new()
    }

    fn event(&mut self, event: WorkerEvent) -> Vec<Effect> {
        match event {
            WorkerEvent::MetadataRead(results) => {
                self.metadata_read(results);
                Vec::new()
            }
            WorkerEvent::Planned(result) => self.planned(result),
            WorkerEvent::ItemStarted(id) => {
                self.item_started(id);
                Vec::new()
            }
            WorkerEvent::ItemFinished(id, result) => {
                self.item_finished(id, result);
                Vec::new()
            }
            WorkerEvent::RunEnded => {
                self.run_ended();
                Vec::new()
            }
        }
    }

    fn is_idle(&self) -> bool {
        matches!(self.phase, Phase::Idle)
    }

    fn next_entry_id(&mut self) -> EntryId {
        let id = EntryId(self.next_id);
        self.next_id += 1;
        id
    }

    fn remove_track(&mut self, id: EntryId) {
        self.remove_tracks(&[id]);
    }

    fn remove_tracks(&mut self, ids: &[EntryId]) {
        if ids.is_empty() {
            return;
        }
        let target_set: HashSet<EntryId> = ids.iter().copied().collect();
        let mut removed_entry_ids = Vec::new();
        self.files.retain(|file| {
            let remove = target_set.contains(&file.id) || target_set.contains(&file.source_id);
            if remove {
                removed_entry_ids.push(file.id);
            }
            !remove
        });
        for id in &target_set {
            self.metadata_overrides.remove(id);
        }
        for rem in removed_entry_ids {
            self.metadata_overrides.remove(&rem);
            self.last_run_patches.remove(&rem);
        }
        let valid: BTreeSet<EntryId> = self.files.iter().map(|f| f.source_id).collect();
        self.selection.retain_existing(&valid);
        if self.last_summary.as_ref().is_some_and(|s| s.stopped) && !self.can_plan() {
            self.last_summary = if self.files.iter().any(was_attempted) {
                Some(summarize(&self.files, false))
            } else {
                None
            };
        }
        self.refresh_rules();
    }

    /// Changes whenever an input may have changed the session, so the UI can keep
    /// whole-queue results (a tool's preview over 1000 tracks) between frames (B9).
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Takes the latest recoverable replan error (if `ReplanOutputDir` rolled back).
    pub fn take_last_plan_error(&mut self) -> Option<ProcessingError> {
        self.last_plan_error.take()
    }

    /// Groups `files` into logical 1-row-per-track views (§4.1, §8.2 #3, G8).
    #[must_use]
    pub fn track_rows(&self, live_settings: &Settings) -> Vec<TrackRow<'_>> {
        tracksheet::group_track_rows(&self.files, live_settings.formats)
    }

    /// Ordered unique track IDs (`source_id`) currently in the queue.
    #[must_use]
    pub fn track_ids(&self) -> Vec<EntryId> {
        let mut seen = BTreeSet::new();
        let mut ids = Vec::new();
        for file in &self.files {
            if seen.insert(file.source_id) {
                ids.push(file.source_id);
            }
        }
        ids
    }

    /// Resolves the effective output tags for one track row without disk I/O (§8.2 #4).
    #[must_use]
    pub fn resolve_track<'a>(
        &'a self,
        row: &'a TrackRow<'a>,
        settings: &Settings,
    ) -> ResolvedTrackMetadata<'a> {
        self.resolve_track_with(row, settings, &self.rule_outcomes)
    }

    /// Like [`Self::resolve_track`], with a different rule layer (a rule being previewed).
    #[must_use]
    pub fn resolve_track_with<'a>(
        &'a self,
        row: &'a TrackRow<'a>,
        settings: &Settings,
        rule_outcomes: &'a HashMap<EntryId, RuleOutcome>,
    ) -> ResolvedTrackMetadata<'a> {
        resolve_track_metadata(
            row.primary.input_metadata.metadata(),
            settings.copy_metadata,
            settings.formats,
            rule_outcomes.get(&row.id).map(|outcome| &outcome.patch),
            &self.batch_metadata_patch,
            self.metadata_overrides.get(&row.id),
        )
    }

    /// Rules that also apply to tracks added later, in the order they run.
    #[must_use]
    pub fn rules(&self) -> &[TagAction] {
        &self.rules
    }

    /// The output file name format, if one is set.
    #[must_use]
    pub fn output_name_template(&self) -> Option<&str> {
        self.output_name_template.as_deref()
    }

    /// The rule layer of one track, when any rule exists.
    #[must_use]
    pub fn rule_outcome(&self, track_id: EntryId) -> Option<&RuleOutcome> {
        self.rule_outcomes.get(&track_id)
    }

    /// Runs `rules` over every track in table order (numbering and pasted lists
    /// depend on the whole queue), reading the base tags the outputs inherit (§4.1).
    pub fn evaluate_rules(&self, rules: &[TagAction]) -> AppResult<HashMap<EntryId, RuleOutcome>> {
        if rules.is_empty() {
            return Ok(HashMap::new());
        }
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        let mut snapshots = Vec::new();
        for file in &self.files {
            if !seen.insert(file.source_id) || is_selection_error(file) {
                continue;
            }
            let Some(path) = file.source.path.as_deref() else {
                continue;
            };
            let mut snapshot = worker::blank_wav_snapshot(path);
            if !self.rules_read_blank_tags {
                if let Some(meta) = file.input_metadata.metadata() {
                    snapshot.metadata = text_metadata(meta);
                }
            }
            ids.push(file.source_id);
            snapshots.push(snapshot);
        }
        let output = evaluate_actions(&snapshots, rules)?;
        Ok(ids
            .into_iter()
            .zip(output.items)
            .map(|(id, item)| {
                let outcome = RuleOutcome {
                    patch: item.patch,
                    skipped: item.skipped_actions,
                };
                (id, outcome)
            })
            .collect())
    }

    fn refresh_rules(&mut self) {
        // `check_rules` guards every way rules get in, so an error here leaves no rule layer.
        self.rule_outcomes = self.evaluate_rules(&self.rules).unwrap_or_default();
    }

    /// Whether conversion-side Undo has a step to take back.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.is_idle() && !self.undo_stack.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.is_idle() && !self.redo_stack.is_empty()
    }

    fn edit_snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            batch: self.batch_metadata_patch.clone(),
            overrides: self.metadata_overrides.clone(),
            rules: self.rules.clone(),
            output_name_template: self.output_name_template.clone(),
        }
    }

    /// Runs one tag edit (idle only) and records an Undo step when it changed anything.
    fn record_edit(&mut self, coalesce: Option<String>, edit: impl FnOnce(&mut Self)) {
        if !self.is_idle() {
            return;
        }
        let before = self.edit_snapshot();
        edit(self);
        let rules_changed = before.rules != self.rules;
        let unchanged = !rules_changed
            && before.batch == self.batch_metadata_patch
            && before.overrides == self.metadata_overrides
            && before.output_name_template == self.output_name_template;
        if unchanged {
            return;
        }
        if coalesce.is_none() || coalesce != self.undo_coalesce {
            self.undo_stack.push(before);
            if self.undo_stack.len() > MAX_EDIT_UNDO {
                self.undo_stack.remove(0);
            }
        }
        self.undo_coalesce = coalesce;
        self.redo_stack.clear();
        if rules_changed {
            self.refresh_rules();
        }
    }

    fn undo(&mut self) {
        if !self.is_idle() {
            return;
        }
        if let Some(previous) = self.undo_stack.pop() {
            self.redo_stack.push(self.edit_snapshot());
            self.restore_edit(previous);
        }
    }

    fn redo(&mut self) {
        if !self.is_idle() {
            return;
        }
        if let Some(next) = self.redo_stack.pop() {
            self.undo_stack.push(self.edit_snapshot());
            self.restore_edit(next);
        }
    }

    fn restore_edit(&mut self, snapshot: EditSnapshot) {
        let rules_changed = snapshot.rules != self.rules;
        // Tracks removed since the snapshot was taken keep no override.
        let known: HashSet<EntryId> = self
            .files
            .iter()
            .flat_map(|f| [f.id, f.source_id])
            .collect();
        self.batch_metadata_patch = snapshot.batch;
        self.metadata_overrides = snapshot
            .overrides
            .into_iter()
            .filter(|(id, _)| known.contains(id))
            .collect();
        self.rules = snapshot.rules;
        self.output_name_template = snapshot.output_name_template;
        self.undo_coalesce = None;
        if rules_changed {
            self.refresh_rules();
        }
    }

    /// The patch planning composes for a track: rule < batch < individual (§3.2).
    fn composed_patch(&self, source_id: EntryId, id: EntryId) -> Option<TagPatch> {
        compose_conversion_patch(
            self.rule_outcomes.get(&source_id).map(|o| &o.patch),
            Some(&self.batch_metadata_patch),
            self.metadata_overrides
                .get(&source_id)
                .or_else(|| self.metadata_overrides.get(&id)),
        )
    }

    /// The tags an output name is rendered from: the track's resolved tags, the
    /// same for every format (OGG without tags still gets a named file).
    fn name_metadata(
        &self,
        input: &InputMetadata,
        patch: Option<&TagPatch>,
        settings: &Settings,
    ) -> TrackMetadata {
        let mut meta = match input.metadata() {
            Some(m) if inherits_input_tags(settings.copy_metadata, settings.formats) => {
                text_metadata(m)
            }
            _ => TrackMetadata::default(),
        };
        if let Some(patch) = patch {
            meta.apply_field_patches(patch);
        }
        meta
    }

    /// Preview of the first track's resolved output stem (applying any active output-name
    /// template and composed tag edits via the exact same path as planning), paired with
    /// whether that stem still matches the input file's own stem (case-insensitively).
    #[must_use]
    pub fn preview_output_stem(&self, settings: &Settings) -> Option<(String, bool)> {
        let entry = self
            .files
            .iter()
            .find(|f| matches!(f.status, Status::Queued) && f.source.path.is_some())
            .or_else(|| self.files.iter().find(|f| f.source.path.is_some()))?;
        let path = entry.source.path.as_deref()?;
        let input_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())?;
        if let Some(Ok(template)) = self.output_name_template.as_deref().map(Template::parse) {
            let patch = self.composed_patch(entry.source_id, entry.id);
            let meta = self.name_metadata(&entry.input_metadata, patch.as_ref(), settings);
            if let Ok(stem) = render_output_stem(&template, &meta, path) {
                let same_as_input = stem.eq_ignore_ascii_case(input_stem);
                return Some((stem, same_as_input));
            }
        }
        Some((input_stem.to_owned(), true))
    }

    /// Queued tracks whose output name cannot be made from the current name format.
    /// Planning does not start while any exist, so nothing is renamed silently (§6.5).
    #[must_use]
    pub fn output_name_problems(&self, settings: &Settings) -> Vec<(EntryId, OutputNameError)> {
        let Some(Ok(template)) = self.output_name_template.as_deref().map(Template::parse) else {
            return Vec::new();
        };
        self.queued_targets()
            .filter_map(|target| {
                let patch = self.composed_patch(target.source_id, target.id);
                let meta = self.name_metadata(&target.input_metadata, patch.as_ref(), settings);
                render_output_stem(&template, &meta, &target.path)
                    .err()
                    .map(|error| (target.source_id, error))
            })
            .collect()
    }

    /// Collects all successfully written output file paths across the session.
    #[must_use]
    pub fn all_done_output_paths(&self) -> Vec<PathBuf> {
        self.files
            .iter()
            .filter_map(|f| match &f.status {
                Status::Done(report) => Some(PathBuf::from(&report.output_path)),
                _ => None,
            })
            .collect()
    }

    /// Indexes every editable track (`source_id`) and its primary loaded
    /// input metadata in one O(N) pass over `files`.
    fn editable_track_inputs(files: &[FileEntry]) -> HashMap<EntryId, Option<&TrackMetadata>> {
        let mut state: HashMap<EntryId, (bool, Option<&TrackMetadata>)> =
            HashMap::with_capacity(files.len());
        for file in files {
            let queued = matches!(file.status, Status::Queued);
            state
                .entry(file.source_id)
                .and_modify(|(editable, _)| {
                    *editable &= queued;
                })
                .or_insert_with(|| {
                    (
                        file.source.path.is_some() && queued,
                        file.input_metadata.metadata(),
                    )
                });
        }
        state
            .into_iter()
            .filter_map(|(id, (editable, meta))| editable.then_some((id, meta)))
            .collect()
    }

    /// Computes a loaded track's underlying metadata (`input` + `rule` layer)
    /// from a pre-indexed input reference so batch edits avoid O(N^2) scans.
    fn build_underlying_metadata(
        input: Option<&TrackMetadata>,
        track_id: EntryId,
        rules_read_blank_tags: bool,
        rule_outcomes: &HashMap<EntryId, RuleOutcome>,
    ) -> Option<TrackMetadata> {
        let input = input?;
        let mut meta = if rules_read_blank_tags {
            TrackMetadata::default()
        } else {
            text_metadata(input)
        };
        if let Some(outcome) = rule_outcomes.get(&track_id) {
            meta.apply_field_patches(&outcome.patch);
        }
        Some(meta)
    }

    fn apply_metadata_edit(&mut self, scope: EditScope, patch: TagPatch) {
        let editable = Self::editable_track_inputs(&self.files);
        match scope {
            EditScope::Batch => {
                let mut seen = HashSet::with_capacity(editable.len());
                let mut underlying: Vec<Option<TrackMetadata>> = Vec::with_capacity(editable.len());
                for file in &self.files {
                    if !seen.insert(file.source_id) {
                        continue;
                    }
                    if let Some(&input) = editable.get(&file.source_id) {
                        underlying.push(Self::build_underlying_metadata(
                            input,
                            file.source_id,
                            self.rules_read_blank_tags,
                            &self.rule_outcomes,
                        ));
                    }
                }
                let inputs: Vec<Option<&TrackMetadata>> =
                    underlying.iter().map(Option::as_ref).collect();
                let mut batch = self.batch_metadata_patch.clone();
                tracksheet::apply_batch_edit(&mut batch, &patch, &inputs);
                self.batch_metadata_patch = batch;
            }
            EditScope::Tracks(ids) => {
                let rules_read_blank_tags = self.rules_read_blank_tags;
                let rule_outcomes = &self.rule_outcomes;
                let batch = &self.batch_metadata_patch;
                let overrides = &mut self.metadata_overrides;
                for id in ids {
                    let Some(&input_meta) = editable.get(&id) else {
                        continue;
                    };
                    let input = Self::build_underlying_metadata(
                        input_meta,
                        id,
                        rules_read_blank_tags,
                        rule_outcomes,
                    );
                    let mut ov = overrides.get(&id).cloned().unwrap_or_default();
                    tracksheet::apply_override_edit(&mut ov, &patch, input.as_ref(), batch);
                    if ov.is_empty() {
                        overrides.remove(&id);
                    } else {
                        overrides.insert(id, ov);
                    }
                }
            }
        }
    }

    fn revert_metadata_field(&mut self, scope: EditScope, field: MetadataFieldKey) {
        match scope {
            EditScope::Batch => {
                tracksheet::revert_batch_field(&mut self.batch_metadata_patch, field);
            }
            EditScope::Tracks(ids) => {
                let editable = Self::editable_track_inputs(&self.files);
                let rules_read_blank_tags = self.rules_read_blank_tags;
                let rule_outcomes = &self.rule_outcomes;
                let batch = &self.batch_metadata_patch;
                let overrides = &mut self.metadata_overrides;
                for id in ids {
                    let Some(&input_meta) = editable.get(&id) else {
                        continue;
                    };
                    let input = Self::build_underlying_metadata(
                        input_meta,
                        id,
                        rules_read_blank_tags,
                        rule_outcomes,
                    );
                    let mut ov = overrides.get(&id).cloned().unwrap_or_default();
                    tracksheet::revert_override_field(&mut ov, field, input.as_ref(), batch);
                    if ov.is_empty() {
                        overrides.remove(&id);
                    } else {
                        overrides.insert(id, ov);
                    }
                }
            }
        }
    }

    fn revert_custom_tag(&mut self, scope: EditScope, raw_key: &str) {
        let key = TrackMetadata::normalize_custom_key(raw_key);
        if key.is_empty() {
            return;
        }
        match scope {
            EditScope::Batch => {
                self.batch_metadata_patch.custom.remove(&key);
            }
            EditScope::Tracks(ids) => {
                let editable = Self::editable_track_inputs(&self.files);
                let rules_read_blank_tags = self.rules_read_blank_tags;
                let rule_outcomes = &self.rule_outcomes;
                let batch_sets = self
                    .batch_metadata_patch
                    .custom
                    .get(&key)
                    .is_some_and(|fp| !fp.is_keep());
                let overrides = &mut self.metadata_overrides;
                for id in ids {
                    let Some(&input_meta) = editable.get(&id) else {
                        continue;
                    };
                    let input_val = Self::build_underlying_metadata(
                        input_meta,
                        id,
                        rules_read_blank_tags,
                        rule_outcomes,
                    )
                    .and_then(|mut m| m.custom.remove(&key));
                    let mut ov = overrides.get(&id).cloned().unwrap_or_default();
                    if batch_sets {
                        match input_val {
                            Some(v) => {
                                ov.custom.insert(key.clone(), FieldPatch::Set(v));
                            }
                            None => {
                                ov.custom.insert(key.clone(), FieldPatch::Clear);
                            }
                        }
                    } else {
                        ov.custom.remove(&key);
                    }
                    if ov.is_empty() {
                        overrides.remove(&id);
                    } else {
                        overrides.insert(id, ov);
                    }
                }
            }
        }
    }

    fn metadata_read(
        &mut self,
        results: Vec<(EntryId, Result<Box<FileMetadataSnapshot>, String>)>,
    ) {
        if results.is_empty() {
            return;
        }
        let by_id: HashMap<EntryId, InputMetadata> = results
            .into_iter()
            .map(|(id, result)| {
                let state = match result {
                    Ok(snap) => InputMetadata::Loaded(snap),
                    Err(msg) => InputMetadata::Failed(msg),
                };
                (id, state)
            })
            .collect();
        for file in &mut self.files {
            if let Some(state) = by_id.get(&file.source_id).or_else(|| by_id.get(&file.id)) {
                file.input_metadata = state.clone();
            }
        }
        match &mut self.phase {
            Phase::Ready(plan) | Phase::Running { plan, .. } => {
                for file in &mut plan.restore {
                    if let Some(state) = by_id.get(&file.source_id).or_else(|| by_id.get(&file.id))
                    {
                        file.input_metadata = state.clone();
                    }
                }
            }
            Phase::Planning { pending, .. } => {
                if let Some(rb) = pending.rollback.as_mut() {
                    for file in rb.files.iter_mut().chain(rb.plan.restore.iter_mut()) {
                        if let Some(state) =
                            by_id.get(&file.source_id).or_else(|| by_id.get(&file.id))
                        {
                            file.input_metadata = state.clone();
                        }
                    }
                }
            }
            Phase::Idle => {}
        }
        self.refresh_rules();
    }

    fn add(&mut self, items: Vec<WavItem>, issues: Vec<InputIssue>) -> Vec<Effect> {
        if !self.is_idle() {
            return Vec::new();
        }
        let mut known: HashSet<String> = self
            .files
            .iter()
            .filter_map(|file| file.source.path.as_deref())
            .map(windows_path_key)
            .collect();
        let mut to_read = Vec::new();
        for item in items {
            let id = self.next_entry_id();
            let status = if known.insert(windows_path_key(&item.path)) {
                to_read.push((id, item.path.clone()));
                Status::Queued
            } else {
                Status::Failed(ProcessingError {
                    code: "duplicate_input",
                    stage: "selection",
                    path: Some(item.path.clone()),
                    detail: "このファイルはすでに一覧にあります。".to_owned(),
                    retryable: false,
                })
            };
            self.files.push(FileEntry {
                id,
                source_id: id,
                source: Source {
                    path: Some(item.path),
                    name: item.name,
                },
                size: item.size,
                input_metadata: InputMetadata::Pending,
                output_format: None,
                planned_output: None,
                applied_silence_target: None,
                applied_normalize: None,
                status,
            });
        }
        for issue in issues {
            let id = self.next_entry_id();
            self.files.push(FileEntry {
                id,
                source_id: id,
                source: Source {
                    path: issue.error.path.clone(),
                    name: issue.name,
                },
                size: 0,
                input_metadata: InputMetadata::Pending,
                output_format: None,
                planned_output: None,
                applied_silence_target: None,
                applied_normalize: None,
                status: Status::Failed(issue.error),
            });
        }
        // Adding new files moves the user back to queueing; clear any stale stopped banner.
        if let Some(summary) = self.last_summary.as_mut() {
            if summary.stopped {
                if summary.total == 0 {
                    self.last_summary = None;
                } else {
                    summary.stopped = false;
                }
            }
        }
        // Rules apply to tracks added later too (§4.6).
        self.refresh_rules();
        if to_read.is_empty() {
            Vec::new()
        } else {
            vec![Effect::ReadMetadata(to_read)]
        }
    }

    fn requeue_tracks(&mut self, single: Option<EntryId>) {
        if !self.is_idle() {
            return;
        }
        let target_sources: HashSet<EntryId> = {
            let mut per_source: HashMap<EntryId, (bool, bool)> = HashMap::new();
            for file in &self.files {
                let queued = matches!(file.status, Status::Queued);
                let eligible = file.source.path.is_some() && !is_selection_error(file);
                per_source
                    .entry(file.source_id)
                    .and_modify(|(all_queued, ok)| {
                        *all_queued &= queued;
                        *ok &= eligible;
                    })
                    .or_insert((queued, eligible));
            }
            per_source
                .into_iter()
                .filter_map(|(source_id, (all_queued, eligible))| {
                    let matches_target = single.is_none_or(|id| {
                        id == source_id
                            || self
                                .files
                                .iter()
                                .any(|f| f.id == id && f.source_id == source_id)
                    });
                    (matches_target && eligible && !all_queued).then_some(source_id)
                })
                .collect()
        };
        if target_sources.is_empty() {
            return;
        }
        let mut emitted = HashSet::with_capacity(target_sources.len());
        let old_files = std::mem::take(&mut self.files);
        let mut next_files = Vec::with_capacity(old_files.len());
        for file in old_files {
            if target_sources.contains(&file.source_id) {
                self.last_run_patches.remove(&file.id);
                if emitted.insert(file.source_id) {
                    next_files.push(FileEntry {
                        id: file.source_id,
                        source_id: file.source_id,
                        source: file.source,
                        size: file.size,
                        input_metadata: file.input_metadata,
                        output_format: None,
                        planned_output: None,
                        applied_silence_target: None,
                        applied_normalize: None,
                        status: Status::Queued,
                    });
                }
            } else {
                next_files.push(file);
            }
        }
        self.files = next_files;
        self.last_summary = if self.files.iter().any(was_attempted) {
            Some(summarize(&self.files, false))
        } else {
            None
        };
        self.refresh_rules();
    }

    fn reset(&mut self) {
        if self.is_idle() {
            self.files.clear();
            self.selection.clear();
            self.last_summary = None;
            self.last_run_settings = None;
            self.batch_metadata_patch = TagPatch::default();
            self.metadata_overrides.clear();
            self.last_run_patches.clear();
            self.last_run_output_template = None;
            self.rules.clear();
            self.output_name_template = None;
            self.rule_outcomes.clear();
            self.undo_stack.clear();
            self.redo_stack.clear();
            self.undo_coalesce = None;
            self.last_plan_error = None;
        }
    }

    /// Whether `ProcessAll` would plan anything from an idle queue.
    pub fn can_plan(&self) -> bool {
        self.queued_targets().next().is_some()
    }

    /// Returns the locked plan/pending settings snapshot while planning, confirming, or running,
    /// falling back to `fallback` while idle.
    pub fn active_settings<'a>(&'a self, fallback: &'a Settings) -> &'a Settings {
        match &self.phase {
            Phase::Planning { pending, .. } => &pending.settings,
            Phase::Ready(plan) | Phase::Running { plan, .. } => &plan.settings,
            Phase::Idle => fallback,
        }
    }

    /// Whether `RetryFailed` would replan anything.
    pub fn can_retry(&self) -> bool {
        self.retry_targets().next().is_some()
    }

    fn queued_targets(&self) -> impl Iterator<Item = Target> + '_ {
        self.files
            .iter()
            .filter(|file| matches!(file.status, Status::Queued))
            .filter_map(Target::of)
    }

    fn retry_targets(&self) -> impl Iterator<Item = Target> + '_ {
        self.files
            .iter()
            .filter(|file| matches!(&file.status, Status::Failed(error) if error.retryable))
            .filter_map(Target::of)
    }

    fn process_all(&mut self, settings: Settings) -> Vec<Effect> {
        match self.phase {
            Phase::Ready(_) => self.start_run(),
            Phase::Idle => {
                let targets = self.queued_targets().collect();
                self.begin_planning(targets, settings, true, false)
            }
            _ => Vec::new(),
        }
    }

    fn begin_plan_command(&mut self, settings: Settings, auto_start: bool) -> Vec<Effect> {
        match self.phase {
            Phase::Ready(_) if auto_start => self.start_run(),
            Phase::Idle => {
                let targets = self.queued_targets().collect();
                self.begin_planning(targets, settings, true, auto_start)
            }
            _ => Vec::new(),
        }
    }

    fn retry_failed(&mut self, settings: Settings, auto_start: bool) -> Vec<Effect> {
        if !self.is_idle() {
            return Vec::new();
        }
        let targets = self.retry_targets().collect();
        // Keep the previous run's format, silence, and metadata snapshot,
        // while always honoring the current live output folder shown on the sheet.
        let snapshot = match self.last_run_settings.clone() {
            Some(mut previous) => {
                previous.output_dir = settings.output_dir;
                previous
            }
            None => settings,
        };
        self.begin_planning(targets, snapshot, false, auto_start)
    }

    fn replan_output_dir(&mut self, output_dir: Option<PathBuf>) -> Vec<Effect> {
        let old_plan = match std::mem::take(&mut self.phase) {
            Phase::Ready(plan) => plan,
            other => {
                self.phase = other;
                return Vec::new();
            }
        };
        if old_plan.settings.output_dir == output_dir {
            self.phase = Phase::Ready(old_plan);
            return Vec::new();
        }
        let rollback = ReplanRollback {
            plan: old_plan.clone(),
            files: self.files.clone(),
            last_run_patches: self.last_run_patches.clone(),
            last_run_settings: self.last_run_settings.clone(),
        };
        let fresh = old_plan.fresh;
        let mut next_settings = old_plan.settings;
        next_settings.output_dir = output_dir;
        self.files = old_plan.restore;
        self.last_run_patches = old_plan.restore_patches;
        let targets: Vec<Target> = if fresh {
            self.queued_targets().collect()
        } else {
            self.retry_targets().collect()
        };
        let effects = self.begin_planning_inner(
            targets,
            next_settings,
            fresh,
            false,
            Some(Box::new(rollback.clone())),
        );
        if effects.is_empty() {
            self.restore_replan(rollback);
        }
        effects
    }

    fn restore_replan(&mut self, rollback: ReplanRollback) {
        self.files = rollback.files;
        self.last_run_patches = rollback.last_run_patches;
        self.last_run_settings = rollback.last_run_settings;
        self.phase = Phase::Ready(rollback.plan);
    }

    /// Japanese notes on the rules that could not be applied to one track (§4.6, A11).
    #[must_use]
    pub fn rule_skip_messages(&self, track_id: EntryId) -> Vec<String> {
        self.rule_outcomes
            .get(&track_id)
            .map(|outcome| {
                outcome
                    .skipped
                    .iter()
                    .map(|notice| {
                        let rule = self
                            .rules
                            .get(notice.action_index)
                            .map_or("ルール", rule_label_ja);
                        format!("ルール「{rule}」: {}", mismatch_reason_ja(notice.kind))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A fresh plan starts a new logical run (its snapshot is remembered and the
    /// old summary goes); a retry replans against the remembered snapshot.
    fn begin_planning(
        &mut self,
        targets: Vec<Target>,
        settings: Settings,
        fresh: bool,
        auto_start: bool,
    ) -> Vec<Effect> {
        self.begin_planning_inner(targets, settings, fresh, auto_start, None)
    }

    fn begin_planning_inner(
        &mut self,
        targets: Vec<Target>,
        settings: Settings,
        fresh: bool,
        auto_start: bool,
        rollback: Option<Box<ReplanRollback>>,
    ) -> Vec<Effect> {
        self.last_plan_error = None;
        if targets.is_empty() {
            return Vec::new();
        }
        // Rules read the base tags the outputs will inherit under these settings.
        let read_blank = !inherits_input_tags(settings.copy_metadata, settings.formats);
        if fresh && read_blank != self.rules_read_blank_tags {
            self.rules_read_blank_tags = read_blank;
            self.refresh_rules();
        }
        let template_source = if fresh {
            self.output_name_template.clone()
        } else {
            self.last_run_output_template.clone()
        };
        let Ok(template) = template_source.as_deref().map(Template::parse).transpose() else {
            return Vec::new();
        };
        // A preset's WAV sync rule rewrites WAV tags even when nothing changed, as MCP does.
        let force_wav_sync = fresh
            && self
                .rules
                .iter()
                .any(|rule| matches!(rule, TagAction::SyncWavTags));

        // Work out each track's patch and output name before changing any state: a name
        // that cannot be made leaves the session as it was (the table says why).
        let mut prepared = Vec::with_capacity(targets.len());
        for target in targets {
            let raw_patch = if fresh {
                self.composed_patch(target.source_id, target.id)
            } else {
                self.last_run_patches
                    .get(&target.id)
                    .cloned()
                    .or_else(|| self.composed_patch(target.source_id, target.id))
            };
            let output_stem = match &template {
                Some(template) => {
                    let meta =
                        self.name_metadata(&target.input_metadata, raw_patch.as_ref(), &settings);
                    match render_output_stem(template, &meta, &target.path) {
                        Ok(stem) => Some(stem),
                        Err(_) => return Vec::new(),
                    }
                }
                None => None,
            };
            let notes = self.rule_skip_messages(target.source_id);
            prepared.push((target, raw_patch, output_stem, notes));
        }

        if fresh {
            self.last_run_settings = Some(settings.clone());
            self.last_run_output_template = template_source;
            self.last_summary = None;
        } else if let Some(last) = &mut self.last_run_settings {
            last.output_dir = settings.output_dir.clone();
        }
        // A row planned before (a retry) keeps its format; a new one expands
        // into every selected format, and only the first expanded row keeps the id.
        let mut rows = Vec::new();
        for (target, raw_patch, output_stem, notes) in prepared {
            let formats: Vec<OutputFormatKind> = match target.format {
                Some(format) => vec![format],
                None => settings.formats.iter().collect(),
            };
            for (index, format) in formats.into_iter().enumerate() {
                let id = if index == 0 {
                    target.id
                } else {
                    self.next_entry_id()
                };
                // Prune no-op fields against loaded input metadata when input tags are inherited
                // so re-entering an identical value keeps WAV on Stage 4 byte-exact bypass (A14, A17).
                let mut metadata_patch = match (&raw_patch, target.input_metadata.metadata()) {
                    (Some(patch), Some(input_meta))
                        if fresh && (settings.copy_metadata || format == OutputFormatKind::Wav) =>
                    {
                        prune_noop_patch(patch.clone(), input_meta)
                    }
                    (other, _) => other.clone(),
                };
                if force_wav_sync && format == OutputFormatKind::Wav && metadata_patch.is_none() {
                    metadata_patch = Some(TagPatch::default());
                }
                rows.push(PlanRow {
                    source: target.id,
                    id,
                    format,
                    input: target.path.clone(),
                    input_metadata: target.input_metadata.clone(),
                    metadata_patch,
                    output_stem: output_stem.clone(),
                    notes: notes.clone(),
                });
            }
        }
        let mut batches: Vec<PlanBatch> = Vec::new();
        for row in &rows {
            match batches.iter_mut().find(|batch| batch.format == row.format) {
                Some(batch) => {
                    batch.inputs.push(row.input.clone());
                    batch.snapshots.push(row.input_metadata.clone());
                    batch.metadata_patches.push(row.metadata_patch.clone());
                    if let (Some(stems), Some(stem)) =
                        (batch.output_stems.as_mut(), &row.output_stem)
                    {
                        stems.push(stem.clone());
                    }
                }
                None => batches.push(PlanBatch {
                    format: row.format,
                    inputs: vec![row.input.clone()],
                    snapshots: vec![row.input_metadata.clone()],
                    metadata_patches: vec![row.metadata_patch.clone()],
                    output_stems: row.output_stem.clone().map(|stem| vec![stem]),
                }),
            }
        }
        let request = PlanRequest {
            batches,
            append_suffix: settings.append_suffix,
            output_dir: settings.output_dir.clone(),
            copy_metadata: settings.copy_metadata,
            keep_c2pa: settings.keep_c2pa,
            metadata_options: settings.metadata_options,
        };
        self.phase = Phase::Planning {
            stop_requested: false,
            pending: PendingPlan {
                settings,
                rows,
                fresh,
                auto_start,
                rollback,
            },
        };
        vec![Effect::Plan(request)]
    }

    fn planned(&mut self, result: Result<Vec<PlannedBatch>, ProcessingError>) -> Vec<Effect> {
        let (stop_requested, pending) = match std::mem::take(&mut self.phase) {
            Phase::Planning {
                stop_requested,
                pending,
            } => (stop_requested, pending),
            other => {
                self.phase = other;
                return Vec::new();
            }
        };
        let auto_start = pending.auto_start;
        match pending.resolve(result, stop_requested) {
            Ok(Some(planned)) => {
                self.ready(pending.settings, pending.fresh, planned);
                if auto_start {
                    self.start_run()
                } else {
                    Vec::new()
                }
            }
            Ok(None) => {
                if let Some(rb) = pending.rollback {
                    self.restore_replan(*rb);
                } else if auto_start && self.can_plan() {
                    self.last_summary = Some(summarize(&self.files, true));
                }
                Vec::new()
            }
            Err(mut error) => {
                if let Some(rb) = pending.rollback {
                    self.restore_replan(*rb);
                    self.last_plan_error = Some(error);
                } else {
                    if is_output_dir_plan_error(pending.settings.output_dir.as_deref(), &error) {
                        error.retryable = true;
                    }
                    if auto_start {
                        self.last_plan_error = Some(error.clone());
                    }
                    let sources: HashSet<EntryId> =
                        pending.rows.iter().map(|row| row.source).collect();
                    for file in self
                        .files
                        .iter_mut()
                        .filter(|file| sources.contains(&file.id))
                    {
                        file.status = Status::Failed(error.clone());
                    }
                }
                Vec::new()
            }
        }
    }

    fn ready(&mut self, settings: Settings, fresh: bool, planned: Vec<(EntryId, PlannedEntry)>) {
        let restore = self.files.clone();
        let restore_patches = self.last_run_patches.clone();
        let mut by_source: HashMap<EntryId, Vec<&PlannedEntry>> = HashMap::new();
        for (source, entry) in &planned {
            by_source.entry(*source).or_default().push(entry);
            if let Some(patch) = &entry.metadata_patch {
                self.last_run_patches.insert(entry.id, patch.clone());
            } else {
                self.last_run_patches.remove(&entry.id);
            }
        }
        self.files = self
            .files
            .iter()
            .flat_map(|file| match by_source.get(&file.id) {
                None => vec![file.clone()],
                Some(entries) => entries
                    .iter()
                    .map(|entry| FileEntry {
                        id: entry.id,
                        output_format: Some(entry.format),
                        planned_output: Some(entry.output.clone()),
                        applied_silence_target: None,
                        applied_normalize: None,
                        ..file.clone()
                    })
                    .collect(),
            })
            .collect();
        let entries = planned.into_iter().map(|(_, entry)| entry).collect();
        self.phase = Phase::Ready(Plan {
            settings,
            entries,
            fresh,
            restore,
            restore_patches,
        });
    }

    fn start_run(&mut self) -> Vec<Effect> {
        self.last_plan_error = None;
        match std::mem::take(&mut self.phase) {
            Phase::Ready(plan) => {
                let request = plan.run_request();
                let progress = Progress {
                    done: 0,
                    total: plan.entries.len(),
                    succeeded: 0,
                    failed: 0,
                };
                self.phase = Phase::Running {
                    plan,
                    cursor: 0,
                    progress,
                    stop_requested: false,
                };
                vec![Effect::Run(request)]
            }
            other => {
                self.phase = other;
                Vec::new()
            }
        }
    }

    fn cancel_plan(&mut self) {
        self.last_plan_error = None;
        match std::mem::take(&mut self.phase) {
            Phase::Ready(plan) => {
                self.files = plan.restore;
                self.last_run_patches = plan.restore_patches;
            }
            other => self.phase = other,
        }
    }

    fn stop(&mut self) -> Vec<Effect> {
        match &mut self.phase {
            Phase::Planning { stop_requested, .. } | Phase::Running { stop_requested, .. }
                if !*stop_requested =>
            {
                *stop_requested = true;
                vec![Effect::SignalStop]
            }
            _ => Vec::new(),
        }
    }

    /// The item the worker is expected to report on next.
    fn in_flight(&self) -> Option<EntryId> {
        match &self.phase {
            Phase::Running { plan, cursor, .. } => plan.entries.get(*cursor).map(|entry| entry.id),
            _ => None,
        }
    }

    fn set_status(&mut self, id: EntryId, status: Status) {
        if let Some(file) = self.files.iter_mut().find(|file| file.id == id) {
            file.status = status;
        }
    }

    fn item_started(&mut self, id: EntryId) {
        if self.in_flight() == Some(id) {
            self.set_status(id, Status::Processing);
        }
    }

    fn item_finished(&mut self, id: EntryId, result: Result<ConvertAudioReport, ProcessingError>) {
        if self.in_flight() != Some(id) {
            return;
        }
        let Phase::Running {
            plan,
            cursor,
            progress,
            ..
        } = &mut self.phase
        else {
            return;
        };
        let run_target = SilenceTarget {
            head_ms: plan.settings.head_ms.get(),
            tail_ms: plan.settings.tail_ms.get(),
        };
        let run_normalize = plan.settings.normalize_config();
        *cursor += 1;
        progress.done += 1;
        let (status, applied_target, applied_normalize) = match result {
            Ok(report) => {
                progress.succeeded += 1;
                let target = report.normalize_applied.then_some(run_target);
                let norm = if report.normalize_applied {
                    run_normalize
                } else {
                    None
                };
                (Status::Done(report), target, norm)
            }
            Err(error) => {
                progress.failed += 1;
                (Status::Failed(error), None, None)
            }
        };
        if let Some(file) = self.files.iter_mut().find(|file| file.id == id) {
            file.status = status;
            file.applied_silence_target = applied_target;
            file.applied_normalize = applied_normalize;
        }
    }

    fn run_ended(&mut self) {
        if let Phase::Running { stop_requested, .. } = &self.phase {
            let stopped = *stop_requested && self.can_plan();
            self.last_summary = Some(summarize(&self.files, stopped));
            self.phase = Phase::Idle;
        }
    }
}
