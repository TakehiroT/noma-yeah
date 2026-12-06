//! Direct metadata editing engine with 7-layer safety guarantees (design doc §3.3):
//!
//! 1. Strict path/symlink/reparse validation (`validate_editable_target`).
//! 2. Non-destructive planning and full before/after Diff preview (`plan_batch_edit`),
//!    always surfacing C2PA removals explicitly (§8 #5).
//! 3. Optimistic concurrency control (`FileRevision`) before write and before persist.
//! 4. Sibling temp-file atomic replacement (`atomic::write_replace`, pure safe Rust).
//! 5. Post-write container/audio/tag verification before atomic replace commits.
//! 6. Persistent batch Undo journal (`UndoJournal`) plus optional no-clobber `.bak` backups.
//! 7. Partial-failure control (`Continue` | `Stop`), safe Windows filename sanitization,
//!    2-stage case-only renames, intra-batch swap/chain staging, and tag+rename rollback.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::audio::atomic::{map_lock_or_fs_error, write_noclobber, write_replace};
use crate::audio::c2pa;
use crate::audio::riff::{Chunk, RiffFile};
use crate::error::{AppError, AppResult, ProcessingError};
use crate::metadata::actions::{
    evaluate_actions, sanitize_filename_stem, ActionPipelineOutput, TagAction,
};
use crate::metadata::apply_tag_patch;
use crate::metadata::artwork::strip_image_c2pa;
use crate::metadata::codec::id3v2::{parse_id3v2_bytes, read_id3v2_tag};
use crate::metadata::codec::vorbis::is_valid_vorbis_key;
use crate::metadata::codec::{flac, mp3, ogg, read_metadata, wav, WriteMetadataOutcome};
use crate::metadata::journal::{
    now_unix_ms, unique_rename_staging_path, PreEditUndoCapture, UndoEntry, UndoJournal,
};
use crate::metadata::model::{
    sha256_hex, AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileDiff, FileMetadataSnapshot,
    FileRevision, Id3v1Policy, MetadataWriteOptions, PictureKind, TagPatch, TrackMetadata,
    WavTagPolicy,
};
use crate::metadata::template::{Template, TemplateContext};
use crate::pipeline::plan::{
    is_reparse_or_symlink, path_item_exists, validate_directory_chain, validate_editable_target,
    validate_output_path, validate_rename_destination, validate_safe_path, windows_path_key,
    windows_utf16_len,
};

/// Maximum number of target files accepted in a single direct-edit or rename batch (§5.2).
pub const MAX_BATCH_FILES: usize = 1_000;

const ID3_LOWER: [u8; 4] = *b"id3 ";
const ID3_UPPER: [u8; 4] = *b"ID3 ";
const LIST_ID: [u8; 4] = *b"LIST";
const C2PA_ID: [u8; 4] = *b"C2PA";

/// How batch execution reacts when one file fails (§3.3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnErrorPolicy {
    #[default]
    Continue,
    Stop,
}

/// Optional full-file `.bak` backup policy for direct edits (§3.3.6).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FullBackupPolicy {
    #[default]
    Disabled,
    /// Write a no-clobber `.bak` file next to each modified audio file.
    SameDirectory,
    /// Write no-clobber `.bak` files into a dedicated managed backup directory.
    ManagedDirectory { dir: PathBuf },
}

/// Options governing a batch direct-edit plan and execution.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct BatchEditOptions {
    #[serde(default)]
    pub write: MetadataWriteOptions,
    #[serde(default)]
    pub on_error: OnErrorPolicy,
    #[serde(default)]
    pub full_backup: FullBackupPolicy,
}

/// Serializable per-item structured error matching design doc §5.6.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchItemError {
    pub code: String,
    pub stage: String,
    pub path: Option<PathBuf>,
    pub detail: String,
    pub retryable: bool,
}

impl From<&AppError> for BatchItemError {
    fn from(error: &AppError) -> Self {
        let flat = ProcessingError::from(error);
        Self {
            code: flat.code.to_owned(),
            stage: flat.stage.to_owned(),
            path: flat.path,
            detail: flat.detail,
            retryable: flat.retryable,
        }
    }
}

/// Input specification for one file in [`plan_batch_edit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditTarget {
    pub path: PathBuf,
    #[serde(default)]
    pub patch: TagPatch,
    #[serde(default)]
    pub expected_revision: Option<FileRevision>,
    #[serde(default)]
    pub rename_to: Option<PathBuf>,
    /// Force rewriting the container even if canonical [`TrackMetadata`] fields are equal
    /// (used by `SyncWavTags`, `StripC2pa`, and `StripId3v1`).
    #[serde(default)]
    pub force_rewrite: bool,
}

/// Input specification for one file in [`plan_draft_edit`], carrying the full staged
/// [`TrackMetadata`] (including multi-picture lists) directly from the GUI editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftEditTarget {
    pub path: PathBuf,
    pub after_metadata: TrackMetadata,
    pub expected_revision: Option<FileRevision>,
    pub rename_to: Option<PathBuf>,
    pub force_rewrite: bool,
}

/// Resolved edit plan for one file, binding expected revision and computed diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedFileEdit {
    pub path: PathBuf,
    pub format: AudioFormat,
    pub expected_revision: FileRevision,
    pub audio_info: AudioStreamInfo,
    pub before_metadata: TrackMetadata,
    pub after_metadata: TrackMetadata,
    pub diff: FileDiff,
    pub needs_metadata_write: bool,
    pub rename_to: Option<PathBuf>,
    pub is_case_only_rename: bool,
    pub warnings: Vec<String>,
    pub diagnostics: ContainerDiagnostics,
}

impl PlannedFileEdit {
    #[must_use]
    pub fn has_changes(&self) -> bool {
        self.needs_metadata_write || self.rename_to.is_some()
    }
}

/// Non-destructive batch plan produced by [`plan_batch_edit`] and executed by [`apply_batch_edit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchEditPlan {
    pub items: Vec<PlannedFileEdit>,
    pub affected_count: usize,
    pub unchanged_count: usize,
    pub rename_count: usize,
    pub c2pa_removal_count: usize,
    pub warnings: Vec<String>,
    pub options: BatchEditOptions,
}

/// Per-file outcome returned by [`apply_batch_edit`] and [`apply_rename_plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppliedFileResult {
    pub before_path: PathBuf,
    pub after_path: PathBuf,
    pub format: AudioFormat,
    pub before_revision: FileRevision,
    pub after_revision: FileRevision,
    pub metadata_written: bool,
    pub renamed: bool,
    pub backup_path: Option<PathBuf>,
    pub c2pa_removed: Vec<String>,
    pub warnings: Vec<String>,
}

/// Aggregate execution result returned by [`apply_batch_edit`] and [`apply_rename_plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BatchExecutionResult {
    pub batch_id: Option<String>,
    pub succeeded: usize,
    pub failed: usize,
    pub unchanged: usize,
    pub results: Vec<AppliedFileResult>,
    pub errors: Vec<BatchItemError>,
    pub undoable: bool,
}

/// Conflict policy for [`plan_rename_from_tags`] (§3.3.7 & §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RenameConflictPolicy {
    #[default]
    Error,
    Number,
}

/// Planned rename entry for one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedRenameItem {
    pub from: PathBuf,
    pub to: PathBuf,
    pub format: AudioFormat,
    pub expected_revision: FileRevision,
    pub collision: bool,
    pub unchanged: bool,
    pub is_case_only: bool,
    pub sanitized_notes: Vec<String>,
    pub error: Option<BatchItemError>,
}

/// Non-destructive rename plan produced by [`plan_rename_from_tags`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamePlan {
    pub pattern: String,
    pub conflict_policy: RenameConflictPolicy,
    pub items: Vec<PlannedRenameItem>,
    pub rename_count: usize,
    pub unchanged_count: usize,
    pub conflict_count: usize,
    pub errors: Vec<BatchItemError>,
}

/// Options for [`extract_artwork`] (§4.3.2 & §5.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractArtworkOptions {
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    #[serde(default = "default_extract_template")]
    pub filename_template: String,
    #[serde(default)]
    pub picture_index: usize,
    #[serde(default)]
    pub deduplicate_by_sha256: bool,
    #[serde(default = "default_true")]
    pub strip_c2pa: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_sanitize_char")]
    pub sanitize_replacement: String,
}

fn default_extract_template() -> String {
    "%_filename%".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_sanitize_char() -> String {
    "_".to_owned()
}

impl Default for ExtractArtworkOptions {
    fn default() -> Self {
        Self {
            output_dir: None,
            filename_template: default_extract_template(),
            picture_index: 0,
            deduplicate_by_sha256: false,
            strip_c2pa: true,
            dry_run: false,
            sanitize_replacement: default_sanitize_char(),
        }
    }
}

/// One extracted cover image reported by [`extract_artwork`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtractedArtworkItem {
    pub source_audio: PathBuf,
    pub output_image: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: usize,
    pub sha256: String,
    pub c2pa_stripped: bool,
}

/// One skipped audio file during [`extract_artwork`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkippedArtworkItem {
    pub source_audio: PathBuf,
    pub reason: String,
}

/// Result of [`extract_artwork`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtractArtworkResult {
    pub extracted: Vec<ExtractedArtworkItem>,
    pub skipped: Vec<SkippedArtworkItem>,
    pub errors: Vec<BatchItemError>,
}

/// Returns `true` for WAV chunks managed by NomaYeah's metadata & C2PA layers
/// (`id3 `, `ID3 `, `LIST/INFO`, `C2PA`). Every other RIFF chunk is strictly preserved
/// byte-for-byte in its original position.
#[must_use]
pub(crate) fn is_managed_wav_chunk(chunk: &Chunk) -> bool {
    chunk.id == ID3_LOWER
        || chunk.id == ID3_UPPER
        || chunk.id == C2PA_ID
        || (chunk.id == LIST_ID && chunk.payload.len() >= 4 && &chunk.payload[..4] == b"INFO")
}

