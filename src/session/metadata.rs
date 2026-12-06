//! Pure state machine (`MetadataSession`) for the direct metadata editor workspace
//! (design doc §3.4 & §4).
//!
//! [`MetadataSession::apply`] is a pure reducer matching [`crate::session::Session`]:
//! it never touches disk or spawns threads directly, returning [`MetadataEffect`]s
//! executed by [`crate::session::worker::MetadataWorker`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use crate::error::ProcessingError;
use crate::metadata::actions::ActionPipelineOutput;
use crate::metadata::edit::{
    BatchEditOptions, BatchEditPlan, BatchExecutionResult, BatchItemError, DraftEditTarget,
    ExtractArtworkOptions, ExtractArtworkResult, FullBackupPolicy, OnErrorPolicy,
};
use crate::metadata::journal::{UndoBatchSummary, UndoExecutionResult};
use crate::metadata::model::{
    ArtworkOptimizeSpec, AudioFormat, FileMetadataSnapshot, Id3v1Policy, ImageInput,
    MetadataWriteOptions, PictureKind, PictureSlot, TagPatch, TrackMetadata, WavTagPolicy,
};
use crate::pipeline::plan::windows_path_key;
use crate::selection::{filename_from_path, InputIssue};

/// Maximum depth of the in-memory draft Undo/Redo stack (§3.4).
pub const MAX_UNDO_STACK: usize = 200;

/// Stable identifier for one loaded audio entry in [`MetadataSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MetadataEntryId(pub u64);

/// Per-row persistence / error state in the metadata table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MetadataEntryStatus {
    #[default]
    Clean,
    Modified,
    Saving,
    Saved,
    Failed(ProcessingError),
}

/// One loaded audio file with its disk snapshot, staged draft edits, and optional rename.
#[derive(Debug, Clone)]
pub struct MetadataEntry {
    pub id: MetadataEntryId,
    pub path: PathBuf,
    pub file_name: String,
    pub file_size: u64,
    pub format: AudioFormat,
    /// Snapshot read from disk (carries `revision`, `audio_info`, `metadata`, `diagnostics`).
    pub snapshot: FileMetadataSnapshot,
    /// Staged metadata in memory (never written until confirmed in Diff preview).
    pub draft: TrackMetadata,
    /// Optional staged destination path in the same directory (from Tag → Filename).
    pub staged_rename: Option<PathBuf>,
    /// Container-level cleaning actions staged for this entry (`sync_wav_tags`, `strip_c2pa`, `strip_id3v1`).
    pub force_rewrite_reasons: Vec<String>,
    pub status: MetadataEntryStatus,
}

impl MetadataEntry {
    #[must_use]
    pub fn from_snapshot(
        id: MetadataEntryId,
        snapshot: FileMetadataSnapshot,
        file_size: u64,
    ) -> Self {
        let file_name = filename_from_path(&snapshot.path);
        let path = snapshot.path.clone();
        let format = snapshot.format;
        let draft = snapshot.metadata.clone();
        Self {
            id,
            path,
            file_name,
            file_size,
            format,
            snapshot,
            draft,
            staged_rename: None,
            force_rewrite_reasons: Vec::new(),
            status: MetadataEntryStatus::Clean,
        }
    }

    /// Returns `true` when staged tags, pictures, filename, or container actions differ from disk.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.draft.fast_eq(&self.snapshot.metadata)
            || self
                .staged_rename
                .as_ref()
                .is_some_and(|dest| dest != &self.path)
            || !self.force_rewrite_reasons.is_empty()
    }

    /// Returns the number of individual changed fields / artwork / rename / force actions.
    #[must_use]
    pub fn changed_item_count(&self) -> usize {
        if !self.is_dirty() {
            return 0;
        }
        let mut count = self.snapshot.metadata.diff_item_count(&self.draft);
        if self
            .staged_rename
            .as_ref()
            .is_some_and(|dest| dest != &self.path)
        {
            count += 1;
        }
        count += self.force_rewrite_reasons.len();
        count
    }

    /// What saving would change, counted the way the save confirmation counts it
    /// (`FileDiff`): changed tag fields, whether the artwork changes, and a rename.
    #[must_use]
    pub fn change_counts(&self) -> (usize, bool, bool) {
        let before = &self.snapshot.metadata;
        let artwork = before.pictures_differ(&self.draft);
        let fields = before.diff_item_count(&self.draft) - usize::from(artwork);
        let renamed = self
            .staged_rename
            .as_ref()
            .is_some_and(|dest| dest != &self.path);
        (fields, artwork, renamed)
    }

    #[must_use]
    pub fn has_c2pa(&self) -> bool {
        !self.snapshot.diagnostics.c2pa_locations.is_empty()
            || self.draft.pictures.iter().any(|pic| pic.has_c2pa)
    }

    #[must_use]
    pub fn has_artwork(&self) -> bool {
        !self.draft.pictures.is_empty()
    }

    #[must_use]
    pub fn has_wav_sync_mismatch(&self) -> bool {
        !self.snapshot.diagnostics.wav_sync_mismatches.is_empty()
    }

    /// Builds a [`FileMetadataSnapshot`] reflecting staged draft tags (used by live preview
    /// for actions and Tag → Filename planning).
    #[must_use]
    pub fn draft_snapshot(&self) -> FileMetadataSnapshot {
        FileMetadataSnapshot {
            path: self.path.clone(),
            format: self.format,
            revision: self.snapshot.revision.clone(),
            audio_info: self.snapshot.audio_info.clone(),
            metadata: self.draft.clone(),
            diagnostics: self.snapshot.diagnostics.clone(),
        }
    }

    /// Builds a [`DraftEditTarget`] for `plan_draft_edit`.
    #[must_use]
    pub fn to_draft_edit_target(&self) -> DraftEditTarget {
        DraftEditTarget {
            path: self.path.clone(),
            after_metadata: self.draft.clone(),
            expected_revision: Some(self.snapshot.revision.clone()),
            rename_to: self.staged_rename.clone().filter(|dest| dest != &self.path),
            force_rewrite: !self.force_rewrite_reasons.is_empty(),
        }
    }

    fn refresh_dirty_status(&mut self) {
        if matches!(self.status, MetadataEntryStatus::Saving) {
            return;
        }
        if self.is_dirty() {
            if !matches!(self.status, MetadataEntryStatus::Failed(_)) {
                self.status = MetadataEntryStatus::Modified;
            }
        } else if matches!(self.status, MetadataEntryStatus::Modified) {
            self.status = MetadataEntryStatus::Clean;
        }
    }
}

/// Multi-selection state with Shift+click range anchor (§3.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionSet {
    selected: BTreeSet<MetadataEntryId>,
    anchor: Option<MetadataEntryId>,
}

impl SelectionSet {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.selected.len()
    }

    #[must_use]
    pub fn contains(&self, id: MetadataEntryId) -> bool {
        self.selected.contains(&id)
    }

    #[must_use]
    pub fn anchor(&self) -> Option<MetadataEntryId> {
        self.anchor
    }

    pub fn iter(&self) -> impl Iterator<Item = MetadataEntryId> + '_ {
        self.selected.iter().copied()
    }

    pub fn select_only(&mut self, id: MetadataEntryId) {
        self.selected.clear();
        self.selected.insert(id);
        self.anchor = Some(id);
    }

    pub fn toggle(&mut self, id: MetadataEntryId) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
            self.anchor = Some(id);
        } else if self.anchor == Some(id) {
            self.anchor = self.selected.iter().next().copied();
        }
    }

    pub fn select_range(&mut self, visible_ids: &[MetadataEntryId], target: MetadataEntryId) {
        let Some(target_pos) = visible_ids.iter().position(|&id| id == target) else {
            self.select_only(target);
            return;
        };
        let anchor_pos = self
            .anchor
            .and_then(|a| visible_ids.iter().position(|&id| id == a))
            .unwrap_or(target_pos);
        let (start, end) = if anchor_pos <= target_pos {
            (anchor_pos, target_pos)
        } else {
            (target_pos, anchor_pos)
        };
        self.selected.clear();
        for &id in &visible_ids[start..=end] {
            self.selected.insert(id);
        }
        if self.anchor.is_none() {
            self.anchor = Some(target);
        }
    }

    pub fn select_all(&mut self, visible_ids: &[MetadataEntryId]) {
        self.selected.clear();
        for &id in visible_ids {
            self.selected.insert(id);
        }
        self.anchor = visible_ids.first().copied();
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    pub fn retain(&mut self, valid: &BTreeSet<MetadataEntryId>) {
        self.selected.retain(|id| valid.contains(id));
        if let Some(a) = self.anchor {
            if !valid.contains(&a) {
                self.anchor = self.selected.iter().next().copied();
            }
        }
    }
}

/// Filter criteria for the metadata table (§3.4 & §4.2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataFilter {
    pub query: String,
    pub format: Option<AudioFormat>,
    pub missing_artwork: bool,
    pub has_c2pa: bool,
    pub modified_only: bool,
}