/// Plans a non-destructive direct metadata edit batch (with optional combined renames),
/// reading every file, verifying uniqueness & optional expected revisions, calculating
/// per-file diffs and explicit C2PA removals, and validating any requested renames.
pub fn plan_batch_edit(
    targets: &[EditTarget],
    options: &BatchEditOptions,
) -> AppResult<BatchEditPlan> {
    plan_batch_core(
        targets.len(),
        |i| (&targets[i].path, targets[i].rename_to.as_deref()),
        |i, snapshot| {
            let target = &targets[i];
            if let Some(expected) = &target.expected_revision {
                if &snapshot.revision != expected {
                    return Err(AppError::StaleFile {
                        path: target.path.clone(),
                        detail: "file modified externally before planning".into(),
                    });
                }
            }
            let (after_metadata, pic_c2pa) =
                apply_tag_patch(&snapshot.metadata, &target.patch, options.write.strip_c2pa)?;
            Ok((after_metadata, pic_c2pa, target.force_rewrite))
        },
        options,
    )
}

/// Plans a non-destructive direct metadata edit batch from fully staged GUI drafts
/// ([`DraftEditTarget`]), reusing the exact same 7-layer validation, optimistic-lock,
/// explicit C2PA removal reporting, and rename conflict checks as [`plan_batch_edit`].
pub fn plan_draft_edit(
    targets: &[DraftEditTarget],
    options: &BatchEditOptions,
) -> AppResult<BatchEditPlan> {
    plan_batch_core(
        targets.len(),
        |i| (&targets[i].path, targets[i].rename_to.as_deref()),
        |i, snapshot| {
            let target = &targets[i];
            if let Some(expected) = &target.expected_revision {
                if &snapshot.revision != expected {
                    return Err(AppError::StaleFile {
                        path: target.path.clone(),
                        detail: "file modified externally before planning".into(),
                    });
                }
            }
            let mut after_metadata = target.after_metadata.clone();
            let mut pic_c2pa = Vec::new();
            if options.write.strip_c2pa {
                for (idx, pic) in after_metadata.pictures.iter_mut().enumerate() {
                    if let Some(raw) = pic.raw_bytes.as_deref() {
                        if let Some((clean, tag)) = strip_image_c2pa(raw) {
                            pic_c2pa.push(format!("picture[{idx}]:{tag}"));
                            pic.byte_len = clean.len();
                            pic.sha256 = sha256_hex(&clean);
                            pic.has_c2pa = false;
                            pic.raw_bytes = Some(clean);
                        }
                    }
                }
            }
            Ok((after_metadata, pic_c2pa, target.force_rewrite))
        },
        options,
    )
}

fn plan_batch_core<'a, FPaths, FResolve>(
    len: usize,
    paths_at: FPaths,
    mut resolve_at: FResolve,
    options: &BatchEditOptions,
) -> AppResult<BatchEditPlan>
where
    FPaths: Fn(usize) -> (&'a PathBuf, Option<&'a Path>),
    FResolve: FnMut(usize, &FileMetadataSnapshot) -> AppResult<(TrackMetadata, Vec<String>, bool)>,
{
    if len > MAX_BATCH_FILES {
        return Err(AppError::Metadata(format!(
            "batch size {len} exceeds maximum limit of {MAX_BATCH_FILES} files"
        )));
    }

    let mut seen_keys = HashSet::with_capacity(len);
    let mut canonical_inputs: Vec<PathBuf> = Vec::with_capacity(len);
    let mut items = Vec::with_capacity(len);
    let mut plan_warnings = Vec::new();

    // First pass: validate targets, deduplicate physical files, collect moving sources.
    let mut moving_source_keys: HashSet<String> = HashSet::new();
    for i in 0..len {
        let (path, rename_to) = paths_at(i);
        let _ = validate_editable_target(path)?;
        let canonical = fs::canonicalize(path).map_err(|source| AppError::Filesystem {
            stage: "validate",
            path: path.clone(),
            source,
        })?;
        let key = windows_path_key(&canonical);
        if !seen_keys.insert(key) {
            return Err(AppError::InvalidPath {
                path: path.clone(),
                detail: "duplicate target path in edit batch".into(),
            });
        }
        for previous in &canonical_inputs {
            if same_file::is_same_file(&canonical, previous).unwrap_or(false) {
                return Err(AppError::InvalidPath {
                    path: path.clone(),
                    detail: "duplicate physical target file in edit batch".into(),
                });
            }
        }
        canonical_inputs.push(canonical);

        if let Some(dest) = rename_to {
            if dest != path.as_path() {
                moving_source_keys.insert(windows_path_key(path));
            }
        }
    }

    let mut planned_dest_keys: HashSet<String> = HashSet::new();
    let mut affected_count = 0_usize;
    let mut unchanged_count = 0_usize;
    let mut rename_count = 0_usize;
    let mut c2pa_removal_count = 0_usize;

    for i in 0..len {
        let (path, rename_opt) = paths_at(i);
        let snapshot = read_metadata(path)?;
        let (after_metadata, pic_c2pa, force_rewrite) = resolve_at(i, &snapshot)?;

        let mut warnings = Vec::new();
        if snapshot.format == AudioFormat::Wav
            && options.write.wav_tag_policy == WavTagPolicy::ListInfoOnly
        {
            if !after_metadata.pictures.is_empty() {
                warnings.push(
                    "RIFF LIST/INFO does not support embedded artwork; pictures will not be written"
                        .to_owned(),
                );
            }
            let unsupported =
                crate::metadata::codec::wav::unsupported_list_info_fields(&after_metadata);
            if !unsupported.is_empty() {
                warnings.push(format!(
                    "RIFF LIST/INFO unsupported fields: {}",
                    unsupported.join(", ")
                ));
            }
        }
        if snapshot
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c.contains("ID3v2.2"))
        {
            warnings
                .push("ID3v2.2 tag detected; saving will upgrade it to ID3v2.4/v2.3".to_owned());
        }

        // First compute field/picture diff without container C2PA to check whether a write will happen.
        let prelim_diff = FileDiff::compute(
            path.clone(),
            &snapshot.metadata,
            &after_metadata,
            pic_c2pa.clone(),
            Vec::new(),
        );

        let will_write_metadata = !prelim_diff.is_empty() || force_rewrite;

        // Design doc §8 #5: direct edits strip C2PA by default and ALWAYS surface every
        // C2PA store that will be removed in the Diff preview.
        let mut c2pa_removals = pic_c2pa;
        if will_write_metadata && options.write.strip_c2pa {
            for loc in &snapshot.diagnostics.c2pa_locations {
                if !c2pa_removals.contains(loc) {
                    c2pa_removals.push(loc.clone());
                }
            }
        }

        let diff = FileDiff::compute(
            path.clone(),
            &snapshot.metadata,
            &after_metadata,
            c2pa_removals,
            warnings.clone(),
        );

        // Validate optional rename target.
        let (rename_to, is_case_only_rename) = match rename_opt {
            Some(dest) if dest != path.as_path() => {
                validate_rename_destination(dest, snapshot.format.extension())?;
                if dest.parent() != path.parent() {
                    return Err(AppError::RenameConflict {
                        path: dest.to_path_buf(),
                        detail: "rename destination must stay in the same directory".into(),
                    });
                }
                let src_key = windows_path_key(path);
                let dst_key = windows_path_key(dest);
                let case_only = src_key == dst_key;
                if !planned_dest_keys.insert(dst_key.clone()) {
                    return Err(AppError::RenameConflict {
                        path: dest.to_path_buf(),
                        detail: "multiple files in batch map to the same destination filename"
                            .into(),
                    });
                }
                if !case_only && path_item_exists(dest)? && !moving_source_keys.contains(&dst_key) {
                    return Err(AppError::RenameConflict {
                        path: dest.to_path_buf(),
                        detail: "rename destination already exists on disk".into(),
                    });
                }
                (Some(dest.to_path_buf()), case_only)
            }
            _ => (None, false),
        };

        let item = PlannedFileEdit {
            path: path.clone(),
            format: snapshot.format,
            expected_revision: snapshot.revision,
            audio_info: snapshot.audio_info,
            before_metadata: snapshot.metadata,
            after_metadata,
            diff,
            needs_metadata_write: will_write_metadata,
            rename_to,
            is_case_only_rename,
            warnings: warnings.clone(),
            diagnostics: snapshot.diagnostics,
        };

        if !item.diff.c2pa_removals.is_empty() {
            c2pa_removal_count += 1;
        }
        if item.rename_to.is_some() {
            rename_count += 1;
        }
        if item.has_changes() {
            affected_count += 1;
        } else {
            unchanged_count += 1;
        }
        plan_warnings.extend(warnings);
        items.push(item);
    }

    Ok(BatchEditPlan {
        items,
        affected_count,
        unchanged_count,
        rename_count,
        c2pa_removal_count,
        warnings: plan_warnings,
        options: options.clone(),
    })
}

/// Evaluates an ordered sequence of [`TagAction`]s over `paths` and builds a
/// non-destructive [`BatchEditPlan`] ready for preview and [`apply_batch_edit`].
pub fn plan_action_edit(
    paths: &[PathBuf],
    actions: &[TagAction],
    base_options: &BatchEditOptions,
) -> AppResult<(ActionPipelineOutput, BatchEditPlan)> {
    if paths.len() > MAX_BATCH_FILES {
        return Err(AppError::Metadata(format!(
            "batch size {} exceeds maximum limit of {MAX_BATCH_FILES} files",
            paths.len()
        )));
    }

    let mut snapshots = Vec::with_capacity(paths.len());
    for path in paths {
        let _ = validate_editable_target(path)?;
        snapshots.push(read_metadata(path)?);
    }

    let action_output = evaluate_actions(&snapshots, actions)?;

    let mut effective_options = base_options.clone();
    if action_output.option_overrides.force_wav_sync {
        effective_options.write.wav_tag_policy = WavTagPolicy::Id3AndListInfoSync;
    }
    if action_output.option_overrides.force_strip_c2pa {
        effective_options.write.strip_c2pa = true;
    }
    if action_output.option_overrides.force_strip_id3v1 {
        effective_options.write.id3v1_policy = Id3v1Policy::Strip;
    }

    let targets: Vec<EditTarget> = snapshots
        .iter()
        .zip(action_output.items.iter())
        .map(|(snap, item)| EditTarget {
            path: snap.path.clone(),
            patch: item.patch.clone(),
            expected_revision: Some(snap.revision.clone()),
            rename_to: None,
            force_rewrite: item.force_rewrite,
        })
        .collect();

    let plan = plan_batch_edit(&targets, &effective_options)?;
    Ok((action_output, plan))
}

/// Executes a [`BatchEditPlan`] using atomic temp-file replacement, post-write verification,
/// optional `.bak` backups, safe renaming (with tag rollback on rename failure), and
/// optional [`UndoJournal`] recording.
pub fn apply_batch_edit(
    plan: &BatchEditPlan,
    journal: Option<&UndoJournal>,
    summary: Option<&str>,
) -> AppResult<BatchExecutionResult> {
    let mut results = Vec::new();
    let mut errors = Vec::new();
    let mut undo_entries = Vec::new();
    let mut unchanged = 0_usize;

    // Track peer rename sources still waiting to move so chains/swaps are staged cleanly.
    let mut remaining_rename_sources: HashSet<String> = plan
        .items
        .iter()
        .filter_map(|item| {
            item.rename_to
                .as_ref()
                .map(|_| windows_path_key(&item.path))
        })
        .collect();

    // Deferred swap/chain renames: (index in results, temp_path, final_dest, capture, metadata_written).
    struct StagedBatchRename {
        result_idx: usize,
        temp_path: PathBuf,
        final_dest: PathBuf,
        before_path: PathBuf,
        mid_revision: FileRevision,
        undo_capture: Option<PreEditUndoCapture>,
        metadata_written: bool,
    }
    let mut staged_renames: Vec<StagedBatchRename> = Vec::new();

    for item in &plan.items {
        if !item.has_changes() {
            unchanged += 1;
            continue;
        }

        let exec =
            execute_single_planned_edit(item, &plan.options, journal, &remaining_rename_sources);

        match exec {
            Ok(SingleEditOutcome::Completed { result, undo_entry }) => {
                if item.rename_to.is_some() {
                    remaining_rename_sources.remove(&windows_path_key(&item.path));
                }
                results.push(result);
                if let Some(entry) = undo_entry {
                    undo_entries.push(entry);
                }
            }
            Ok(SingleEditOutcome::StagedRename {
                partial_result,
                temp_path,
                final_dest,
                mid_revision,
                undo_capture,
                metadata_written,
            }) => {
                remaining_rename_sources.remove(&windows_path_key(&item.path));
                let result_idx = results.len();
                results.push(partial_result);
                staged_renames.push(StagedBatchRename {
                    result_idx,
                    temp_path,
                    final_dest,
                    before_path: item.path.clone(),
                    mid_revision,
                    undo_capture,
                    metadata_written,
                });
            }
            Err(failure) => {
                let (err, fallback_undo) = *failure;
                if let Some(entry) = fallback_undo {
                    undo_entries.push(entry);
                }
                errors.push(BatchItemError::from(&err));
                if plan.options.on_error == OnErrorPolicy::Stop {
                    break;
                }
            }
        }
    }

    // Finalize any staged swap/chain renames once all peers have vacated their original names.
    let mut failed_staged_indices: HashSet<usize> = HashSet::new();
    for staged in staged_renames {
        match execute_safe_rename(&staged.temp_path, &staged.final_dest) {
            Ok(()) => {
                let final_rev = FileRevision::from_path(&staged.final_dest)
                    .unwrap_or(staged.mid_revision.clone());
                let res = &mut results[staged.result_idx];
                res.after_path = staged.final_dest.clone();
                res.after_revision = final_rev.clone();
                res.renamed = true;
                if let Some(capture) = staged.undo_capture {
                    undo_entries.push(capture.into_entry(
                        staged.final_dest,
                        final_rev,
                        staged.metadata_written,
                    ));
                }
            }
            Err(err) => {
                let _ = execute_safe_rename(&staged.temp_path, &staged.before_path);
                if staged.metadata_written {
                    if let Some(capture) = staged.undo_capture {
                        undo_entries.push(capture.into_entry(
                            staged.before_path,
                            staged.mid_revision,
                            true,
                        ));
                    }
                }
                failed_staged_indices.insert(staged.result_idx);
                errors.push(BatchItemError::from(&err));
            }
        }
    }
    if !failed_staged_indices.is_empty() {
        let mut idx = 0_usize;
        results.retain(|_| {
            let keep = !failed_staged_indices.contains(&idx);
            idx += 1;
            keep
        });
    }

    let batch_id = if let (Some(j), false) = (journal, undo_entries.is_empty()) {
        let label = summary
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Direct metadata edit ({} file(s))", undo_entries.len()));
        let record = j.record_batch(label, undo_entries)?;
        Some(record.batch_id)
    } else {
        None
    };

    let succeeded = results.len();
    let failed = errors.len();
    let undoable = batch_id.is_some();

    Ok(BatchExecutionResult {
        batch_id,
        succeeded,
        failed,
        unchanged,
        results,
        errors,
        undoable,
    })
}

enum SingleEditOutcome {
    Completed {
        result: AppliedFileResult,
        undo_entry: Option<UndoEntry>,
    },
    StagedRename {
        partial_result: AppliedFileResult,
        temp_path: PathBuf,
        final_dest: PathBuf,
        mid_revision: FileRevision,
        undo_capture: Option<PreEditUndoCapture>,
        metadata_written: bool,
    },
}

fn execute_single_planned_edit(
    item: &PlannedFileEdit,
    options: &BatchEditOptions,
    journal: Option<&UndoJournal>,
    remaining_rename_sources: &HashSet<String>,
) -> Result<SingleEditOutcome, Box<(AppError, Option<UndoEntry>)>> {
    if let Err(err) = validate_editable_target(&item.path) {
        return Err(Box::new((err, None)));
    }

    // Build snapshot wrapper for pre-edit capture & rollback.
    let before_snap = FileMetadataSnapshot {
        path: item.path.clone(),
        format: item.format,
        revision: item.expected_revision.clone(),
        audio_info: item.audio_info.clone(),
        metadata: item.before_metadata.clone(),
        diagnostics: item.diagnostics.clone(),
    };

    // Capture in-memory rollback material if combining metadata write + rename.
    let rollback_wav_chunks =
        if item.needs_metadata_write && item.rename_to.is_some() && item.format == AudioFormat::Wav
        {
            match RiffFile::read(&item.path) {
                Ok(riff) => Some(riff.chunks),
                Err(err) => return Err(Box::new((err.at_path("read", &item.path), None))),
            }
        } else {
            None
        };

    let undo_capture = if let Some(j) = journal {
        match j.capture_pre_edit(&before_snap, &options.write) {
            Ok(cap) => Some(cap),
            Err(err) => return Err(Box::new((err, None))),
        }
    } else {
        None
    };

    // Optional full-file `.bak` backup before mutating the file.
    let backup_path = match create_full_backup(&item.path, &options.full_backup) {
        Ok(p) => p,
        Err(err) => return Err(Box::new((err, None))),
    };

    // Step 1: Metadata atomic write + post-write verification.
    let (write_outcome, mid_revision) = if item.needs_metadata_write {
        match write_metadata_atomic_verified(
            &item.path,
            item.format,
            &item.expected_revision,
            &item.after_metadata,
            &options.write,
        ) {
            Ok(pair) => pair,
            Err(err) => return Err(Box::new((err, None))),
        }
    } else {
        // Rename-only item: still verify optimistic lock before renaming!
        match FileRevision::from_path(&item.path) {
            Ok(actual) if actual == item.expected_revision => {
                (WriteMetadataOutcome::default(), actual)
            }
            Ok(_) => {
                return Err(Box::new((
                    AppError::StaleFile {
                        path: item.path.clone(),
                        detail: "file modified externally before rename".into(),
                    },
                    None,
                )));
            }
            Err(err) => return Err(Box::new((err, None))),
        }
    };

    // Step 2: Optional filename rename (with automatic tag rollback if rename fails, §3.3.7).
    let Some(dest) = &item.rename_to else {
        let undo_entry = undo_capture.map(|cap| {
            cap.into_entry(
                item.path.clone(),
                mid_revision.clone(),
                item.needs_metadata_write,
            )
        });
        return Ok(SingleEditOutcome::Completed {
            result: AppliedFileResult {
                before_path: item.path.clone(),
                after_path: item.path.clone(),
                format: item.format,
                before_revision: item.expected_revision.clone(),
                after_revision: mid_revision,
                metadata_written: item.needs_metadata_write,
                renamed: false,
                backup_path,
                c2pa_removed: write_outcome.c2pa_removed,
                warnings: write_outcome.warnings,
            },
            undo_entry,
        });
    };

    // Determine whether destination is currently occupied by another moving peer in this batch.
    let src_key = windows_path_key(&item.path);
    let dst_key = windows_path_key(dest);
    let needs_staging = src_key != dst_key
        && remaining_rename_sources.contains(&dst_key)
        && matches!(path_item_exists(dest), Ok(true));

    if needs_staging {
        let parent = match item.path.parent() {
            Some(p) => p,
            None => {
                return Err(Box::new((
                    AppError::InvalidPath {
                        path: item.path.clone(),
                        detail: "file has no parent directory".into(),
                    },
                    None,
                )));
            }
        };
        let temp_path = unique_rename_staging_path(parent);
        if let Err(rename_err) = execute_safe_rename(&item.path, &temp_path) {
            return Err(Box::new(handle_combined_rename_failure(
                item,
                rename_err,
                &mid_revision,
                rollback_wav_chunks.as_deref(),
                undo_capture,
            )));
        }
        return Ok(SingleEditOutcome::StagedRename {
            partial_result: AppliedFileResult {
                before_path: item.path.clone(),
                after_path: dest.clone(),
                format: item.format,
                before_revision: item.expected_revision.clone(),
                after_revision: mid_revision.clone(),
                metadata_written: item.needs_metadata_write,
                renamed: false,
                backup_path,
                c2pa_removed: write_outcome.c2pa_removed,
                warnings: write_outcome.warnings,
            },
            temp_path,
            final_dest: dest.clone(),
            mid_revision,
            undo_capture,
            metadata_written: item.needs_metadata_write,
        });
    }

    match execute_safe_rename(&item.path, dest) {
        Ok(()) => {
            let after_revision =
                FileRevision::from_path(dest).unwrap_or_else(|_| mid_revision.clone());
            let undo_entry = undo_capture.map(|cap| {
                cap.into_entry(
                    dest.clone(),
                    after_revision.clone(),
                    item.needs_metadata_write,
                )
            });
            Ok(SingleEditOutcome::Completed {
                result: AppliedFileResult {
                    before_path: item.path.clone(),
                    after_path: dest.clone(),
                    format: item.format,
                    before_revision: item.expected_revision.clone(),
                    after_revision,
                    metadata_written: item.needs_metadata_write,
                    renamed: true,
                    backup_path,
                    c2pa_removed: write_outcome.c2pa_removed,
                    warnings: write_outcome.warnings,
                },
                undo_entry,
            })
        }
        Err(rename_err) => Err(Box::new(handle_combined_rename_failure(
            item,
            rename_err,
            &mid_revision,
            rollback_wav_chunks.as_deref(),
            undo_capture,
        ))),
    }
}