impl MetadataFilter {
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.query.trim().is_empty()
            || self.format.is_some()
            || self.missing_artwork
            || self.has_c2pa
            || self.modified_only
    }

    #[must_use]
    pub fn matches(&self, entry: &MetadataEntry) -> bool {
        let query = self.query.trim();
        let needle = if query.is_empty() {
            None
        } else {
            Some(query.to_lowercase())
        };
        self.matches_with_needle(entry, needle.as_deref())
    }

    fn matches_with_needle(&self, entry: &MetadataEntry, needle_lower: Option<&str>) -> bool {
        if let Some(fmt) = self.format {
            if entry.format != fmt {
                return false;
            }
        }
        if self.missing_artwork && entry.has_artwork() {
            return false;
        }
        if self.has_c2pa && !entry.has_c2pa() {
            return false;
        }
        if self.modified_only && !entry.is_dirty() {
            return false;
        }
        if let Some(needle) = needle_lower {
            let haystacks = [
                Some(entry.file_name.as_str()),
                entry.draft.title.as_deref(),
                entry.draft.artist.as_deref(),
                entry.draft.album.as_deref(),
                entry.draft.album_artist.as_deref(),
                entry.draft.genre.as_deref(),
                entry.draft.date.as_deref(),
                entry.draft.comment.as_deref(),
            ];
            let found = haystacks
                .into_iter()
                .flatten()
                .any(|s| contains_ignore_case(s, needle));
            if !found {
                return false;
            }
        }
        true
    }
}

/// Sortable columns of the metadata table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortColumn {
    #[default]
    FileName,
    Format,
    Title,
    Artist,
    Album,
    Track,
    Date,
    Genre,
    Status,
}

/// Active sort column and direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortSpec {
    pub column: SortColumn,
    pub ascending: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            column: SortColumn::FileName,
            ascending: true,
        }
    }
}

/// One entry's before/after state inside an in-memory [`DraftDelta`].
#[derive(Debug, Clone)]
pub struct EntryDraftChange {
    pub id: MetadataEntryId,
    pub before_draft: TrackMetadata,
    pub before_rename: Option<PathBuf>,
    pub before_force_reasons: Vec<String>,
    pub after_draft: TrackMetadata,
    pub after_rename: Option<PathBuf>,
    pub after_force_reasons: Vec<String>,
}

/// One reversible step on the in-memory Undo/Redo stack (§3.4).
#[derive(Debug, Clone)]
pub struct DraftDelta {
    pub description: String,
    /// Optional key allowing consecutive keystrokes on the same field & selection to coalesce.
    pub coalesce_key: Option<String>,
    pub changes: Vec<EntryDraftChange>,
}

/// Three-state aggregate value across the current multi-selection (§4.3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectedValue<T> {
    Empty,
    Uniform(T),
    Mixed,
}

impl<T: PartialEq + Clone> SelectedValue<T> {
    pub fn from_options<'a>(mut values: impl Iterator<Item = Option<&'a T>>) -> Self
    where
        T: 'a,
    {
        let Some(first) = values.next() else {
            return Self::Empty;
        };
        for next in values {
            if next != first {
                return Self::Mixed;
            }
        }
        match first {
            Some(v) => Self::Uniform(v.clone()),
            None => Self::Empty,
        }
    }
}

/// Direct-edit save & scan preferences managed by [`MetadataSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataEditSettings {
    pub write: MetadataWriteOptions,
    pub on_error: OnErrorPolicy,
    pub full_backup: FullBackupPolicy,
    pub scan_recursive: bool,
}

impl Default for MetadataEditSettings {
    fn default() -> Self {
        Self {
            write: MetadataWriteOptions::default(), // strip_c2pa = true per §8 #5
            on_error: OnErrorPolicy::Continue,
            full_backup: FullBackupPolicy::Disabled,
            scan_recursive: true,
        }
    }
}

impl MetadataEditSettings {
    #[must_use]
    pub fn to_batch_options(&self) -> BatchEditOptions {
        BatchEditOptions {
            write: self.write.clone(),
            on_error: self.on_error,
            full_backup: self.full_backup.clone(),
        }
    }
}

/// How an incoming image (drop / file pick / clipboard paste) is attached to selected files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkAttachMode {
    ReplaceFront,
    Add {
        picture_type: PictureKind,
        description: String,
    },
}

/// Operation applied directly to staged pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedPictureOp {
    RemoveIndex(usize),
    ClearAll,
    ChangeKind { index: usize, kind: PictureKind },
}

/// Summary banner displayed after a direct-edit save completes (§4.3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataBatchSummary {
    pub batch_id: Option<String>,
    pub succeeded: usize,
    pub failed: usize,
    pub unchanged: usize,
    pub undoable: bool,
    pub undone: bool,
    pub c2pa_removed_files: usize,
    pub renamed_files: usize,
    pub errors: Vec<BatchItemError>,
}

/// Cached asynchronous size estimate for the one-click artwork optimization popover (§4.3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkOptimizeEstimate {
    pub source_sha256: String,
    pub spec: ArtworkOptimizeSpec,
    pub before_bytes: usize,
    pub after_bytes: usize,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    pub c2pa_will_strip: bool,
}

/// Lifecycle phase of the metadata editor workspace (§3.4).
#[derive(Debug, Clone, Default)]
pub enum MetadataPhase {
    #[default]
    Idle,
    Scanning {
        done: usize,
        total: usize,
    },
    PlanningSave,
    PreviewingSave(Box<BatchEditPlan>),
    Saving {
        done: usize,
        total: usize,
        stop_requested: bool,
    },
    Undoing {
        batch_id: String,
    },
    PreparingArtwork,
    ExtractingArtwork,
}

impl MetadataPhase {
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Scanning { .. }
                | Self::PlanningSave
                | Self::Saving { .. }
                | Self::Undoing { .. }
                | Self::PreparingArtwork
                | Self::ExtractingArtwork
        )
    }

    #[must_use]
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// Commands originating from user interactions in the GUI.
#[derive(Debug)]
pub enum MetadataCommand {
    ScanPaths {
        paths: Vec<PathBuf>,
        recursive: bool,
    },
    RemoveSelected,
    RemoveEntry(MetadataEntryId),
    ClearAll,
    SelectOnly(MetadataEntryId),
    ToggleSelect(MetadataEntryId),
    SelectRange(MetadataEntryId),
    SelectAllVisible,
    ClearSelection,
    SetFilter(MetadataFilter),
    ToggleSort(SortColumn),
    /// Stages a [`TagPatch`] onto every currently selected entry (pushing an Undo delta).
    ApplyPatchToSelection {
        patch: Box<TagPatch>,
        description: String,
        coalesce_key: Option<String>,
    },
    /// Stages a [`TagPatch`] onto a single entry (inline table editing).
    ApplyPatchToEntry {
        id: MetadataEntryId,
        patch: Box<TagPatch>,
        description: String,
        coalesce_key: Option<String>,
    },
    /// Stages one patch per entry in one Undo step, as when a field goes back to
    /// each file's own value (「元に戻す」 in the field menu; §4.5).
    ApplyPatchesToEntries {
        patches: Vec<(MetadataEntryId, TagPatch)>,
        description: String,
    },
    /// Applies a staged picture removal or role change to selected entries.
    MutateSelectedPictures {
        op: StagedPictureOp,
        description: String,
    },
    /// Stages the computed output of `evaluate_actions` onto matching entries in one Undo step.
    StageActionResults {
        output: Box<ActionPipelineOutput>,
        description: String,
    },
    /// Stages Tag → Filename renames onto matching entries in one Undo step.
    StageRenames {
        renames: Vec<(MetadataEntryId, Option<PathBuf>)>,
        description: String,
    },
    /// Requests the worker to decode/validate/optimize an artwork input off the UI thread.
    RequestAttachArtwork {
        targets: Vec<MetadataEntryId>,
        mode: ArtworkAttachMode,
        input: ImageInput,
        optimize: Option<ArtworkOptimizeSpec>,
        strip_c2pa: bool,
    },
    /// Requests the worker to optimize existing embedded artwork on selected entries.
    RequestOptimizeSelectedArtwork {
        spec: ArtworkOptimizeSpec,
    },
    /// Requests an asynchronous size estimate for the optimization popover preview.
    RequestEstimateArtworkOptimize {
        source_sha256: String,
        bytes: Vec<u8>,
        spec: ArtworkOptimizeSpec,
    },
    /// Requests no-clobber extraction of embedded artwork for selected entries.
    RequestExtractArtwork {
        options: ExtractArtworkOptions,
    },
    Undo,
    Redo,
    DiscardChanges,
    /// Updates write options (and if currently in `PreviewingSave`, re-plans immediately!).
    UpdateEditSettings(Box<MetadataEditSettings>),
    /// Computes the non-destructive [`BatchEditPlan`] and opens the Save Diff modal.
    RequestSavePreview,
    /// Re-plans only entries whose previous save failed with a retryable error.
    RequestRetryFailedSave,
    CancelSavePreview,
    ConfirmSave,
    StopSave,
    RequestDiskUndo {
        batch_id: String,
    },
    RequestRefreshHistory,
    RequestReloadEntries(Vec<MetadataEntryId>),
    DismissNotice,
    DismissIssues,
}

/// Result of reloading one audio file snapshot + byte size from disk.
pub type ReloadedSnapshot = Result<(FileMetadataSnapshot, u64), ProcessingError>;

/// Events sent back from [`crate::session::worker::MetadataWorker`].
#[derive(Debug)]
pub enum MetadataWorkerEvent {
    ScanProgress {
        done: usize,
        total: usize,
    },
    ScanFinished {
        loaded: Vec<(FileMetadataSnapshot, u64)>,
        issues: Vec<InputIssue>,
    },
    ReloadFinished {
        reloaded: Vec<(MetadataEntryId, ReloadedSnapshot)>,
    },
    SavePlanned(Result<Box<BatchEditPlan>, ProcessingError>),
    SaveFinished {
        result: Result<BatchExecutionResult, ProcessingError>,
        reloaded: Vec<(PathBuf, ReloadedSnapshot)>,
        history: Vec<UndoBatchSummary>,
    },
    DiskUndoFinished {
        batch_id: String,
        result: Result<UndoExecutionResult, ProcessingError>,
        restored_paths: Vec<(PathBuf, PathBuf)>,
        reloaded: Vec<(PathBuf, ReloadedSnapshot)>,
        history: Vec<UndoBatchSummary>,
    },
    HistoryLoaded(Result<Vec<UndoBatchSummary>, ProcessingError>),
    ArtworkAttached {
        targets: Vec<MetadataEntryId>,
        mode: ArtworkAttachMode,
        result: Result<(PictureSlot, Option<String>), ProcessingError>,
    },
    ArtworkOptimized {
        result: Result<Vec<(MetadataEntryId, Vec<PictureSlot>)>, ProcessingError>,
        before_total_bytes: usize,
        after_total_bytes: usize,
    },
    ArtworkOptimizeEstimated {
        source_sha256: String,
        spec: ArtworkOptimizeSpec,
        result: Result<ArtworkOptimizeEstimate, ProcessingError>,
    },
    ArtworkExtracted(Result<ExtractArtworkResult, ProcessingError>),
}

#[derive(Debug)]
pub enum MetadataInput {
    Command(MetadataCommand),
    Event(MetadataWorkerEvent),
}

impl From<MetadataCommand> for MetadataInput {
    fn from(command: MetadataCommand) -> Self {
        Self::Command(command)
    }
}

impl From<MetadataWorkerEvent> for MetadataInput {
    fn from(event: MetadataWorkerEvent) -> Self {
        Self::Event(event)
    }
}

/// Side-effect descriptors returned by [`MetadataSession::apply`] for `MetadataWorker`.
#[derive(Debug)]
pub enum MetadataEffect {
    Scan {
        paths: Vec<PathBuf>,
        recursive: bool,
    },
    Reload {
        targets: Vec<(MetadataEntryId, PathBuf)>,
    },
    PlanSave {
        targets: Vec<DraftEditTarget>,
        options: BatchEditOptions,
    },
    ApplySave {
        plan: Box<BatchEditPlan>,
        summary: String,
    },
    SignalStop,
    DiskUndo {
        batch_id: String,
    },
    ListHistory,
    AttachArtwork {
        targets: Vec<MetadataEntryId>,
        mode: ArtworkAttachMode,
        input: ImageInput,
        optimize: Option<ArtworkOptimizeSpec>,
        strip_c2pa: bool,
    },
    OptimizeArtwork {
        targets: Vec<(MetadataEntryId, Vec<PictureSlot>)>,
        spec: ArtworkOptimizeSpec,
    },
    EstimateArtworkOptimize {
        source_sha256: String,
        bytes: Vec<u8>,
        spec: ArtworkOptimizeSpec,
    },
    ExtractArtwork {
        paths: Vec<PathBuf>,
        options: ExtractArtworkOptions,
    },
}

/// Pure state container for the direct metadata editor workspace (§3.4).
#[derive(Debug, Default)]
pub struct MetadataSession {
    pub items: Vec<MetadataEntry>,
    pub issues: Vec<InputIssue>,
    pub selection: SelectionSet,
    pub filter: MetadataFilter,
    pub sort: SortSpec,
    pub undo_stack: Vec<DraftDelta>,
    pub redo_stack: Vec<DraftDelta>,
    pub phase: MetadataPhase,
    pub edit_settings: MetadataEditSettings,
    pub last_batch: Option<MetadataBatchSummary>,
    pub history: Vec<UndoBatchSummary>,
    pub last_notice: Option<String>,
    pub last_error: Option<String>,
    pub optimize_estimate: Option<ArtworkOptimizeEstimate>,
    next_id: u64,
    /// Counts the inputs, so the UI can keep results it derives from the session (B9).
    revision: u64,
}

impl MetadataSession {
    pub fn apply(&mut self, input: impl Into<MetadataInput>) -> Vec<MetadataEffect> {
        self.revision += 1;
        match input.into() {
            MetadataInput::Command(cmd) => self.command(cmd),
            MetadataInput::Event(ev) => {
                self.event(ev);
                Vec::new()
            }
        }
    }