/// Design doc §3.3.7: when tag edit succeeded and the subsequent rename failed,
/// automatically attempt to roll back the tag edit and report the exact state.
fn handle_combined_rename_failure(
    item: &PlannedFileEdit,
    rename_err: AppError,
    mid_revision: &FileRevision,
    rollback_wav_chunks: Option<&[Chunk]>,
    undo_capture: Option<PreEditUndoCapture>,
) -> (AppError, Option<UndoEntry>) {
    if !item.needs_metadata_write {
        return (rename_err, None);
    }

    let rollback_result = if let Some(chunks) = rollback_wav_chunks {
        write_wav_chunks_atomic_verified(&item.path, mid_revision, chunks).map(|_| ())
    } else {
        let mut restore_opts = MetadataWriteOptions {
            strip_c2pa: false,
            ..MetadataWriteOptions::default()
        };
        if let Some(cap) = &undo_capture {
            restore_opts = cap.restore_write_options.clone();
        }
        write_metadata_atomic_verified(
            &item.path,
            item.format,
            mid_revision,
            &item.before_metadata,
            &restore_opts,
        )
        .map(|_| ())
    };

    match rollback_result {
        Ok(()) => (
            AppError::Context {
                code: rename_err.code(),
                stage: rename_err.stage(),
                path: item.path.clone(),
                detail: format!(
                    "rename failed ({rename_err}); preceding tag edit was rolled back cleanly"
                ),
                retryable: rename_err.retryable(),
            },
            None,
        ),
        Err(rb_err) => {
            // Preserve an undo entry for the tag edit that remained on disk!
            let fallback_undo = undo_capture
                .map(|cap| cap.into_entry(item.path.clone(), mid_revision.clone(), true));
            (
                AppError::Context {
                    code: rename_err.code(),
                    stage: rename_err.stage(),
                    path: item.path.clone(),
                    detail: format!(
                        "rename failed ({rename_err}); tag edit remained applied at {} (rollback error: {rb_err})",
                        item.path.display()
                    ),
                    retryable: false,
                },
                fallback_undo,
            )
        }
    }
}

// =========================================================================
// Tag → Filename rename planning and execution (§3.3.7 & §5.5)
// =========================================================================

/// Reads metadata for `paths` and builds a non-destructive [`RenamePlan`] using `pattern`.
pub fn plan_rename_from_tags(
    paths: &[PathBuf],
    pattern: &str,
    conflict_policy: RenameConflictPolicy,
    sanitize_replacement: &str,
) -> AppResult<RenamePlan> {
    if paths.len() > MAX_BATCH_FILES {
        return Err(AppError::Metadata(format!(
            "batch size {} exceeds maximum limit of {MAX_BATCH_FILES} files",
            paths.len()
        )));
    }
    let mut snapshots = Vec::with_capacity(paths.len());
    for path in paths {
        let _ = validate_editable_target(path)?;
        snapshots.push(read_metadata(path)?);
    }
    plan_rename_from_snapshots(&snapshots, pattern, conflict_policy, sanitize_replacement)
}

/// Builds a non-destructive [`RenamePlan`] from already-loaded [`FileMetadataSnapshot`]s.
pub fn plan_rename_from_snapshots(
    snapshots: &[FileMetadataSnapshot],
    pattern: &str,
    conflict_policy: RenameConflictPolicy,
    sanitize_replacement: &str,
) -> AppResult<RenamePlan> {
    if snapshots.len() > MAX_BATCH_FILES {
        return Err(AppError::Metadata(format!(
            "batch size {} exceeds maximum limit of {MAX_BATCH_FILES} files",
            snapshots.len()
        )));
    }
    let template = Template::parse(pattern)?;

    // Reject duplicate physical inputs upfront.
    let mut seen_inputs = HashSet::with_capacity(snapshots.len());
    for snap in snapshots {
        let key = windows_path_key(&snap.path);
        if !seen_inputs.insert(key) {
            return Err(AppError::InvalidPath {
                path: snap.path.clone(),
                detail: "duplicate input path in rename batch".into(),
            });
        }
    }

    // Step 1: Render and sanitize base target stems for every snapshot.
    struct RenderedCandidate {
        parent: PathBuf,
        ext: String,
        sanitized_stem: String,
        notes: Vec<String>,
        error: Option<BatchItemError>,
    }

    let mut candidates = Vec::with_capacity(snapshots.len());
    let mut initial_dest_keys: HashMap<usize, String> = HashMap::new();
    let mut moving_source_keys: HashSet<String> = HashSet::new();

    for (idx, snap) in snapshots.iter().enumerate() {
        let parent = snap
            .path
            .parent()
            .ok_or_else(|| AppError::InvalidPath {
                path: snap.path.clone(),
                detail: "source file has no parent directory".into(),
            })?
            .to_path_buf();
        let ext = snap
            .path
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or_else(|| snap.format.extension())
            .to_owned();

        let ctx = TemplateContext::new(&snap.metadata, Some(&snap.path));
        let rendered = template.render(&ctx)?;
        match sanitize_filename_stem(&rendered, sanitize_replacement, &snap.path) {
            Ok(sanitized) => {
                let proposed = parent.join(format!("{}.{ext}", sanitized.stem));
                if proposed != snap.path {
                    moving_source_keys.insert(windows_path_key(&snap.path));
                }
                initial_dest_keys.insert(idx, windows_path_key(&proposed));
                candidates.push(RenderedCandidate {
                    parent,
                    ext,
                    sanitized_stem: sanitized.stem,
                    notes: sanitized.notes,
                    error: None,
                });
            }
            Err(err) => {
                candidates.push(RenderedCandidate {
                    parent,
                    ext,
                    sanitized_stem: String::new(),
                    notes: Vec::new(),
                    error: Some(BatchItemError::from(&err)),
                });
            }
        }
    }

    // Step 2: Resolve collisions (intra-batch and external disk files) and validate length/safety.
    let mut claimed_keys: HashSet<String> = HashSet::with_capacity(snapshots.len());
    let mut items = Vec::with_capacity(snapshots.len());
    let mut errors = Vec::new();
    let mut rename_count = 0_usize;
    let mut unchanged_count = 0_usize;
    let mut conflict_count = 0_usize;

    for (snap, cand) in snapshots.iter().zip(candidates) {
        if let Some(err) = cand.error {
            conflict_count += 1;
            errors.push(err.clone());
            items.push(PlannedRenameItem {
                from: snap.path.clone(),
                to: snap.path.clone(),
                format: snap.format,
                expected_revision: snap.revision.clone(),
                collision: false,
                unchanged: true,
                is_case_only: false,
                sanitized_notes: cand.notes,
                error: Some(err),
            });
            continue;
        }

        let src_key = windows_path_key(&snap.path);
        let mut suffix = 1_u32;
        let mut collision_occurred = false;

        let resolved: Result<PathBuf, AppError> = loop {
            let filename = if suffix == 1 {
                format!("{}.{}", cand.sanitized_stem, cand.ext)
            } else {
                format!("{} ({suffix}).{}", cand.sanitized_stem, cand.ext)
            };
            let dest = cand.parent.join(filename);
            if let Err(err) = validate_rename_destination(&dest, &cand.ext) {
                break Err(err);
            }

            let dst_key = windows_path_key(&dest);
            let is_same_case_key = dst_key == src_key;

            let intra_batch_conflict = claimed_keys.contains(&dst_key);
            let disk_conflict = if is_same_case_key {
                false
            } else {
                path_item_exists(&dest)? && !moving_source_keys.contains(&dst_key)
            };

            if intra_batch_conflict || disk_conflict {
                collision_occurred = true;
                match conflict_policy {
                    RenameConflictPolicy::Error => {
                        let detail = if intra_batch_conflict {
                            format!(
                                "intra-batch filename collision for `{}`",
                                dest.file_name().and_then(OsStr::to_str).unwrap_or_default()
                            )
                        } else {
                            format!("destination already exists on disk: {}", dest.display())
                        };
                        break Err(AppError::RenameConflict { path: dest, detail });
                    }
                    RenameConflictPolicy::Number => {
                        suffix = suffix
                            .checked_add(1)
                            .ok_or_else(|| AppError::RenameConflict {
                                path: dest,
                                detail: "no collision-free numbered filename is available".into(),
                            })?;
                        continue;
                    }
                }
            }

            claimed_keys.insert(dst_key);
            break Ok(dest);
        };

        match resolved {
            Ok(dest) => {
                let unchanged = dest == snap.path;
                let is_case_only = !unchanged && windows_path_key(&dest) == src_key;
                if unchanged {
                    unchanged_count += 1;
                } else {
                    rename_count += 1;
                }
                items.push(PlannedRenameItem {
                    from: snap.path.clone(),
                    to: dest,
                    format: snap.format,
                    expected_revision: snap.revision.clone(),
                    collision: collision_occurred,
                    unchanged,
                    is_case_only,
                    sanitized_notes: cand.notes,
                    error: None,
                });
            }
            Err(err) => {
                let item_err = BatchItemError::from(&err);
                conflict_count += 1;
                errors.push(item_err.clone());
                items.push(PlannedRenameItem {
                    from: snap.path.clone(),
                    to: cand
                        .parent
                        .join(format!("{}.{}", cand.sanitized_stem, cand.ext)),
                    format: snap.format,
                    expected_revision: snap.revision.clone(),
                    collision: collision_occurred,
                    unchanged: false,
                    is_case_only: false,
                    sanitized_notes: cand.notes,
                    error: Some(item_err),
                });
            }
        }
    }

    Ok(RenamePlan {
        pattern: pattern.to_owned(),
        conflict_policy,
        items,
        rename_count,
        unchanged_count,
        conflict_count,
        errors,
    })
}

/// Applies a conflict-free [`RenamePlan`] using safe 2-stage renames and optional [`UndoJournal`].
pub fn apply_rename_plan(
    plan: &RenamePlan,
    on_error: OnErrorPolicy,
    journal: Option<&UndoJournal>,
) -> AppResult<BatchExecutionResult> {
    if plan.conflict_count > 0 {
        let first = plan
            .errors
            .first()
            .map(|e| e.detail.as_str())
            .unwrap_or("unresolved rename conflict");
        return Err(AppError::RenameConflict {
            path: plan
                .errors
                .first()
                .and_then(|e| e.path.clone())
                .unwrap_or_default(),
            detail: format!(
                "cannot apply rename plan with {} conflict(s): {first}",
                plan.conflict_count
            ),
        });
    }

    let targets: Vec<EditTarget> = plan
        .items
        .iter()
        .map(|item| EditTarget {
            path: item.from.clone(),
            patch: TagPatch::default(),
            expected_revision: Some(item.expected_revision.clone()),
            rename_to: (!item.unchanged).then(|| item.to.clone()),
            force_rewrite: false,
        })
        .collect();

    let options = BatchEditOptions {
        on_error,
        ..BatchEditOptions::default()
    };
    let batch_plan = plan_batch_edit(&targets, &options)?;
    apply_batch_edit(
        &batch_plan,
        journal,
        Some(&format!("Rename from tags (`{}`)", plan.pattern)),
    )
}

// =========================================================================
// Cover artwork extraction (§4.3.2 & §5.5)
// =========================================================================

/// Extracts embedded artwork from audio files using no-clobber atomic writes,
/// optional C2PA stripping, and optional SHA-256 deduplication.
pub fn extract_artwork(
    paths: &[PathBuf],
    options: &ExtractArtworkOptions,
) -> AppResult<ExtractArtworkResult> {
    if paths.len() > MAX_BATCH_FILES {
        return Err(AppError::Metadata(format!(
            "batch size {} exceeds maximum limit of {MAX_BATCH_FILES} files",
            paths.len()
        )));
    }
    let template = Template::parse(&options.filename_template)?;
    if let Some(dir) = &options.output_dir {
        validate_safe_path(dir)?;
        if !options.dry_run {
            fs::create_dir_all(dir).map_err(|source| AppError::Filesystem {
                stage: "prepare",
                path: dir.clone(),
                source,
            })?;
        }
        if dir.exists() {
            validate_directory_chain(dir)?;
        }
    }

    let mut extracted = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let mut seen_hashes = HashSet::new();
    let mut claimed_paths = HashSet::new();

    for path in paths {
        if let Err(err) = validate_editable_target(path) {
            errors.push(BatchItemError::from(&err));
            continue;
        }
        let snap = match read_metadata(path) {
            Ok(s) => s,
            Err(err) => {
                errors.push(BatchItemError::from(&err));
                continue;
            }
        };
        let Some(pic) = snap.metadata.pictures.get(options.picture_index) else {
            skipped.push(SkippedArtworkItem {
                source_audio: path.clone(),
                reason: format!("no embedded picture at index {}", options.picture_index),
            });
            continue;
        };
        let Some(raw) = pic.raw_bytes.as_deref() else {
            skipped.push(SkippedArtworkItem {
                source_audio: path.clone(),
                reason: "embedded picture payload unavailable".into(),
            });
            continue;
        };

        let (bytes, c2pa_stripped) = if options.strip_c2pa {
            match strip_image_c2pa(raw) {
                Some((clean, _)) => (clean, true),
                None => (raw.to_vec(), false),
            }
        } else {
            (raw.to_vec(), false)
        };

        let digest = sha256_hex(&bytes);
        if options.deduplicate_by_sha256 && !seen_hashes.insert(digest.clone()) {
            skipped.push(SkippedArtworkItem {
                source_audio: path.clone(),
                reason: format!("duplicate artwork skipped (sha256={digest})"),
            });
            continue;
        }

        let target_dir = match &options.output_dir {
            Some(dir) => dir.clone(),
            None => match path.parent() {
                Some(p) => p.to_path_buf(),
                None => {
                    errors.push(BatchItemError::from(&AppError::InvalidPath {
                        path: path.clone(),
                        detail: "audio path has no parent directory".into(),
                    }));
                    continue;
                }
            },
        };

        let ctx = TemplateContext::new(&snap.metadata, Some(path));
        let rendered = match template.render(&ctx) {
            Ok(s) => s,
            Err(err) => {
                errors.push(BatchItemError::from(&err));
                continue;
            }
        };
        let sanitized = match sanitize_filename_stem(&rendered, &options.sanitize_replacement, path)
        {
            Ok(s) => s,
            Err(err) => {
                errors.push(BatchItemError::from(&err));
                continue;
            }
        };

        let ext = mime_to_extension(&pic.mime_type);
        let output_image =
            match choose_noclobber_path(&target_dir, &sanitized.stem, ext, &mut claimed_paths) {
                Ok(p) => p,
                Err(err) => {
                    errors.push(BatchItemError::from(&err));
                    continue;
                }
            };

        if !options.dry_run {
            if let Err(err) = validate_output_path(&output_image, ext).and_then(|()| {
                write_noclobber(&output_image, |file| {
                    file.write_all(&bytes)?;
                    Ok(())
                })
            }) {
                errors.push(BatchItemError::from(&err));
                continue;
            }
        }

        extracted.push(ExtractedArtworkItem {
            source_audio: path.clone(),
            output_image,
            width: pic.width,
            height: pic.height,
            byte_len: bytes.len(),
            sha256: digest,
            c2pa_stripped,
        });
    }

    Ok(ExtractArtworkResult {
        extracted,
        skipped,
        errors,
    })
}

fn mime_to_extension(mime: &str) -> &'static str {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("png") {
        "png"
    } else if lower.contains("webp") {
        "webp"
    } else {
        "jpg"
    }
}

fn choose_noclobber_path(
    dir: &Path,
    stem: &str,
    ext: &str,
    claimed: &mut HashSet<String>,
) -> AppResult<PathBuf> {
    let mut suffix = 1_u32;
    loop {
        let filename = if suffix == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({suffix}).{ext}")
        };
        let candidate = dir.join(filename);
        validate_safe_path(&candidate)?;
        if windows_utf16_len(&candidate) > 240 {
            return Err(AppError::InvalidPath {
                path: candidate,
                detail: "planned artwork output path exceeds 240 UTF-16 units".into(),
            });
        }
        let key = windows_path_key(&candidate);
        if claimed.contains(&key) || path_item_exists(&candidate)? {
            suffix = suffix.checked_add(1).ok_or_else(|| AppError::InvalidPath {
                path: candidate,
                detail: "no collision-free artwork output filename is available".into(),
            })?;
            continue;
        }
        claimed.insert(key);
        return Ok(candidate);
    }
}

// =========================================================================
// Core atomic write + post-write verification primitives (shared with journal)
// =========================================================================