    /// Changes with every input, so the UI can keep a confirmation model of 1000 files
    /// between frames (B9).
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.phase.is_busy()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.phase.is_idle() && !self.undo_stack.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.phase.is_idle() && !self.redo_stack.is_empty()
    }

    #[must_use]
    pub fn dirty_file_count(&self) -> usize {
        self.items.iter().filter(|e| e.is_dirty()).count()
    }

    #[must_use]
    pub fn dirty_item_count(&self) -> usize {
        self.items
            .iter()
            .map(MetadataEntry::changed_item_count)
            .sum()
    }

    #[must_use]
    pub fn has_dirty(&self) -> bool {
        self.items.iter().any(MetadataEntry::is_dirty)
    }

    #[must_use]
    pub fn can_retry_failed(&self) -> bool {
        self.phase.is_idle()
            && self.items.iter().any(|entry| {
                matches!(&entry.status, MetadataEntryStatus::Failed(err) if err.retryable)
                    && entry.is_dirty()
            })
    }

    #[must_use]
    pub fn entry(&self, id: MetadataEntryId) -> Option<&MetadataEntry> {
        self.items.iter().find(|e| e.id == id)
    }

    /// Returns references to currently selected entries in their table display order.
    #[must_use]
    pub fn selected_entries(&self) -> Vec<&MetadataEntry> {
        let visible = self.visible_indices();
        self.selected_entries_in_visible(&visible)
    }

    /// Returns references to currently selected entries using a precomputed `visible` index slice.
    #[must_use]
    pub fn selected_entries_in_visible(&self, visible: &[usize]) -> Vec<&MetadataEntry> {
        if self.selection.is_empty() {
            return Vec::new();
        }
        visible
            .iter()
            .filter_map(|&idx| {
                let entry = &self.items[idx];
                self.selection.contains(entry.id).then_some(entry)
            })
            .collect()
    }

    /// Returns selected entries across all loaded items (even if currently hidden by filter).
    #[must_use]
    pub fn all_selected_entries(&self) -> Vec<&MetadataEntry> {
        if self.selection.is_empty() {
            return Vec::new();
        }
        self.items
            .iter()
            .filter(|e| self.selection.contains(e.id))
            .collect()
    }

    /// Returns indices into `self.items` matching `self.filter` and ordered by `self.sort`.
    #[must_use]
    pub fn visible_indices(&self) -> Vec<usize> {
        let query = self.filter.query.trim();
        let needle_lower = (!query.is_empty()).then(|| query.to_lowercase());
        let mut indices: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                self.filter
                    .matches_with_needle(entry, needle_lower.as_deref())
            })
            .map(|(idx, _)| idx)
            .collect();

        let sort = self.sort;
        indices.sort_by(|&a_idx, &b_idx| {
            let a = &self.items[a_idx];
            let b = &self.items[b_idx];
            let ord = match sort.column {
                SortColumn::FileName => cmp_str_ignore_case(&a.file_name, &b.file_name),
                SortColumn::Format => a.format.extension().cmp(b.format.extension()),
                SortColumn::Title => {
                    cmp_opt_str(a.draft.title.as_deref(), b.draft.title.as_deref())
                }
                SortColumn::Artist => {
                    cmp_opt_str(a.draft.artist.as_deref(), b.draft.artist.as_deref())
                }
                SortColumn::Album => {
                    cmp_opt_str(a.draft.album.as_deref(), b.draft.album.as_deref())
                }
                SortColumn::Track => a
                    .draft
                    .track_number
                    .unwrap_or(u32::MAX)
                    .cmp(&b.draft.track_number.unwrap_or(u32::MAX)),
                SortColumn::Date => cmp_opt_str(a.draft.date.as_deref(), b.draft.date.as_deref()),
                SortColumn::Genre => {
                    cmp_opt_str(a.draft.genre.as_deref(), b.draft.genre.as_deref())
                }
                SortColumn::Status => status_rank(a).cmp(&status_rank(b)),
            }
            .then_with(|| a.id.cmp(&b.id));
            if sort.ascending {
                ord
            } else {
                ord.reverse()
            }
        });
        indices
    }

    /// Allocation-free count matching `self.wav_paths_for_conversion().len()`.
    #[must_use]
    pub fn wav_count_for_conversion(&self) -> usize {
        if !self.selection.is_empty() {
            let selected_wavs = self
                .items
                .iter()
                .filter(|e| self.selection.contains(e.id) && e.format == AudioFormat::Wav)
                .count();
            if selected_wavs > 0 {
                return selected_wavs;
            }
        }
        self.items
            .iter()
            .filter(|e| e.format == AudioFormat::Wav)
            .count()
    }

    /// Returns visible entry IDs in current display order.
    #[must_use]
    pub fn visible_ids(&self) -> Vec<MetadataEntryId> {
        self.visible_indices()
            .into_iter()
            .map(|idx| self.items[idx].id)
            .collect()
    }

    /// Returns WAV paths suitable for sending to the conversion workspace (§4.2).
    /// Prefers selected WAVs; if none are selected, returns all loaded WAVs.
    #[must_use]
    pub fn wav_paths_for_conversion(&self) -> Vec<PathBuf> {
        let selected_wavs: Vec<PathBuf> = self
            .all_selected_entries()
            .into_iter()
            .filter(|e| e.format == AudioFormat::Wav)
            .map(|e| e.path.clone())
            .collect();
        if !selected_wavs.is_empty() {
            return selected_wavs;
        }
        self.items
            .iter()
            .filter(|e| e.format == AudioFormat::Wav)
            .map(|e| e.path.clone())
            .collect()
    }

    /// Direct helper for tests and callers to insert a loaded snapshot without a worker.
    pub fn push_snapshot(
        &mut self,
        snapshot: FileMetadataSnapshot,
        file_size: u64,
    ) -> MetadataEntryId {
        let id = self.next_entry_id();
        let entry = MetadataEntry::from_snapshot(id, snapshot, file_size);
        let was_empty = self.items.is_empty();
        self.items.push(entry);
        if was_empty && self.selection.is_empty() {
            self.selection.select_only(id);
        }
        self.revision += 1;
        id
    }

    fn next_entry_id(&mut self) -> MetadataEntryId {
        let id = MetadataEntryId(self.next_id);
        self.next_id += 1;
        id
    }

    fn command(&mut self, command: MetadataCommand) -> Vec<MetadataEffect> {
        match command {
            MetadataCommand::ScanPaths { paths, recursive } => {
                if paths.is_empty() || !self.phase.is_idle() {
                    return Vec::new();
                }
                self.last_error = None;
                self.phase = MetadataPhase::Scanning {
                    done: 0,
                    total: paths.len(),
                };
                vec![MetadataEffect::Scan { paths, recursive }]
            }
            MetadataCommand::RemoveSelected => {
                if !self.phase.is_idle() || self.selection.is_empty() {
                    return Vec::new();
                }
                self.items.retain(|e| !self.selection.contains(e.id));
                self.selection.clear();
                self.prune_undo_for_existing_entries();
                Vec::new()
            }
            MetadataCommand::RemoveEntry(id) => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.items.retain(|e| e.id != id);
                let valid: BTreeSet<_> = self.items.iter().map(|e| e.id).collect();
                self.selection.retain(&valid);
                self.prune_undo_for_existing_entries();
                Vec::new()
            }
            MetadataCommand::ClearAll => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.items.clear();
                self.issues.clear();
                self.selection.clear();
                self.undo_stack.clear();
                self.redo_stack.clear();
                self.last_batch = None;
                self.last_notice = None;
                self.last_error = None;
                self.optimize_estimate = None;
                Vec::new()
            }
            MetadataCommand::SelectOnly(id) => {
                if self.items.iter().any(|e| e.id == id) {
                    self.selection.select_only(id);
                }
                Vec::new()
            }
            MetadataCommand::ToggleSelect(id) => {
                if self.items.iter().any(|e| e.id == id) {
                    self.selection.toggle(id);
                }
                Vec::new()
            }
            MetadataCommand::SelectRange(id) => {
                let visible = self.visible_ids();
                self.selection.select_range(&visible, id);
                Vec::new()
            }
            MetadataCommand::SelectAllVisible => {
                let visible = self.visible_ids();
                self.selection.select_all(&visible);
                Vec::new()
            }
            MetadataCommand::ClearSelection => {
                self.selection.clear();
                Vec::new()
            }
            MetadataCommand::SetFilter(filter) => {
                self.filter = filter;
                Vec::new()
            }
            MetadataCommand::ToggleSort(column) => {
                if self.sort.column == column {
                    self.sort.ascending = !self.sort.ascending;
                } else {
                    self.sort = SortSpec {
                        column,
                        ascending: true,
                    };
                }
                Vec::new()
            }
            MetadataCommand::ApplyPatchToSelection {
                patch,
                description,
                coalesce_key,
            } => {
                if !self.phase.is_idle() || self.selection.is_empty() || patch.is_empty() {
                    return Vec::new();
                }
                let ids: Vec<MetadataEntryId> = self.selection.iter().collect();
                self.apply_patch_to_ids(&ids, &patch, description, coalesce_key);
                Vec::new()
            }
            MetadataCommand::ApplyPatchToEntry {
                id,
                patch,
                description,
                coalesce_key,
            } => {
                if !self.phase.is_idle() || patch.is_empty() {
                    return Vec::new();
                }
                self.apply_patch_to_ids(&[id], &patch, description, coalesce_key);
                Vec::new()
            }
            MetadataCommand::ApplyPatchesToEntries {
                patches,
                description,
            } => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                let changes = patches
                    .iter()
                    .filter_map(|(id, patch)| self.patch_entry(*id, patch))
                    .collect();
                self.push_delta(description, None, changes);
                Vec::new()
            }
            MetadataCommand::MutateSelectedPictures { op, description } => {
                if !self.phase.is_idle() || self.selection.is_empty() {
                    return Vec::new();
                }
                let ids: Vec<MetadataEntryId> = self.selection.iter().collect();
                self.mutate_pictures(&ids, &op, description);
                Vec::new()
            }
            MetadataCommand::StageActionResults {
                output,
                description,
            } => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.stage_action_results(*output, description);
                Vec::new()
            }
            MetadataCommand::StageRenames {
                renames,
                description,
            } => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.stage_renames(renames, description);
                Vec::new()
            }
            MetadataCommand::RequestAttachArtwork {
                targets,
                mode,
                input,
                optimize,
                strip_c2pa,
            } => {
                if !self.phase.is_idle() || targets.is_empty() {
                    return Vec::new();
                }
                self.last_error = None;
                self.phase = MetadataPhase::PreparingArtwork;
                vec![MetadataEffect::AttachArtwork {
                    targets,
                    mode,
                    input,
                    optimize,
                    strip_c2pa,
                }]
            }
            MetadataCommand::RequestOptimizeSelectedArtwork { spec } => {
                if !self.phase.is_idle() || self.selection.is_empty() {
                    return Vec::new();
                }
                let targets: Vec<(MetadataEntryId, Vec<PictureSlot>)> = self
                    .items
                    .iter()
                    .filter(|e| self.selection.contains(e.id) && !e.draft.pictures.is_empty())
                    .map(|e| (e.id, e.draft.pictures.clone()))
                    .collect();
                if targets.is_empty() {
                    self.last_notice = Some("最適化対象のジャケット画像がありません。".into());
                    return Vec::new();
                }
                self.last_error = None;
                self.phase = MetadataPhase::PreparingArtwork;
                vec![MetadataEffect::OptimizeArtwork { targets, spec }]
            }
            MetadataCommand::RequestEstimateArtworkOptimize {
                source_sha256,
                bytes,
                spec,
            } => {
                if let Some(est) = &self.optimize_estimate {
                    if est.source_sha256 == source_sha256 && est.spec == spec {
                        return Vec::new();
                    }
                }
                vec![MetadataEffect::EstimateArtworkOptimize {
                    source_sha256,
                    bytes,
                    spec,
                }]
            }
            MetadataCommand::RequestExtractArtwork { options } => {
                if !self.phase.is_idle() || self.selection.is_empty() {
                    return Vec::new();
                }
                let paths: Vec<PathBuf> = self
                    .all_selected_entries()
                    .into_iter()
                    .map(|e| e.path.clone())
                    .collect();
                if paths.is_empty() {
                    return Vec::new();
                }
                self.last_error = None;
                self.phase = MetadataPhase::ExtractingArtwork;
                vec![MetadataEffect::ExtractArtwork { paths, options }]
            }
            MetadataCommand::Undo => {
                if self.phase.is_idle() {
                    self.undo_draft();
                }
                Vec::new()
            }
            MetadataCommand::Redo => {
                if self.phase.is_idle() {
                    self.redo_draft();
                }
                Vec::new()
            }
            MetadataCommand::DiscardChanges => {
                if self.phase.is_idle() {
                    self.discard_changes();
                }
                Vec::new()
            }
            MetadataCommand::UpdateEditSettings(settings) => {
                self.edit_settings = *settings;
                if matches!(self.phase, MetadataPhase::PreviewingSave(_)) {
                    return self.start_save_preview(false);
                }
                Vec::new()
            }
            MetadataCommand::RequestSavePreview => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.start_save_preview(false)
            }
            MetadataCommand::RequestRetryFailedSave => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.start_save_preview(true)
            }
            MetadataCommand::CancelSavePreview => {
                if matches!(self.phase, MetadataPhase::PreviewingSave(_)) {
                    self.phase = MetadataPhase::Idle;
                }
                Vec::new()
            }
            MetadataCommand::ConfirmSave => {
                let plan = match std::mem::take(&mut self.phase) {
                    MetadataPhase::PreviewingSave(plan) => plan,
                    other => {
                        self.phase = other;
                        return Vec::new();
                    }
                };
                if plan.affected_count == 0 {
                    self.phase = MetadataPhase::Idle;
                    self.last_notice = Some("保存対象の変更はありません。".into());
                    return Vec::new();
                }
                let total = plan.affected_count;
                let planned_keys: BTreeSet<String> = plan
                    .items
                    .iter()
                    .filter(|item| item.has_changes())
                    .map(|item| windows_path_key(&item.path))
                    .collect();
                for entry in &mut self.items {
                    if planned_keys.contains(&windows_path_key(&entry.path)) {
                        entry.status = MetadataEntryStatus::Saving;
                    }
                }
                let summary = format!("メタデータ直接編集（{total} ファイル）");
                self.phase = MetadataPhase::Saving {
                    done: 0,
                    total,
                    stop_requested: false,
                };
                self.last_error = None;
                vec![MetadataEffect::ApplySave { plan, summary }]
            }
            MetadataCommand::StopSave => {
                if let MetadataPhase::Saving { stop_requested, .. } = &mut self.phase {
                    if !*stop_requested {
                        *stop_requested = true;
                        return vec![MetadataEffect::SignalStop];
                    }
                }
                Vec::new()
            }
            MetadataCommand::RequestDiskUndo { batch_id } => {
                if !self.phase.is_idle() {
                    return Vec::new();
                }
                self.last_error = None;
                self.phase = MetadataPhase::Undoing {
                    batch_id: batch_id.clone(),
                };
                vec![MetadataEffect::DiskUndo { batch_id }]
            }
            MetadataCommand::RequestRefreshHistory => vec![MetadataEffect::ListHistory],
            MetadataCommand::RequestReloadEntries(ids) => {
                if !self.phase.is_idle() || ids.is_empty() {
                    return Vec::new();
                }
                let targets: Vec<(MetadataEntryId, PathBuf)> = self
                    .items
                    .iter()
                    .filter(|e| ids.contains(&e.id))
                    .map(|e| (e.id, e.path.clone()))
                    .collect();
                if targets.is_empty() {
                    return Vec::new();
                }
                self.phase = MetadataPhase::Scanning {
                    done: 0,
                    total: targets.len(),
                };
                vec![MetadataEffect::Reload { targets }]
            }
            MetadataCommand::DismissNotice => {
                self.last_notice = None;
                self.last_error = None;
                Vec::new()
            }
            MetadataCommand::DismissIssues => {
                self.issues.clear();
                Vec::new()
            }
        }
    }

    fn start_save_preview(&mut self, retry_failed_only: bool) -> Vec<MetadataEffect> {
        let targets: Vec<DraftEditTarget> = self
            .items
            .iter()
            .filter(|entry| {
                if !entry.is_dirty() {
                    return false;
                }
                if retry_failed_only {
                    matches!(&entry.status, MetadataEntryStatus::Failed(err) if err.retryable)
                } else {
                    true
                }
            })
            .map(MetadataEntry::to_draft_edit_target)
            .collect();

        if targets.is_empty() {
            self.phase = MetadataPhase::Idle;
            self.last_notice = Some("未保存の変更がありません。".into());
            return Vec::new();
        }
        self.last_error = None;
        self.phase = MetadataPhase::PlanningSave;
        vec![MetadataEffect::PlanSave {
            targets,
            options: self.edit_settings.to_batch_options(),
        }]
    }

    fn apply_patch_to_ids(
        &mut self,
        ids: &[MetadataEntryId],
        patch: &TagPatch,
        description: String,
        coalesce_key: Option<String>,
    ) {
        let changes = ids
            .iter()
            .filter_map(|&id| self.patch_entry(id, patch))
            .collect();
        self.push_delta(description, coalesce_key, changes);
    }

    /// Applies `patch` to one entry's draft; the change, if anything changed.
    fn patch_entry(&mut self, id: MetadataEntryId, patch: &TagPatch) -> Option<EntryDraftChange> {
        let entry = self.items.iter_mut().find(|e| e.id == id)?;
        let before_draft = entry.draft.clone();
        entry.draft.apply_field_patches(patch);
        if entry.draft == before_draft {
            return None;
        }
        entry.refresh_dirty_status();
        Some(EntryDraftChange {
            id,
            before_draft,
            before_rename: entry.staged_rename.clone(),
            before_force_reasons: entry.force_rewrite_reasons.clone(),
            after_draft: entry.draft.clone(),
            after_rename: entry.staged_rename.clone(),
            after_force_reasons: entry.force_rewrite_reasons.clone(),
        })
    }

    fn mutate_pictures(
        &mut self,
        ids: &[MetadataEntryId],
        op: &StagedPictureOp,
        description: String,
    ) {
        let mut changes = Vec::new();
        for &id in ids {
            let Some(entry) = self.items.iter_mut().find(|e| e.id == id) else {
                continue;
            };
            let before_draft = entry.draft.clone();
            let before_rename = entry.staged_rename.clone();
            let before_force = entry.force_rewrite_reasons.clone();

            match op {
                StagedPictureOp::RemoveIndex(idx) => {
                    if *idx < entry.draft.pictures.len() {
                        entry.draft.pictures.remove(*idx);
                    }
                }
                StagedPictureOp::ClearAll => {
                    entry.draft.pictures.clear();
                }
                StagedPictureOp::ChangeKind { index, kind } => {
                    if let Some(pic) = entry.draft.pictures.get_mut(*index) {
                        pic.picture_type = *kind;
                    }
                }
            }

            if entry.draft != before_draft {
                let after_draft = entry.draft.clone();
                entry.refresh_dirty_status();
                changes.push(EntryDraftChange {
                    id,
                    before_draft,
                    before_rename: before_rename.clone(),
                    before_force_reasons: before_force.clone(),
                    after_draft,
                    after_rename: before_rename,
                    after_force_reasons: before_force,
                });
            }
        }
        self.push_delta(description, None, changes);
    }

    fn stage_action_results(&mut self, output: ActionPipelineOutput, description: String) {
        if output.option_overrides.force_wav_sync {
            self.edit_settings.write.wav_tag_policy = WavTagPolicy::Id3AndListInfoSync;
        }
        if output.option_overrides.force_strip_c2pa {
            self.edit_settings.write.strip_c2pa = true;
        }
        if output.option_overrides.force_strip_id3v1 {
            self.edit_settings.write.id3v1_policy = Id3v1Policy::Strip;
        }

        let mut by_key: HashMap<String, _> = output
            .items
            .into_iter()
            .map(|item| (windows_path_key(&item.path), item))
            .collect();

        let mut changes = Vec::new();
        let mut skipped_count = 0_usize;

        for entry in &mut self.items {
            let Some(item) = by_key.remove(&windows_path_key(&entry.path)) else {
                continue;
            };
            if !item.skipped_actions.is_empty() {
                skipped_count += 1;
            }
            let before_draft = entry.draft.clone();
            let before_rename = entry.staged_rename.clone();
            let before_force = entry.force_rewrite_reasons.clone();

            let mut next_draft = item.after;
            // Preserve staged pictures (text/tag actions never touch artwork).
            next_draft.pictures = entry.draft.pictures.clone();
            let mut next_force = entry.force_rewrite_reasons.clone();
            for reason in item.force_rewrite_reasons {
                if !next_force.contains(&reason) {
                    next_force.push(reason);
                }
            }

            if next_draft != before_draft || next_force != before_force {
                entry.draft = next_draft.clone();
                entry.force_rewrite_reasons = next_force.clone();
                entry.refresh_dirty_status();
                changes.push(EntryDraftChange {
                    id: entry.id,
                    before_draft,
                    before_rename: before_rename.clone(),
                    before_force_reasons: before_force,
                    after_draft: next_draft,
                    after_rename: before_rename,
                    after_force_reasons: next_force,
                });
            }
        }

        let changed_files = changes.len();
        self.push_delta(description.clone(), None, changes);
        if changed_files == 0 && skipped_count == 0 {
            self.last_notice = Some(format!("{description}: 変更はありませんでした。"));
        } else if skipped_count > 0 {
            self.last_notice = Some(format!(
                "{description}: {changed_files} 件に反映しました（{skipped_count} 件スキップ）"
            ));
        } else {
            self.last_notice = Some(format!("{description}: {changed_files} 件に反映しました。"));
        }
    }

    fn stage_renames(
        &mut self,
        renames: Vec<(MetadataEntryId, Option<PathBuf>)>,
        description: String,
    ) {
        let mut changes = Vec::new();
        for (id, new_dest) in renames {
            let Some(entry) = self.items.iter_mut().find(|e| e.id == id) else {
                continue;
            };
            let normalized = new_dest.filter(|dest| dest != &entry.path);
            if entry.staged_rename == normalized {
                continue;
            }
            let before_draft = entry.draft.clone();
            let before_rename = entry.staged_rename.clone();
            let before_force = entry.force_rewrite_reasons.clone();

            entry.staged_rename = normalized.clone();
            entry.refresh_dirty_status();
            changes.push(EntryDraftChange {
                id,
                before_draft: before_draft.clone(),
                before_rename,
                before_force_reasons: before_force.clone(),
                after_draft: before_draft,
                after_rename: normalized,
                after_force_reasons: before_force,
            });
        }
        let count = changes.len();
        self.push_delta(description.clone(), None, changes);
        self.last_notice = Some(format!(
            "{description}: {count} 件のファイル名変更を反映しました。"
        ));
    }

    fn push_delta(
        &mut self,
        description: String,
        coalesce_key: Option<String>,
        changes: Vec<EntryDraftChange>,
    ) {
        if changes.is_empty() {
            return;
        }
        self.redo_stack.clear();

        if let (Some(key), Some(last)) = (&coalesce_key, self.undo_stack.last_mut()) {
            if last.coalesce_key.as_deref() == Some(key.as_str())
                && last.changes.len() == changes.len()
                && last.changes.iter().zip(&changes).all(|(a, b)| a.id == b.id)
            {
                for (prev, next) in last.changes.iter_mut().zip(changes) {
                    prev.after_draft = next.after_draft;
                    prev.after_rename = next.after_rename;
                    prev.after_force_reasons = next.after_force_reasons;
                }
                return;
            }
        }

        self.undo_stack.push(DraftDelta {
            description,
            coalesce_key,
            changes,
        });
        if self.undo_stack.len() > MAX_UNDO_STACK {
            let overflow = self.undo_stack.len() - MAX_UNDO_STACK;
            self.undo_stack.drain(0..overflow);
        }
    }

    fn undo_draft(&mut self) {
        let Some(delta) = self.undo_stack.pop() else {
            return;
        };
        for change in &delta.changes {
            if let Some(entry) = self.items.iter_mut().find(|e| e.id == change.id) {
                entry.draft = change.before_draft.clone();
                entry.staged_rename = change.before_rename.clone();
                entry.force_rewrite_reasons = change.before_force_reasons.clone();
                entry.refresh_dirty_status();
            }
        }
        self.redo_stack.push(delta);
    }

    fn redo_draft(&mut self) {
        let Some(delta) = self.redo_stack.pop() else {
            return;
        };
        for change in &delta.changes {
            if let Some(entry) = self.items.iter_mut().find(|e| e.id == change.id) {
                entry.draft = change.after_draft.clone();
                entry.staged_rename = change.after_rename.clone();
                entry.force_rewrite_reasons = change.after_force_reasons.clone();
                entry.refresh_dirty_status();
            }
        }
        self.undo_stack.push(delta);
    }

    fn discard_changes(&mut self) {
        let mut changes = Vec::new();
        for entry in &mut self.items {
            if !entry.is_dirty() {
                continue;
            }
            let before_draft = entry.draft.clone();
            let before_rename = entry.staged_rename.clone();
            let before_force = entry.force_rewrite_reasons.clone();

            entry.draft = entry.snapshot.metadata.clone();
            entry.staged_rename = None;
            entry.force_rewrite_reasons.clear();
            entry.status = MetadataEntryStatus::Clean;

            changes.push(EntryDraftChange {
                id: entry.id,
                before_draft,
                before_rename,
                before_force_reasons: before_force,
                after_draft: entry.draft.clone(),
                after_rename: None,
                after_force_reasons: Vec::new(),
            });
        }
        self.push_delta("変更を破棄".to_owned(), None, changes);
    }

    fn prune_undo_for_existing_entries(&mut self) {
        let valid: BTreeSet<_> = self.items.iter().map(|e| e.id).collect();
        for stack in [&mut self.undo_stack, &mut self.redo_stack] {
            for delta in stack.iter_mut() {
                delta.changes.retain(|c| valid.contains(&c.id));
            }
            stack.retain(|d| !d.changes.is_empty());
        }
    }

    fn event(&mut self, event: MetadataWorkerEvent) {
        match event {
            MetadataWorkerEvent::ScanProgress { done, total } => {
                if matches!(self.phase, MetadataPhase::Scanning { .. }) {
                    self.phase = MetadataPhase::Scanning { done, total };
                }
            }
            MetadataWorkerEvent::ScanFinished { loaded, issues } => {
                if matches!(self.phase, MetadataPhase::Scanning { .. }) {
                    self.phase = MetadataPhase::Idle;
                }
                if !issues.is_empty() {
                    self.issues.extend(issues);
                }
                let mut existing: HashMap<String, usize> = self
                    .items
                    .iter()
                    .enumerate()
                    .map(|(idx, e)| (windows_path_key(&e.path), idx))
                    .collect();
                let mut first_new = None;
                for (snap, size) in loaded {
                    let key = windows_path_key(&snap.path);
                    if let Some(&idx) = existing.get(&key) {
                        // Refresh clean entries on re-add; keep dirty entries untouched.
                        if !self.items[idx].is_dirty() {
                            let id = self.items[idx].id;
                            self.items[idx] = MetadataEntry::from_snapshot(id, snap, size);
                        }
                    } else {
                        let id = self.next_entry_id();
                        if first_new.is_none() {
                            first_new = Some(id);
                        }
                        existing.insert(key, self.items.len());
                        self.items
                            .push(MetadataEntry::from_snapshot(id, snap, size));
                    }
                }
                if self.selection.is_empty() {
                    if let Some(id) = first_new.or_else(|| self.items.first().map(|e| e.id)) {
                        self.selection.select_only(id);
                    }
                }
            }
            MetadataWorkerEvent::ReloadFinished { reloaded } => {
                if matches!(self.phase, MetadataPhase::Scanning { .. }) {
                    self.phase = MetadataPhase::Idle;
                }
                for (id, res) in reloaded {
                    if let Some(entry) = self.items.iter_mut().find(|e| e.id == id) {
                        match res {
                            Ok((snap, size)) => {
                                *entry = MetadataEntry::from_snapshot(id, snap, size);
                            }
                            Err(err) => {
                                entry.status = MetadataEntryStatus::Failed(err);
                            }
                        }
                    }
                }
                self.prune_undo_for_existing_entries();
            }
            MetadataWorkerEvent::SavePlanned(result) => {
                if !matches!(self.phase, MetadataPhase::PlanningSave) {
                    return;
                }
                match result {
                    Ok(plan) => {
                        self.phase = MetadataPhase::PreviewingSave(plan);
                    }
                    Err(err) => {
                        self.phase = MetadataPhase::Idle;
                        self.last_error =
                            Some(format!("保存の確認を作れませんでした。{}", err.reason_ja()));
                    }
                }
            }
            MetadataWorkerEvent::SaveFinished {
                result,
                reloaded,
                history,
            } => {
                self.phase = MetadataPhase::Idle;
                self.history = history;

                let mut reload_map: HashMap<
                    String,
                    Result<(FileMetadataSnapshot, u64), ProcessingError>,
                > = reloaded
                    .into_iter()
                    .map(|(p, r)| (windows_path_key(&p), r))
                    .collect();

                match result {
                    Ok(exec) => {
                        let mut c2pa_removed_files = 0_usize;
                        let mut renamed_files = 0_usize;
                        for applied in &exec.results {
                            if !applied.c2pa_removed.is_empty() {
                                c2pa_removed_files += 1;
                            }
                            if applied.renamed {
                                renamed_files += 1;
                            }
                            let before_key = windows_path_key(&applied.before_path);
                            let after_key = windows_path_key(&applied.after_path);
                            if let Some(entry) = self
                                .items
                                .iter_mut()
                                .find(|e| windows_path_key(&e.path) == before_key)
                            {
                                if let Some(Ok((snap, size))) = reload_map.remove(&after_key) {
                                    let id = entry.id;
                                    *entry = MetadataEntry::from_snapshot(id, snap, size);
                                    entry.status = MetadataEntryStatus::Saved;
                                } else {
                                    entry.path = applied.after_path.clone();
                                    entry.file_name = filename_from_path(&applied.after_path);
                                    entry.snapshot.path = applied.after_path.clone();
                                    entry.snapshot.revision = applied.after_revision.clone();
                                    entry.snapshot.metadata = entry.draft.clone();
                                    entry.staged_rename = None;
                                    entry.force_rewrite_reasons.clear();
                                    entry.status = MetadataEntryStatus::Saved;
                                }
                            }
                        }

                        for err in &exec.errors {
                            if let Some(path) = &err.path {
                                let key = windows_path_key(path);
                                if let Some(entry) = self
                                    .items
                                    .iter_mut()
                                    .find(|e| windows_path_key(&e.path) == key)
                                {
                                    entry.status = MetadataEntryStatus::Failed(ProcessingError {
                                        code: leak_known_error_code(&err.code),
                                        stage: leak_known_stage(&err.stage),
                                        path: err.path.clone(),
                                        detail: err.detail.clone(),
                                        retryable: err.retryable,
                                    });
                                }
                            }
                        }

                        // Clear Saving state for any entries untouched (e.g. stopped early).
                        for entry in &mut self.items {
                            if matches!(entry.status, MetadataEntryStatus::Saving) {
                                entry.status = if entry.is_dirty() {
                                    MetadataEntryStatus::Modified
                                } else {
                                    MetadataEntryStatus::Clean
                                };
                            }
                        }

                        if exec.failed == 0 {
                            self.undo_stack.clear();
                            self.redo_stack.clear();
                        }

                        self.last_batch = Some(MetadataBatchSummary {
                            batch_id: exec.batch_id,
                            succeeded: exec.succeeded,
                            failed: exec.failed,
                            unchanged: exec.unchanged,
                            undoable: exec.undoable,
                            undone: false,
                            c2pa_removed_files,
                            renamed_files,
                            errors: exec.errors,
                        });
                    }
                    Err(err) => {
                        for entry in &mut self.items {
                            if matches!(entry.status, MetadataEntryStatus::Saving) {
                                entry.status = if entry.is_dirty() {
                                    MetadataEntryStatus::Modified
                                } else {
                                    MetadataEntryStatus::Clean
                                };
                            }
                        }
                        self.last_error =
                            Some(format!("保存できませんでした。{}", err.reason_ja()));
                    }
                }
            }
            MetadataWorkerEvent::DiskUndoFinished {
                batch_id,
                result,
                restored_paths,
                reloaded,
                history,
            } => {
                self.phase = MetadataPhase::Idle;
                self.history = history;

                let mut reload_map: HashMap<
                    String,
                    Result<(FileMetadataSnapshot, u64), ProcessingError>,
                > = reloaded
                    .into_iter()
                    .map(|(p, r)| (windows_path_key(&p), r))
                    .collect();

                // Map from pre-undo path (after_path of save) to restored path (before_path of save).
                for (current_path, restored_path) in restored_paths {
                    let cur_key = windows_path_key(&current_path);
                    let rest_key = windows_path_key(&restored_path);
                    if let Some(entry) = self.items.iter_mut().find(|e| {
                        let k = windows_path_key(&e.path);
                        k == cur_key || k == rest_key
                    }) {
                        if let Some(Ok((snap, size))) = reload_map.remove(&rest_key) {
                            let id = entry.id;
                            *entry = MetadataEntry::from_snapshot(id, snap, size);
                        }
                    }
                }

                match result {
                    Ok(exec) => {
                        if let Some(last) = &mut self.last_batch {
                            if last.batch_id.as_deref() == Some(batch_id.as_str())
                                && exec.fully_undone
                            {
                                last.undone = true;
                                last.undoable = false;
                            }
                        }
                        self.undo_stack.clear();
                        self.redo_stack.clear();
                        if exec.failed_count == 0 {
                            self.last_notice = Some(format!(
                                "直前の保存を元に戻しました（{} 件復元）",
                                exec.restored_count
                            ));
                        } else {
                            self.last_error = Some(format!(
                                "一部を元に戻せませんでした（元に戻した {} 件、戻せなかった {} 件）。",
                                exec.restored_count, exec.failed_count
                            ));
                        }
                    }
                    Err(err) => {
                        self.last_error =
                            Some(format!("元に戻せませんでした。{}", err.reason_ja()));
                    }
                }
            }
            MetadataWorkerEvent::HistoryLoaded(result) => match result {
                Ok(history) => self.history = history,
                Err(err) => {
                    self.last_error = Some(format!(
                        "保存履歴を読み込めませんでした。{}",
                        err.reason_ja()
                    ));
                }
            },
            MetadataWorkerEvent::ArtworkAttached {
                targets,
                mode,
                result,
            } => {
                if matches!(self.phase, MetadataPhase::PreparingArtwork) {
                    self.phase = MetadataPhase::Idle;
                }
                match result {
                    Ok((slot, c2pa_removed)) => {
                        let mut changes = Vec::new();
                        for id in targets {
                            let Some(entry) = self.items.iter_mut().find(|e| e.id == id) else {
                                continue;
                            };
                            let before_draft = entry.draft.clone();
                            let before_rename = entry.staged_rename.clone();
                            let before_force = entry.force_rewrite_reasons.clone();

                            match &mode {
                                ArtworkAttachMode::ReplaceFront => {
                                    if let Some(pos) = entry
                                        .draft
                                        .pictures
                                        .iter()
                                        .position(|p| p.picture_type == PictureKind::CoverFront)
                                    {
                                        entry.draft.pictures[pos] = slot.clone();
                                    } else {
                                        entry.draft.pictures.insert(0, slot.clone());
                                    }
                                }
                                ArtworkAttachMode::Add { .. } => {
                                    entry.draft.pictures.push(slot.clone());
                                }
                            }

                            if entry.draft != before_draft {
                                let after_draft = entry.draft.clone();
                                entry.refresh_dirty_status();
                                changes.push(EntryDraftChange {
                                    id,
                                    before_draft,
                                    before_rename: before_rename.clone(),
                                    before_force_reasons: before_force.clone(),
                                    after_draft,
                                    after_rename: before_rename,
                                    after_force_reasons: before_force,
                                });
                            }
                        }
                        let count = changes.len();
                        self.push_delta("ジャケット画像を設定".to_owned(), None, changes);
                        self.last_notice = Some(match c2pa_removed {
                            Some(_) => format!(
                                "ジャケットを {count} 件に設定しました。画像に含まれていた C2PA は取り除きました。"
                            ),
                            None => format!("ジャケットを {count} 件に設定しました。"),
                        });
                    }
                    Err(err) => {
                        self.last_error = Some(format!(
                            "ジャケット画像を読み込めませんでした。{}",
                            err.reason_ja()
                        ));
                    }
                }
            }
            MetadataWorkerEvent::ArtworkOptimized {
                result,
                before_total_bytes,
                after_total_bytes,
            } => {
                if matches!(self.phase, MetadataPhase::PreparingArtwork) {
                    self.phase = MetadataPhase::Idle;
                }
                match result {
                    Ok(updated) => {
                        let mut changes = Vec::new();
                        for (id, pictures) in updated {
                            let Some(entry) = self.items.iter_mut().find(|e| e.id == id) else {
                                continue;
                            };
                            if entry.draft.pictures == pictures {
                                continue;
                            }
                            let before_draft = entry.draft.clone();
                            let before_rename = entry.staged_rename.clone();
                            let before_force = entry.force_rewrite_reasons.clone();

                            entry.draft.pictures = pictures;
                            let after_draft = entry.draft.clone();
                            entry.refresh_dirty_status();
                            changes.push(EntryDraftChange {
                                id,
                                before_draft,
                                before_rename: before_rename.clone(),
                                before_force_reasons: before_force.clone(),
                                after_draft,
                                after_rename: before_rename,
                                after_force_reasons: before_force,
                            });
                        }
                        let count = changes.len();
                        self.push_delta("ジャケット画像を最適化".to_owned(), None, changes);
                        if before_total_bytes > after_total_bytes && before_total_bytes > 0 {
                            let pct = (1.0 - after_total_bytes as f64 / before_total_bytes as f64)
                                * 100.0;
                            self.last_notice = Some(format!(
                                "ジャケットを {count} 件最適化しました（{} → {}、{pct:.1}% 減）。",
                                crate::format::format_bytes(before_total_bytes as u64),
                                crate::format::format_bytes(after_total_bytes as u64),
                            ));
                        } else {
                            self.last_notice =
                                Some(format!("ジャケットを {count} 件最適化しました。"));
                        }
                    }
                    Err(err) => {
                        self.last_error = Some(format!(
                            "ジャケットを最適化できませんでした。{}",
                            err.reason_ja()
                        ));
                    }
                }
            }
            MetadataWorkerEvent::ArtworkOptimizeEstimated {
                source_sha256,
                spec,
                result,
            } => {
                if let Ok(est) = result {
                    if est.source_sha256 == source_sha256 && est.spec == spec {
                        self.optimize_estimate = Some(est);
                    }
                }
            }
            MetadataWorkerEvent::ArtworkExtracted(result) => {
                if matches!(self.phase, MetadataPhase::ExtractingArtwork) {
                    self.phase = MetadataPhase::Idle;
                }
                match result {
                    Ok(report) => {
                        if report.errors.is_empty() {
                            self.last_notice = Some(format!(
                                "ジャケットを {} 件抽出しました（抽出しなかった曲 {} 件）。",
                                report.extracted.len(),
                                report.skipped.len()
                            ));
                        } else {
                            let first = &report.errors[0];
                            self.last_error = Some(format!(
                                "ジャケットを {} 件抽出し、{} 件は抽出できませんでした。{}",
                                report.extracted.len(),
                                report.errors.len(),
                                crate::error::reason_ja(
                                    &first.code,
                                    &first.detail,
                                    first.path.as_deref()
                                )
                            ));
                        }
                    }
                    Err(err) => {
                        self.last_error = Some(format!(
                            "ジャケットを抽出できませんでした。{}",
                            err.reason_ja()
                        ));
                    }
                }
            }
        }
    }
}

/// Computes the 3-state custom tag map across `entries`.
#[must_use]
pub fn selected_custom_tags(entries: &[&MetadataEntry]) -> BTreeMap<String, SelectedValue<String>> {
    let mut all_keys = BTreeSet::new();
    for entry in entries {
        for key in entry.draft.custom.keys() {
            all_keys.insert(key.clone());
        }
    }
    let mut out = BTreeMap::new();
    for key in all_keys {
        let vals: Vec<Option<String>> = entries
            .iter()
            .map(|e| e.draft.custom.get(&key).map(|v| v.join("; ")))
            .collect();
        let agg = SelectedValue::from_options(vals.iter().map(Option::as_ref));
        out.insert(key, agg);
    }
    out
}

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle_lower)
}

fn cmp_str_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (&ab, &bb) in a.as_bytes().iter().zip(b.as_bytes()) {
            let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len());
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}

fn cmp_opt_str(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => cmp_str_ignore_case(x, y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn status_rank(entry: &MetadataEntry) -> u8 {
    match &entry.status {
        MetadataEntryStatus::Failed(_) => 0,
        MetadataEntryStatus::Saving => 1,
        MetadataEntryStatus::Modified => 2,
        MetadataEntryStatus::Clean if entry.is_dirty() => 2,
        MetadataEntryStatus::Saved => 3,
        MetadataEntryStatus::Clean => 4,
    }
}

fn leak_known_error_code(code: &str) -> &'static str {
    match code {
        "stale_file" => "stale_file",
        "file_locked" => "file_locked",
        "verification_failed" => "verification_failed",
        "rename_conflict" => "rename_conflict",
        "invalid_path" => "invalid_path",
        "unsupported_image_format" => "unsupported_image_format",
        "image_too_large" => "image_too_large",
        "io_error" => "io_error",
        "riff_too_large" => "riff_too_large",
        _ => "metadata_error",
    }
}

fn leak_known_stage(stage: &str) -> &'static str {
    match stage {
        "read" => "read",
        "validate" => "validate",
        "planning" => "planning",
        "verify" => "verify",
        "artwork" => "artwork",
        "commit" => "commit",
        _ => "metadata",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::model::{AudioStreamInfo, ContainerDiagnostics, FieldPatch, FileRevision};

    /// B9: the UI keeps the save confirmation model while the revision stays.
    #[test]
    fn revision_moves_with_every_input() {
        let mut session = MetadataSession::default();
        let start = session.revision();
        session.apply(MetadataCommand::ClearSelection);
        session.apply(MetadataCommand::ClearSelection);
        assert_eq!(session.revision(), start + 2);
    }

    fn fake_snapshot(
        name: &str,
        format: AudioFormat,
        title: Option<&str>,
        artist: Option<&str>,
    ) -> FileMetadataSnapshot {
        FileMetadataSnapshot {
            path: PathBuf::from(format!("C:/music/{name}")),
            format,
            revision: FileRevision::from_bytes(name.as_bytes(), 0),
            audio_info: AudioStreamInfo {
                sample_rate: Some(48_000),
                channels: Some(2),
                bits_per_sample: Some(16),
                bitrate_kbps: None,
                duration_ms: Some(120_000),
            },
            metadata: TrackMetadata {
                title: title.map(ToOwned::to_owned),
                artist: artist.map(ToOwned::to_owned),
                ..TrackMetadata::default()
            },
            diagnostics: ContainerDiagnostics::default(),
        }
    }

    /// §4.5 「元に戻す」: each selected file gets its own value back, in one Undo step.
    #[test]
    fn per_entry_patches_put_each_file_back_and_undo_as_one_step() {
        let mut s = MetadataSession::default();
        let a = s.push_snapshot(
            fake_snapshot("01.wav", AudioFormat::Wav, Some("A"), Some("Nayu")),
            100,
        );
        let b = s.push_snapshot(
            fake_snapshot("02.mp3", AudioFormat::Mp3, Some("B"), Some("Nayu")),
            200,
        );
        s.apply(MetadataCommand::SelectAllVisible);
        s.apply(MetadataCommand::ApplyPatchToSelection {
            patch: Box::new(TagPatch {
                title: FieldPatch::Set("Same".into()),
                ..TagPatch::default()
            }),
            description: "タイトルを編集".into(),
            coalesce_key: None,
        });
        assert_eq!(s.dirty_file_count(), 2);

        let back = |title: &str| TagPatch {
            title: FieldPatch::Set(title.into()),
            ..TagPatch::default()
        };
        s.apply(MetadataCommand::ApplyPatchesToEntries {
            patches: vec![(a, back("A")), (b, back("B"))],
            description: "タイトル を元に戻す".into(),
        });
        assert_eq!(s.dirty_file_count(), 0, "the same value is no change (A17)");
        assert_eq!(s.entry(a).unwrap().draft.title.as_deref(), Some("A"));
        assert_eq!(s.entry(b).unwrap().draft.title.as_deref(), Some("B"));

        s.apply(MetadataCommand::Undo);
        assert_eq!(s.entry(a).unwrap().draft.title.as_deref(), Some("Same"));
        assert_eq!(s.entry(b).unwrap().draft.title.as_deref(), Some("Same"));
    }

    #[test]
    fn multi_select_patch_and_undo_redo_work_atomically() {
        let mut s = MetadataSession::default();
        let a = s.push_snapshot(
            fake_snapshot("01.wav", AudioFormat::Wav, Some("A"), Some("Nayu")),
            100,
        );
        let b = s.push_snapshot(
            fake_snapshot("02.mp3", AudioFormat::Mp3, Some("B"), Some("Nayu")),
            200,
        );
        s.apply(MetadataCommand::SelectAllVisible);
        assert_eq!(s.selection.len(), 2);

        let patch = TagPatch {
            album: FieldPatch::Set("Winter EP".into()),
            ..TagPatch::default()
        };
        s.apply(MetadataCommand::ApplyPatchToSelection {
            patch: Box::new(patch),
            description: "アルバム編集".into(),
            coalesce_key: None,
        });

        assert_eq!(s.dirty_file_count(), 2);
        assert_eq!(
            s.entry(a).unwrap().draft.album.as_deref(),
            Some("Winter EP")
        );
        assert_eq!(
            s.entry(b).unwrap().draft.album.as_deref(),
            Some("Winter EP")
        );
        assert_eq!(s.entry(a).unwrap().draft.title.as_deref(), Some("A"));
        assert_eq!(s.entry(b).unwrap().draft.title.as_deref(), Some("B"));

        s.apply(MetadataCommand::Undo);
        assert_eq!(s.dirty_file_count(), 0);
        assert_eq!(s.entry(a).unwrap().draft.album, None);
        assert!(s.can_redo());

        s.apply(MetadataCommand::Redo);
        assert_eq!(s.dirty_file_count(), 2);
        assert_eq!(
            s.entry(b).unwrap().draft.album.as_deref(),
            Some("Winter EP")
        );
    }

    #[test]
    fn coalescing_same_field_edits_merges_into_one_undo_step() {
        let mut s = MetadataSession::default();
        let a = s.push_snapshot(
            fake_snapshot("01.wav", AudioFormat::Wav, Some("Old"), None),
            100,
        );
        s.apply(MetadataCommand::SelectOnly(a));

        for val in ["N", "Ne", "New"] {
            s.apply(MetadataCommand::ApplyPatchToSelection {
                patch: Box::new(TagPatch {
                    title: FieldPatch::Set(val.into()),
                    ..TagPatch::default()
                }),
                description: "タイトル編集".into(),
                coalesce_key: Some("sel:title".into()),
            });
        }
        assert_eq!(s.undo_stack.len(), 1);
        assert_eq!(s.entry(a).unwrap().draft.title.as_deref(), Some("New"));

        s.apply(MetadataCommand::Undo);
        assert_eq!(s.entry(a).unwrap().draft.title.as_deref(), Some("Old"));
    }

    #[test]
    fn filter_and_sort_narrow_and_order_visible_rows() {
        let mut s = MetadataSession::default();
        let mut c2pa_snap = fake_snapshot("z_se.ogg", AudioFormat::Ogg, Some("SE"), None);
        c2pa_snap
            .diagnostics
            .c2pa_locations
            .push("picture[0]:png_cabx".into());
        s.push_snapshot(c2pa_snap, 100);
        s.push_snapshot(
            fake_snapshot("a_op.wav", AudioFormat::Wav, Some("Opening"), Some("Nayu")),
            100,
        );

        let ids = s.visible_indices();
        assert_eq!(s.items[ids[0]].file_name, "a_op.wav");
        assert_eq!(s.items[ids[1]].file_name, "z_se.ogg");

        s.apply(MetadataCommand::SetFilter(MetadataFilter {
            has_c2pa: true,
            ..MetadataFilter::default()
        }));
        let filtered = s.visible_indices();
        assert_eq!(filtered.len(), 1);
        assert_eq!(s.items[filtered[0]].file_name, "z_se.ogg");
    }

    #[test]
    fn selected_value_distinguishes_empty_uniform_and_mixed() {
        let a = "Nayu".to_owned();
        let b = "Other".to_owned();
        assert_eq!(
            SelectedValue::from_options([None::<&String>, None].into_iter()),
            SelectedValue::Empty
        );
        assert_eq!(
            SelectedValue::from_options([Some(&a), Some(&a)].into_iter()),
            SelectedValue::Uniform("Nayu".to_owned())
        );
        assert_eq!(
            SelectedValue::from_options([Some(&a), Some(&b)].into_iter()),
            SelectedValue::Mixed
        );
        assert_eq!(
            SelectedValue::from_options([Some(&a), None].into_iter()),
            SelectedValue::Mixed
        );
    }

    #[test]
    fn update_edit_settings_while_previewing_re_plans_immediately() {
        let mut s = MetadataSession::default();
        let a = s.push_snapshot(
            fake_snapshot("01.wav", AudioFormat::Wav, Some("Old"), None),
            100,
        );
        s.apply(MetadataCommand::SelectOnly(a));
        s.apply(MetadataCommand::ApplyPatchToSelection {
            patch: Box::new(TagPatch {
                title: FieldPatch::Set("New".into()),
                ..TagPatch::default()
            }),
            description: "タイトル編集".into(),
            coalesce_key: None,
        });
        let effects = s.apply(MetadataCommand::RequestSavePreview);
        assert!(matches!(
            effects.as_slice(),
            [MetadataEffect::PlanSave { .. }]
        ));

        let dummy_plan = BatchEditPlan {
            items: Vec::new(),
            affected_count: 1,
            unchanged_count: 0,
            rename_count: 0,
            c2pa_removal_count: 1,
            warnings: Vec::new(),
            options: BatchEditOptions::default(),
        };
        s.apply(MetadataWorkerEvent::SavePlanned(Ok(Box::new(dummy_plan))));
        assert!(matches!(s.phase, MetadataPhase::PreviewingSave(_)));

        let mut next_settings = s.edit_settings.clone();
        next_settings.write.strip_c2pa = false;
        let effects = s.apply(MetadataCommand::UpdateEditSettings(Box::new(next_settings)));
        assert!(matches!(
            effects.as_slice(),
            [MetadataEffect::PlanSave { .. }]
        ));
        assert!(matches!(s.phase, MetadataPhase::PlanningSave));
    }
}