/// Atomically rewrites metadata on `path` via a sibling temporary file, running
/// full container/audio/tag post-write verification before replacing `path`.
pub(crate) fn write_metadata_atomic_verified(
    path: &Path,
    format: AudioFormat,
    expected_rev: &FileRevision,
    target_metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<(WriteMetadataOutcome, FileRevision)> {
    match format {
        AudioFormat::Wav => {
            let before_riff = RiffFile::read(path).map_err(|e| e.at_path("read", path))?;
            let before_wav_sig = WavAudioSignature::from_riff(&before_riff, options.strip_c2pa)
                .map_err(|e| e.at_path("validate", path))?;

            let mut working_riff = before_riff;
            let write_outcome = wav::apply_to_riff(&mut working_riff, target_metadata, options)?;

            write_replace(
                path,
                expected_rev,
                |temp_path| {
                    let mut temp_file =
                        File::create(temp_path).map_err(|source| AppError::Filesystem {
                            stage: "write",
                            path: path.to_path_buf(),
                            source,
                        })?;
                    working_riff
                        .emit(&mut temp_file)
                        .map_err(|e| e.at_path("write", path))?;
                    temp_file.flush().map_err(|source| AppError::Filesystem {
                        stage: "write",
                        path: path.to_path_buf(),
                        source,
                    })?;
                    Ok(write_outcome)
                },
                |temp_path| {
                    verify_wav_temp(path, temp_path, &before_wav_sig, target_metadata, options)
                },
            )
        }
        AudioFormat::Mp3 | AudioFormat::Ogg | AudioFormat::Flac => {
            let before_snap = read_by_format(path, format)?;
            write_replace(
                path,
                expected_rev,
                |temp_path| {
                    copy_file_verified(path, temp_path, expected_rev.byte_len)?;
                    write_non_wav_by_format(temp_path, format, target_metadata, options)
                },
                |temp_path| {
                    verify_non_wav_temp(
                        path,
                        temp_path,
                        format,
                        &before_snap,
                        target_metadata,
                        options,
                    )
                },
            )
        }
    }
}

/// Atomically restores an exact list of RIFF chunks onto a WAV file (used by
/// byte-exact WAV Undo and combined edit+rename rollback), verifying `fmt `,
/// `data` SHA-256, and every chunk byte-for-byte before committing.
pub(crate) fn write_wav_chunks_atomic_verified(
    path: &Path,
    expected_rev: &FileRevision,
    expected_chunks: &[Chunk],
) -> AppResult<FileRevision> {
    let before_riff = RiffFile::read(path).map_err(|e| e.at_path("read", path))?;
    let before_sig = WavAudioSignature::from_riff(&before_riff, true)
        .map_err(|e| e.at_path("validate", path))?;
    let restored_riff = RiffFile {
        chunks: expected_chunks.to_vec(),
    };

    let ((), new_rev) = write_replace(
        path,
        expected_rev,
        |temp_path| {
            let mut temp_file = File::create(temp_path).map_err(|source| AppError::Filesystem {
                stage: "write",
                path: path.to_path_buf(),
                source,
            })?;
            restored_riff
                .emit(&mut temp_file)
                .map_err(|e| e.at_path("write", path))?;
            temp_file.flush().map_err(|source| AppError::Filesystem {
                stage: "write",
                path: path.to_path_buf(),
                source,
            })?;
            Ok(())
        },
        |temp_path| {
            let reparsed = RiffFile::read(temp_path).map_err(|e| AppError::VerificationFailed {
                path: path.to_path_buf(),
                detail: format!("restored WAV failed to re-parse: {e}"),
            })?;
            before_sig.verify_against(path, &reparsed)?;
            if reparsed.chunks.len() != expected_chunks.len() {
                return Err(AppError::VerificationFailed {
                    path: path.to_path_buf(),
                    detail: format!(
                        "restored WAV chunk count mismatch (expected {}, got {})",
                        expected_chunks.len(),
                        reparsed.chunks.len()
                    ),
                });
            }
            for (idx, (actual, expected)) in reparsed
                .chunks
                .iter()
                .zip(expected_chunks.iter())
                .enumerate()
            {
                if actual.id != expected.id || actual.payload != expected.payload {
                    return Err(AppError::VerificationFailed {
                        path: path.to_path_buf(),
                        detail: format!("restored WAV chunk #{idx} did not match byte-for-byte"),
                    });
                }
            }
            Ok(())
        },
    )?;

    Ok(new_rev)
}

/// Streams `src` into `dst` (never opening `src` for writing) and confirms the copied
/// byte count matches `expected_len`.
fn copy_file_verified(src: &Path, dst: &Path, expected_len: u64) -> AppResult<()> {
    let mut reader = File::open(src).map_err(|source| map_lock_or_fs_error("read", src, source))?;
    let mut writer = File::create(dst).map_err(|source| AppError::Filesystem {
        stage: "write",
        path: dst.to_path_buf(),
        source,
    })?;
    let copied = io::copy(&mut reader, &mut writer)
        .map_err(|source| map_lock_or_fs_error("write", src, source))?;
    writer.flush().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: dst.to_path_buf(),
        source,
    })?;
    if copied != expected_len {
        return Err(AppError::StaleFile {
            path: src.to_path_buf(),
            detail: format!(
                "source file size changed during copy (expected {expected_len}, copied {copied})"
            ),
        });
    }
    Ok(())
}

fn read_by_format(path: &Path, format: AudioFormat) -> AppResult<FileMetadataSnapshot> {
    match format {
        AudioFormat::Wav => wav::read_path(path),
        AudioFormat::Mp3 => mp3::read_path(path),
        AudioFormat::Ogg => ogg::read_path(path),
        AudioFormat::Flac => flac::read_path(path),
    }
}

fn write_non_wav_by_format(
    path: &Path,
    format: AudioFormat,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<WriteMetadataOutcome> {
    match format {
        AudioFormat::Wav => unreachable!("WAV writes use RiffFile::emit directly"),
        AudioFormat::Mp3 => mp3::write_path(path, metadata, options),
        AudioFormat::Ogg => ogg::write_path(path, metadata, options),
        AudioFormat::Flac => flac::write_path(path, metadata, options),
    }
}

/// Invariant signature of a WAV file's audio payload and unedited chunks.
struct WavAudioSignature {
    fmt_payload: Vec<u8>,
    data_len: usize,
    data_sha256: String,
    preserved_chunks: Vec<([u8; 4], Vec<u8>)>,
    strip_c2pa: bool,
}

impl WavAudioSignature {
    fn from_riff(riff: &RiffFile, strip_c2pa: bool) -> AppResult<Self> {
        let fmt_idx = riff.fmt_chunk_index()?;
        let data_idx = riff.data_chunk_index()?;
        let fmt_payload = riff.chunks[fmt_idx].payload.clone();
        let data_payload = &riff.chunks[data_idx].payload;
        let data_len = data_payload.len();
        let data_sha256 = sha256_hex(data_payload);

        let preserved_chunks = riff
            .chunks
            .iter()
            .filter(|c| is_preserved_wav_chunk(c, strip_c2pa))
            .map(|c| (c.id, c.payload.clone()))
            .collect();

        Ok(Self {
            fmt_payload,
            data_len,
            data_sha256,
            preserved_chunks,
            strip_c2pa,
        })
    }

    fn verify_against(&self, logical_path: &Path, after: &RiffFile) -> AppResult<()> {
        let fmt_idx = after
            .fmt_chunk_index()
            .map_err(|e| AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!("post-write WAV missing fmt chunk: {e}"),
            })?;
        if after.chunks[fmt_idx].payload != self.fmt_payload {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: "post-write WAV `fmt ` chunk bytes changed".into(),
            });
        }

        let data_idx = after
            .data_chunk_index()
            .map_err(|e| AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!("post-write WAV missing data chunk: {e}"),
            })?;
        let after_data = &after.chunks[data_idx].payload;
        if after_data.len() != self.data_len || sha256_hex(after_data) != self.data_sha256 {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: "post-write WAV `data` chunk length or SHA-256 changed".into(),
            });
        }

        let after_preserved: Vec<([u8; 4], &[u8])> = after
            .chunks
            .iter()
            .filter(|c| is_preserved_wav_chunk(c, self.strip_c2pa))
            .map(|c| (c.id, c.payload.as_slice()))
            .collect();

        if after_preserved.len() != self.preserved_chunks.len() {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!(
                    "post-write WAV non-tag chunk count changed (expected {}, got {})",
                    self.preserved_chunks.len(),
                    after_preserved.len()
                ),
            });
        }
        for (idx, ((exp_id, exp_bytes), (act_id, act_bytes))) in self
            .preserved_chunks
            .iter()
            .zip(after_preserved.iter())
            .enumerate()
        {
            if exp_id != act_id || exp_bytes.as_slice() != *act_bytes {
                return Err(AppError::VerificationFailed {
                    path: logical_path.to_path_buf(),
                    detail: format!(
                        "post-write WAV preserved chunk #{idx} (`{}`) was altered",
                        String::from_utf8_lossy(exp_id)
                    ),
                });
            }
        }
        Ok(())
    }
}

fn is_preserved_wav_chunk(chunk: &Chunk, strip_c2pa: bool) -> bool {
    if chunk.id == ID3_LOWER || chunk.id == ID3_UPPER {
        return false;
    }
    if chunk.id == LIST_ID && chunk.payload.len() >= 4 && &chunk.payload[..4] == b"INFO" {
        return false;
    }
    if strip_c2pa && chunk.id == C2PA_ID {
        return false;
    }
    true
}

fn verify_wav_temp(
    logical_path: &Path,
    temp_path: &Path,
    before_sig: &WavAudioSignature,
    expected: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<()> {
    let after_riff = RiffFile::read(temp_path).map_err(|e| AppError::VerificationFailed {
        path: logical_path.to_path_buf(),
        detail: format!("post-write WAV failed to re-parse: {e}"),
    })?;
    before_sig.verify_against(logical_path, &after_riff)?;

    let read_back = wav::read_from_riff(&after_riff).map_err(|e| AppError::VerificationFailed {
        path: logical_path.to_path_buf(),
        detail: format!("post-write WAV metadata read failed: {e}"),
    })?;

    match options.wav_tag_policy {
        WavTagPolicy::Id3AndListInfoSync => {
            verify_canonical_metadata(
                logical_path,
                AudioFormat::Wav,
                expected,
                &read_back.metadata,
                options.strip_c2pa,
            )?;
            if !read_back.diagnostics.wav_sync_mismatches.is_empty() {
                return Err(AppError::VerificationFailed {
                    path: logical_path.to_path_buf(),
                    detail: format!(
                        "post-write WAV id3/LIST-INFO sync mismatch: {:?}",
                        read_back.diagnostics.wav_sync_mismatches
                    ),
                });
            }
        }
        WavTagPolicy::Id3Only => {
            let actual_id3_meta = if let Some(chunk) = after_riff
                .chunks
                .iter()
                .find(|c| c.id == ID3_LOWER || c.id == ID3_UPPER)
            {
                let parsed = parse_id3v2_bytes(&chunk.payload).map_err(|e| {
                    AppError::VerificationFailed {
                        path: logical_path.to_path_buf(),
                        detail: format!("post-write WAV id3 chunk failed to re-parse: {e}"),
                    }
                })?;
                read_id3v2_tag(&parsed).metadata
            } else {
                TrackMetadata::default()
            };
            verify_canonical_metadata(
                logical_path,
                AudioFormat::Wav,
                expected,
                &actual_id3_meta,
                options.strip_c2pa,
            )?;
        }
        WavTagPolicy::ListInfoOnly => {
            // Re-parse only the `LIST/INFO` chunk to verify the 10 supported text fields.
            let info_only_riff = RiffFile {
                chunks: after_riff
                    .chunks
                    .iter()
                    .filter(|c| c.id != ID3_LOWER && c.id != ID3_UPPER)
                    .cloned()
                    .collect(),
            };
            let info_read =
                wav::read_from_riff(&info_only_riff).map_err(|e| AppError::VerificationFailed {
                    path: logical_path.to_path_buf(),
                    detail: format!("post-write WAV LIST/INFO read failed: {e}"),
                })?;
            verify_wav_list_info_fields(logical_path, expected, &info_read.metadata)?;
        }
    }

    if options.strip_c2pa && !read_back.diagnostics.c2pa_locations.is_empty() {
        return Err(AppError::VerificationFailed {
            path: logical_path.to_path_buf(),
            detail: format!(
                "post-write WAV still contains C2PA after strip_c2pa=true: {:?}",
                read_back.diagnostics.c2pa_locations
            ),
        });
    }

    Ok(())
}

fn verify_non_wav_temp(
    logical_path: &Path,
    temp_path: &Path,
    format: AudioFormat,
    before_snap: &FileMetadataSnapshot,
    expected: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<()> {
    let after_snap =
        read_by_format(temp_path, format).map_err(|e| AppError::VerificationFailed {
            path: logical_path.to_path_buf(),
            detail: format!("post-write {} failed to re-parse: {e}", format.as_str()),
        })?;

    // Verify audio stream technical properties remained invariant (§3.3.5).
    if after_snap.audio_info.sample_rate != before_snap.audio_info.sample_rate
        || after_snap.audio_info.channels != before_snap.audio_info.channels
        || after_snap.audio_info.bits_per_sample != before_snap.audio_info.bits_per_sample
        || after_snap.audio_info.duration_ms != before_snap.audio_info.duration_ms
    {
        return Err(AppError::VerificationFailed {
            path: logical_path.to_path_buf(),
            detail: format!(
                "post-write audio stream properties changed (before={:?}, after={:?})",
                before_snap.audio_info, after_snap.audio_info
            ),
        });
    }

    // Special case: MP3 with all ID3v2 fields cleared while untouched ID3v1/APEv2 fallback exists.
    let mp3_cleared_with_fallback = format == AudioFormat::Mp3
        && expected.is_empty()
        && !after_snap
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c.starts_with("ID3v2"));

    if !mp3_cleared_with_fallback {
        verify_canonical_metadata(
            logical_path,
            format,
            expected,
            &after_snap.metadata,
            options.strip_c2pa,
        )?;
    }

    if options.strip_c2pa && !after_snap.diagnostics.c2pa_locations.is_empty() {
        return Err(AppError::VerificationFailed {
            path: logical_path.to_path_buf(),
            detail: format!(
                "post-write {} still contains C2PA after strip_c2pa=true: {:?}",
                format.as_str(),
                after_snap.diagnostics.c2pa_locations
            ),
        });
    }

    Ok(())
}

fn norm_opt_str(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|v| !v.is_empty())
}

fn verify_wav_list_info_fields(
    logical_path: &Path,
    expected: &TrackMetadata,
    actual: &TrackMetadata,
) -> AppResult<()> {
    let checks: [(&str, Option<&str>, Option<&str>); 9] = [
        (
            "title",
            norm_opt_str(&expected.title),
            norm_opt_str(&actual.title),
        ),
        (
            "artist",
            norm_opt_str(&expected.artist),
            norm_opt_str(&actual.artist),
        ),
        (
            "album",
            norm_opt_str(&expected.album),
            norm_opt_str(&actual.album),
        ),
        (
            "date",
            norm_opt_str(&expected.date),
            norm_opt_str(&actual.date),
        ),
        (
            "genre",
            norm_opt_str(&expected.genre),
            norm_opt_str(&actual.genre),
        ),
        (
            "comment",
            norm_opt_str(&expected.comment),
            norm_opt_str(&actual.comment),
        ),
        (
            "copyright",
            norm_opt_str(&expected.copyright),
            norm_opt_str(&actual.copyright),
        ),
        (
            "isrc",
            norm_opt_str(&expected.isrc),
            norm_opt_str(&actual.isrc),
        ),
        (
            "encoder",
            norm_opt_str(&expected.encoder),
            norm_opt_str(&actual.encoder),
        ),
    ];
    for (field, exp, act) in checks {
        if exp != act {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!(
                    "post-write LIST/INFO field `{field}` mismatch (expected {exp:?}, got {act:?})"
                ),
            });
        }
    }
    if expected.track_number != actual.track_number {
        return Err(AppError::VerificationFailed {
            path: logical_path.to_path_buf(),
            detail: format!(
                "post-write LIST/INFO field `track_number` mismatch (expected {:?}, got {:?})",
                expected.track_number, actual.track_number
            ),
        });
    }
    Ok(())
}

fn verify_canonical_metadata(
    logical_path: &Path,
    format: AudioFormat,
    expected: &TrackMetadata,
    actual: &TrackMetadata,
    strip_c2pa: bool,
) -> AppResult<()> {
    let str_checks: [(&str, Option<&str>, Option<&str>); 14] = [
        (
            "title",
            norm_opt_str(&expected.title),
            norm_opt_str(&actual.title),
        ),
        (
            "artist",
            norm_opt_str(&expected.artist),
            norm_opt_str(&actual.artist),
        ),
        (
            "album",
            norm_opt_str(&expected.album),
            norm_opt_str(&actual.album),
        ),
        (
            "album_artist",
            norm_opt_str(&expected.album_artist),
            norm_opt_str(&actual.album_artist),
        ),
        (
            "date",
            norm_opt_str(&expected.date),
            norm_opt_str(&actual.date),
        ),
        (
            "genre",
            norm_opt_str(&expected.genre),
            norm_opt_str(&actual.genre),
        ),
        (
            "composer",
            norm_opt_str(&expected.composer),
            norm_opt_str(&actual.composer),
        ),
        (
            "comment",
            norm_opt_str(&expected.comment),
            norm_opt_str(&actual.comment),
        ),
        (
            "lyrics",
            norm_opt_str(&expected.lyrics),
            norm_opt_str(&actual.lyrics),
        ),
        (
            "initial_key",
            norm_opt_str(&expected.initial_key),
            norm_opt_str(&actual.initial_key),
        ),
        (
            "copyright",
            norm_opt_str(&expected.copyright),
            norm_opt_str(&actual.copyright),
        ),
        (
            "publisher",
            norm_opt_str(&expected.publisher),
            norm_opt_str(&actual.publisher),
        ),
        (
            "isrc",
            norm_opt_str(&expected.isrc),
            norm_opt_str(&actual.isrc),
        ),
        (
            "encoder",
            norm_opt_str(&expected.encoder),
            norm_opt_str(&actual.encoder),
        ),
    ];
    for (field, exp, act) in str_checks {
        if exp != act {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!(
                    "post-write field `{field}` mismatch (expected {exp:?}, got {act:?})"
                ),
            });
        }
    }

    let num_checks: [(&str, Option<u32>, Option<u32>); 5] = [
        ("track_number", expected.track_number, actual.track_number),
        ("track_total", expected.track_total, actual.track_total),
        ("disc_number", expected.disc_number, actual.disc_number),
        ("disc_total", expected.disc_total, actual.disc_total),
        ("bpm", expected.bpm, actual.bpm),
    ];
    for (field, exp, act) in num_checks {
        if exp != act {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!(
                    "post-write field `{field}` mismatch (expected {exp:?}, got {act:?})"
                ),
            });
        }
    }

    // Verify expected custom tags (ignoring keys Vorbis cannot legally encode).
    let expected_custom: BTreeMap<String, Vec<String>> = expected
        .custom
        .iter()
        .filter_map(|(k, vals)| {
            let norm = TrackMetadata::normalize_custom_key(k);
            if norm.is_empty() {
                return None;
            }
            if matches!(format, AudioFormat::Ogg | AudioFormat::Flac) && !is_valid_vorbis_key(&norm)
            {
                return None;
            }
            let non_empty: Vec<String> = vals.iter().filter(|v| !v.is_empty()).cloned().collect();
            (!non_empty.is_empty()).then_some((norm, non_empty))
        })
        .collect();

    for (key, exp_vals) in &expected_custom {
        if actual.custom.get(key) != Some(exp_vals) {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!(
                    "post-write custom field `{key}` mismatch (expected {:?}, got {:?})",
                    exp_vals,
                    actual.custom.get(key)
                ),
            });
        }
    }

    // Verify embedded pictures (accounting for structural C2PA strip changing sha256).
    let expected_pics: Vec<(PictureKind, String, String)> = expected
        .pictures
        .iter()
        .filter_map(|slot| {
            let raw = slot.raw_bytes.as_deref()?;
            let digest = if strip_c2pa {
                match c2pa::strip_image_bytes(raw) {
                    Some((clean, _)) => sha256_hex(&clean),
                    None => sha256_hex(raw),
                }
            } else {
                sha256_hex(raw)
            };
            Some((slot.picture_type, slot.description.clone(), digest))
        })
        .collect();

    if actual.pictures.len() != expected_pics.len() {
        return Err(AppError::VerificationFailed {
            path: logical_path.to_path_buf(),
            detail: format!(
                "post-write picture count mismatch (expected {}, got {})",
                expected_pics.len(),
                actual.pictures.len()
            ),
        });
    }
    for (idx, ((exp_kind, exp_desc, exp_sha), act)) in
        expected_pics.iter().zip(actual.pictures.iter()).enumerate()
    {
        if act.picture_type != *exp_kind || act.description != *exp_desc || act.sha256 != *exp_sha {
            return Err(AppError::VerificationFailed {
                path: logical_path.to_path_buf(),
                detail: format!(
                    "post-write picture[{idx}] mismatch (expected kind={exp_kind:?} sha={exp_sha}, got kind={:?} sha={})",
                    act.picture_type, act.sha256
                ),
            });
        }
    }

    Ok(())
}

// =========================================================================
// Safe rename and full-backup helpers
// =========================================================================

/// Safely renames `from` to `to` in the same directory:
/// - Handles Windows case-only renames (`track01.mp3` -> `Track01.mp3`) via a
///   2-stage sibling temporary rename so NTFS / SMB directory entries always update.
/// - Refuses to overwrite an existing unrelated file at `to`.
/// - Maps Windows sharing/lock violations to retryable [`AppError::FileLocked`].
pub(crate) fn execute_safe_rename(from: &Path, to: &Path) -> AppResult<()> {
    if from == to {
        return Ok(());
    }
    let meta = fs::symlink_metadata(from)
        .map_err(|source| map_lock_or_fs_error("commit", from, source))?;
    if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
        return Err(AppError::InvalidPath {
            path: from.to_path_buf(),
            detail: "rename source must be a regular non-link file".into(),
        });
    }
    let parent = from.parent().ok_or_else(|| AppError::InvalidPath {
        path: from.to_path_buf(),
        detail: "rename source has no parent directory".into(),
    })?;
    validate_directory_chain(parent)?;

    let from_key = windows_path_key(from);
    let to_key = windows_path_key(to);
    if from_key == to_key {
        // 2-stage rename for Windows case-only changes (§3.3.7).
        let temp = unique_rename_staging_path(parent);
        fs::rename(from, &temp).map_err(|source| map_lock_or_fs_error("commit", from, source))?;
        if let Err(source) = fs::rename(&temp, to) {
            let _ = fs::rename(&temp, from);
            return Err(map_lock_or_fs_error("commit", to, source));
        }
        return Ok(());
    }

    if path_item_exists(to)? {
        return Err(AppError::RenameConflict {
            path: to.to_path_buf(),
            detail: "rename destination already exists on disk".into(),
        });
    }

    fs::rename(from, to).map_err(|source| map_lock_or_fs_error("commit", from, source))
}

fn create_full_backup(source_path: &Path, policy: &FullBackupPolicy) -> AppResult<Option<PathBuf>> {
    let (target_dir, base_name) = match policy {
        FullBackupPolicy::Disabled => return Ok(None),
        FullBackupPolicy::SameDirectory => {
            let parent = source_path.parent().ok_or_else(|| AppError::InvalidPath {
                path: source_path.to_path_buf(),
                detail: "source has no parent directory for backup".into(),
            })?;
            let filename = source_path
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| AppError::InvalidPath {
                    path: source_path.to_path_buf(),
                    detail: "source filename is not valid Unicode".into(),
                })?;
            (parent.to_path_buf(), filename.to_owned())
        }
        FullBackupPolicy::ManagedDirectory { dir } => {
            validate_safe_path(dir)?;
            fs::create_dir_all(dir).map_err(|source| AppError::Filesystem {
                stage: "prepare",
                path: dir.clone(),
                source,
            })?;
            validate_directory_chain(dir)?;
            let filename = source_path
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| AppError::InvalidPath {
                    path: source_path.to_path_buf(),
                    detail: "source filename is not valid Unicode".into(),
                })?;
            (dir.clone(), format!("{}_{}", now_unix_ms(), filename))
        }
    };

    let mut suffix = 1_u32;
    let backup_path = loop {
        let name = if suffix == 1 {
            format!("{base_name}.bak")
        } else {
            format!("{base_name}.bak ({suffix})")
        };
        let candidate = target_dir.join(name);
        if !path_item_exists(&candidate)? {
            break candidate;
        }
        suffix = suffix.checked_add(1).ok_or_else(|| AppError::InvalidPath {
            path: candidate,
            detail: "no collision-free backup filename is available".into(),
        })?;
    };

    write_noclobber(&backup_path, |file| {
        let mut src = File::open(source_path)
            .map_err(|source| map_lock_or_fs_error("read", source_path, source))?;
        io::copy(&mut src, file)?;
        Ok(())
    })?;

    Ok(Some(backup_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::riff::Chunk;

    #[test]
    fn managed_wav_chunk_classification_keeps_bext_ixml_adtl_and_data_preserved() {
        assert!(is_managed_wav_chunk(&Chunk {
            id: *b"id3 ",
            payload: vec![1, 2],
        }));
        assert!(is_managed_wav_chunk(&Chunk {
            id: *b"ID3 ",
            payload: vec![1, 2],
        }));
        assert!(is_managed_wav_chunk(&Chunk {
            id: *b"C2PA",
            payload: vec![1, 2],
        }));
        assert!(is_managed_wav_chunk(&Chunk {
            id: *b"LIST",
            payload: b"INFOINAM".to_vec(),
        }));
        // Non-INFO LIST (e.g. LIST/adtl), fmt, data, bext, iXML, custom chunks are preserved.
        assert!(!is_managed_wav_chunk(&Chunk {
            id: *b"LIST",
            payload: b"adtl".to_vec(),
        }));
        assert!(!is_managed_wav_chunk(&Chunk {
            id: *b"fmt ",
            payload: vec![0; 16],
        }));
        assert!(!is_managed_wav_chunk(&Chunk {
            id: *b"data",
            payload: vec![0; 16],
        }));
        assert!(!is_managed_wav_chunk(&Chunk {
            id: *b"bext",
            payload: vec![0; 33],
        }));
        assert!(!is_managed_wav_chunk(&Chunk {
            id: *b"iXML",
            payload: b"<BWFXML/>".to_vec(),
        }));
    }

    #[test]
    fn post_write_verification_rejects_corrupted_wav_data_chunk() {
        let fmt_payload = vec![
            0x01, 0x00, 0x01, 0x00, 0x44, 0xAC, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
        ];
        let before = RiffFile {
            chunks: vec![
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_payload.clone(),
                },
                Chunk {
                    id: *b"bext",
                    payload: vec![0xAA; 17],
                },
                Chunk {
                    id: *b"data",
                    payload: vec![0x11, 0x22, 0x33, 0x44],
                },
            ],
        };
        let sig = WavAudioSignature::from_riff(&before, true).unwrap();

        // Corrupt 1 byte in `data` chunk.
        let mut altered_data = before.clone();
        altered_data.chunks[2].payload[0] ^= 0xFF;
        let err = sig
            .verify_against(Path::new("C:/x.wav"), &altered_data)
            .unwrap_err();
        assert_eq!(err.code(), "verification_failed");

        // Corrupt 1 byte in `bext` chunk.
        let mut altered_bext = before.clone();
        altered_bext.chunks[1].payload[5] ^= 0x01;
        let err = sig
            .verify_against(Path::new("C:/x.wav"), &altered_bext)
            .unwrap_err();
        assert_eq!(err.code(), "verification_failed");
    }

    #[test]
    fn plan_draft_edit_surfaces_c2pa_and_rejects_stale_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c2pa_track.wav");
        let fmt_payload = vec![
            0x01, 0x00, 0x01, 0x00, 0x44, 0xAC, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
        ];
        let riff = RiffFile {
            chunks: vec![
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_payload,
                },
                Chunk {
                    id: *b"C2PA",
                    payload: b"fake-c2pa-manifest".to_vec(),
                },
                Chunk {
                    id: *b"data",
                    payload: vec![0_u8; 64],
                },
            ],
        };
        let mut f = File::create(&path).unwrap();
        riff.emit(&mut f).unwrap();
        drop(f);

        let snap = read_metadata(&path).unwrap();
        assert!(snap
            .diagnostics
            .c2pa_locations
            .iter()
            .any(|l| l == "riff:C2PA"));

        let mut after = snap.metadata.clone();
        after.title = Some("Draft Title".into());

        // Default strip_c2pa = true must explicitly surface riff:C2PA in diff.
        let plan_strip = plan_draft_edit(
            &[DraftEditTarget {
                path: path.clone(),
                after_metadata: after.clone(),
                expected_revision: Some(snap.revision.clone()),
                rename_to: None,
                force_rewrite: false,
            }],
            &BatchEditOptions::default(),
        )
        .unwrap();
        assert_eq!(plan_strip.affected_count, 1);
        assert_eq!(plan_strip.c2pa_removal_count, 1);
        assert!(plan_strip.items[0]
            .diff
            .c2pa_removals
            .iter()
            .any(|l| l == "riff:C2PA"));

        // With strip_c2pa = false, C2PA is preserved and not listed for removal.
        let mut keep_opts = BatchEditOptions::default();
        keep_opts.write.strip_c2pa = false;
        let plan_keep = plan_draft_edit(
            &[DraftEditTarget {
                path: path.clone(),
                after_metadata: after.clone(),
                expected_revision: Some(snap.revision.clone()),
                rename_to: None,
                force_rewrite: false,
            }],
            &keep_opts,
        )
        .unwrap();
        assert_eq!(plan_keep.c2pa_removal_count, 0);
        assert!(plan_keep.items[0].diff.c2pa_removals.is_empty());

        // Stale revision must be rejected before planning succeeds.
        let stale_rev = FileRevision::from_bytes(b"different", 123);
        let err = plan_draft_edit(
            &[DraftEditTarget {
                path,
                after_metadata: after,
                expected_revision: Some(stale_rev),
                rename_to: None,
                force_rewrite: false,
            }],
            &BatchEditOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "stale_file");
    }
}
