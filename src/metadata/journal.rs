//! Persistent disk-backed batch Undo journal with content-addressed blob storage,
//! byte-exact WAV tag chunk restoration, retention GC, and optimistic-lock safety
//! (design doc §3.3.6, §3.3.7, §5.5, §8 #7).

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::audio::atomic::{write_file_atomic, write_noclobber};
use crate::audio::riff::{Chunk, RiffFile};
use crate::error::{AppError, AppResult};
use crate::metadata::codec::read_metadata;
use crate::metadata::edit::{
    execute_safe_rename, is_managed_wav_chunk, write_metadata_atomic_verified,
    write_wav_chunks_atomic_verified, BatchItemError, OnErrorPolicy,
};
use crate::metadata::model::{
    sha256_hex, AudioFormat, FileDiff, FileMetadataSnapshot, FileRevision, Id3v1Policy,
    Id3v2VersionPolicy, MetadataWriteOptions, TrackMetadata,
};
use crate::pipeline::plan::{
    path_item_exists, validate_directory_chain, validate_editable_target,
    validate_rename_destination, windows_path_key,
};

/// Current on-disk journal schema version.
pub const UNDO_SCHEMA_VERSION: u32 = 1;
/// Default maximum number of retained undo batches (design doc §3.3.6).
pub const DEFAULT_MAX_UNDO_BATCHES: usize = 20;
/// Default maximum total disk footprint for the undo journal: 500 MiB (design doc §3.3.6).
pub const DEFAULT_MAX_UNDO_BYTES: u64 = 500 * 1024 * 1024;
/// Environment variable overriding the default `%APPDATA%` / `%LOCALAPPDATA%` root (design doc §8 #7).
pub const DATA_DIR_ENV: &str = "NOMAYEAH_DATA_DIR";

static BATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Retention limits enforced by [`UndoJournal::garbage_collect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndoRetentionPolicy {
    pub max_batches: usize,
    pub max_total_bytes: u64,
}

impl Default for UndoRetentionPolicy {
    fn default() -> Self {
        Self {
            max_batches: DEFAULT_MAX_UNDO_BATCHES,
            max_total_bytes: DEFAULT_MAX_UNDO_BYTES,
        }
    }
}

/// Resolves the default undo journal directory (`%LOCALAPPDATA%\nayuengin\NomaYeah\undo`,
/// overridable via `NOMAYEAH_DATA_DIR`, design doc §8 #7).
#[must_use]
pub fn default_undo_dir() -> PathBuf {
    default_local_data_dir().join("undo")
}

/// Resolves the default managed backup directory (`%LOCALAPPDATA%\nayuengin\NomaYeah\backups`,
/// overridable via `NOMAYEAH_DATA_DIR`).
#[must_use]
pub fn default_backup_dir() -> PathBuf {
    default_local_data_dir().join("backups")
}

/// Resolves the default roaming config/preset directory (`%APPDATA%\nayuengin\NomaYeah`,
/// overridable via `NOMAYEAH_DATA_DIR`, design doc §8 #7).
#[must_use]
pub fn default_roaming_data_dir() -> PathBuf {
    resolve_data_dir_from(
        std::env::var_os(DATA_DIR_ENV),
        std::env::var_os("APPDATA"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
        ".config",
    )
}

/// Resolves the default local data directory (`%LOCALAPPDATA%\nayuengin\NomaYeah`,
/// overridable via `NOMAYEAH_DATA_DIR`, design doc §8 #7).
#[must_use]
pub fn default_local_data_dir() -> PathBuf {
    resolve_data_dir_from(
        std::env::var_os(DATA_DIR_ENV),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
        ".local/share",
    )
}

pub(crate) fn resolve_data_dir_from(
    override_dir: Option<OsString>,
    windows_env_dir: Option<OsString>,
    xdg_dir: Option<OsString>,
    home_dir: Option<OsString>,
    home_subdir: &str,
) -> PathBuf {
    if let Some(custom) = override_dir.filter(|v| !v.is_empty()) {
        return PathBuf::from(custom);
    }
    if let Some(base) = windows_env_dir.filter(|v| !v.is_empty()) {
        return PathBuf::from(base).join("nayuengin").join("NomaYeah");
    }
    if let Some(xdg) = xdg_dir.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("nayuengin").join("NomaYeah");
    }
    if let Some(home) = home_dir.filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(home_subdir)
            .join("nayuengin")
            .join("NomaYeah");
    }
    std::env::temp_dir().join("nayuengin").join("NomaYeah")
}

/// Slot reference describing the exact pre-edit chunk layout of a WAV file so
/// undo can reconstruct the file byte-for-byte without storing PCM `data` chunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WavChunkSlotRef {
    /// Non-managed chunk (`fmt `, `data`, `bext`, `iXML`, `LIST/adtl`, etc.) kept in place.
    Preserved { id: [u8; 4], preserved_index: usize },
    /// Managed tag/C2PA chunk (`id3 `, `ID3 `, `LIST/INFO`, `C2PA`) backed by `blobs/<sha256>`.
    RestoredBlob { id: [u8; 4], blob_sha256: String },
}

/// Byte-exact WAV chunk blueprint stored inside an [`UndoEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WavUndoChunks {
    pub original_slots: Vec<WavChunkSlotRef>,
}

/// One file's pre-edit restoration record inside an [`UndoBatchRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoEntry {
    pub format: AudioFormat,
    pub before_path: PathBuf,
    pub after_path: PathBuf,
    pub after_revision: FileRevision,
    pub metadata_modified: bool,
    /// Pre-edit metadata (pictures omit `raw_bytes` and reference `blobs/<sha256>`).
    #[serde(default)]
    pub before_metadata: Option<TrackMetadata>,
    #[serde(default)]
    pub restore_write_options: Option<MetadataWriteOptions>,
    /// Byte-exact WAV tag/C2PA chunk layout when `format == AudioFormat::Wav`.
    #[serde(default)]
    pub wav_raw_chunks: Option<WavUndoChunks>,
    #[serde(default)]
    pub undone: bool,
}

/// Persisted batch record saved under `<undo_root>/<batch_id>/record.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoBatchRecord {
    pub schema_version: u32,
    pub batch_id: String,
    pub created_at_unix_ms: u64,
    pub summary: String,
    pub undone: bool,
    #[serde(default)]
    pub undone_at_unix_ms: Option<u64>,
    pub entries: Vec<UndoEntry>,
}

/// Compact history listing row returned by [`UndoJournal::list_batches`] (design doc §5.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UndoBatchSummary {
    pub batch_id: String,
    pub created_at_unix_ms: u64,
    pub summary: String,
    pub file_count: usize,
    pub undoable: bool,
    pub undone: bool,
}

/// Pre-edit snapshot captured right before mutating a file, ready to be turned into
/// an [`UndoEntry`] once the commit succeeds.
#[derive(Debug, Clone)]
pub(crate) struct PreEditUndoCapture {
    pub format: AudioFormat,
    pub before_path: PathBuf,
    pub before_metadata: TrackMetadata,
    pub restore_write_options: MetadataWriteOptions,
    pub wav_raw_chunks: Option<WavUndoChunks>,
}

impl PreEditUndoCapture {
    pub(crate) fn into_entry(
        self,
        after_path: PathBuf,
        after_revision: FileRevision,
        metadata_modified: bool,
    ) -> UndoEntry {
        UndoEntry {
            format: self.format,
            before_path: self.before_path,
            after_path,
            after_revision,
            metadata_modified,
            before_metadata: metadata_modified.then_some(self.before_metadata),
            restore_write_options: metadata_modified.then_some(self.restore_write_options),
            wav_raw_chunks: metadata_modified.then_some(self.wav_raw_chunks).flatten(),
            undone: false,
        }
    }
}

/// Dry-run plan entry returned by [`UndoJournal::plan_undo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UndoPlanItem {
    pub current_path: PathBuf,
    pub restore_path: PathBuf,
    pub will_restore_metadata: bool,
    pub will_rename: bool,
    pub diff: Option<FileDiff>,
    pub error: Option<BatchItemError>,
}

/// Dry-run preview of restoring an entire batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UndoPlan {
    pub batch_id: String,
    pub summary: String,
    pub items: Vec<UndoPlanItem>,
    pub restorable_count: usize,
    pub blocked_count: usize,
}

/// Execution report returned by [`UndoJournal::undo_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UndoExecutionResult {
    pub batch_id: String,
    pub restored_count: usize,
    pub failed_count: usize,
    pub errors: Vec<BatchItemError>,
    pub fully_undone: bool,
}

/// Report returned by [`UndoJournal::garbage_collect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GcReport {
    pub removed_batches: usize,
    pub removed_blobs: usize,
    pub remaining_batches: usize,
    pub remaining_bytes: u64,
}

/// Disk-backed undo journal storing batch records and deduplicated SHA-256 blobs.
#[derive(Debug, Clone)]
pub struct UndoJournal {
    root: PathBuf,
    policy: UndoRetentionPolicy,
}

impl UndoJournal {
    /// Opens (creating directories if absent) a journal at `root` with default retention
    /// limits (20 batches / 500 MiB).
    pub fn open(root: PathBuf) -> AppResult<Self> {
        Self::open_with_policy(root, UndoRetentionPolicy::default())
    }

    /// Opens a journal with custom retention limits (primarily useful for tests).
    pub fn open_with_policy(root: PathBuf, policy: UndoRetentionPolicy) -> AppResult<Self> {
        let blobs = root.join("blobs");
        fs::create_dir_all(&blobs).map_err(|source| AppError::Filesystem {
            stage: "prepare",
            path: blobs.clone(),
            source,
        })?;
        validate_directory_chain(&root)?;
        validate_directory_chain(&blobs)?;
        Ok(Self { root, policy })
    }

    /// Opens the default per-user journal (`%LOCALAPPDATA%\nayuengin\NomaYeah\undo`,
    /// overridable via `NOMAYEAH_DATA_DIR`).
    pub fn open_default() -> AppResult<Self> {
        Self::open(default_undo_dir())
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    /// Stores `bytes` under `blobs/<sha256>` (deduplicated) and returns the lowercase hex digest.
    pub fn store_blob(&self, bytes: &[u8]) -> AppResult<String> {
        let digest = sha256_hex(bytes);
        let path = self.blob_path(&digest)?;
        if path_item_exists(&path)? {
            return Ok(digest);
        }
        match write_noclobber(&path, |file| {
            file.write_all(bytes)?;
            Ok(())
        }) {
            Ok(()) | Err(AppError::OutputConflict(_)) => Ok(digest),
            Err(err) => Err(err),
        }
    }

    /// Loads and integrity-checks a blob by its 64-char hex SHA-256 digest.
    pub fn load_blob(&self, sha256: &str) -> AppResult<Vec<u8>> {
        let path = self.blob_path(sha256)?;
        let mut file = File::open(&path).map_err(|source| AppError::Filesystem {
            stage: "read",
            path: path.clone(),
            source,
        })?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| AppError::Filesystem {
                stage: "read",
                path: path.clone(),
                source,
            })?;
        let actual = sha256_hex(&bytes);
        if actual != sha256 {
            return Err(AppError::VerificationFailed {
                path,
                detail: format!(
                    "undo blob integrity check failed (expected {sha256}, got {actual})"
                ),
            });
        }
        Ok(bytes)
    }

    /// Captures all data needed to restore a file before a metadata edit runs.
    pub(crate) fn capture_pre_edit(
        &self,
        snapshot: &FileMetadataSnapshot,
        applied_options: &MetadataWriteOptions,
    ) -> AppResult<PreEditUndoCapture> {
        // Store every pre-edit picture payload into content-addressed `blobs/<sha256>`.
        for pic in &snapshot.metadata.pictures {
            if let Some(raw) = pic.raw_bytes.as_deref() {
                let stored = self.store_blob(raw)?;
                debug_assert_eq!(stored, pic.sha256);
            }
        }

        let wav_raw_chunks = if snapshot.format == AudioFormat::Wav {
            let riff =
                RiffFile::read(&snapshot.path).map_err(|e| e.at_path("read", &snapshot.path))?;
            Some(self.capture_wav_chunks(&riff)?)
        } else {
            None
        };

        let restore_write_options = build_restore_write_options(snapshot, applied_options);

        Ok(PreEditUndoCapture {
            format: snapshot.format,
            before_path: snapshot.path.clone(),
            before_metadata: snapshot.metadata.without_picture_bytes(),
            restore_write_options,
            wav_raw_chunks,
        })
    }

    fn capture_wav_chunks(&self, riff: &RiffFile) -> AppResult<WavUndoChunks> {
        let mut original_slots = Vec::with_capacity(riff.chunks.len());
        let mut preserved_index = 0_usize;
        for chunk in &riff.chunks {
            if is_managed_wav_chunk(chunk) {
                let blob_sha256 = self.store_blob(&chunk.payload)?;
                original_slots.push(WavChunkSlotRef::RestoredBlob {
                    id: chunk.id,
                    blob_sha256,
                });
            } else {
                original_slots.push(WavChunkSlotRef::Preserved {
                    id: chunk.id,
                    preserved_index,
                });
                preserved_index += 1;
            }
        }
        Ok(WavUndoChunks { original_slots })
    }

    /// Persists a completed batch to `<undo_root>/<batch_id>/record.json` and runs GC.
    pub fn record_batch(
        &self,
        summary: impl Into<String>,
        entries: Vec<UndoEntry>,
    ) -> AppResult<UndoBatchRecord> {
        let created_at_unix_ms = now_unix_ms();
        let batch_id = generate_batch_id(created_at_unix_ms);
        let record = UndoBatchRecord {
            schema_version: UNDO_SCHEMA_VERSION,
            batch_id: batch_id.clone(),
            created_at_unix_ms,
            summary: summary.into(),
            undone: false,
            undone_at_unix_ms: None,
            entries,
        };

        let batch_dir = self.batch_dir(&batch_id)?;
        fs::create_dir_all(&batch_dir).map_err(|source| AppError::Filesystem {
            stage: "prepare",
            path: batch_dir.clone(),
            source,
        })?;
        self.save_record(&record)?;
        let _ = self.garbage_collect()?;
        Ok(record)
    }

    /// Loads one batch record by `batch_id`.
    pub fn load_batch(&self, batch_id: &str) -> AppResult<UndoBatchRecord> {
        let record_path = self.batch_record_path(batch_id)?;
        let raw = fs::read(&record_path).map_err(|source| AppError::Filesystem {
            stage: "read",
            path: record_path.clone(),
            source,
        })?;
        serde_json::from_slice(&raw).map_err(|e| {
            AppError::Metadata(format!("invalid undo batch record `{batch_id}`: {e}"))
                .at_path("read", &record_path)
        })
    }

    /// Lists retained batches newest-first (up to `limit`).
    pub fn list_batches(&self, limit: usize) -> AppResult<Vec<UndoBatchSummary>> {
        let mut records = self.load_all_records()?;
        sort_records_newest_first(&mut records);
        Ok(records
            .into_iter()
            .take(limit)
            .map(|r| {
                let undoable = !r.undone && r.entries.iter().any(|e| !e.undone);
                UndoBatchSummary {
                    batch_id: r.batch_id,
                    created_at_unix_ms: r.created_at_unix_ms,
                    summary: r.summary,
                    file_count: r.entries.len(),
                    undoable,
                    undone: r.undone,
                }
            })
            .collect())
    }

    /// Enforces [`UndoRetentionPolicy`] by evicting oldest batches beyond `max_batches`
    /// or `max_total_bytes` (always retaining the newest batch if `max_batches >= 1`)
    /// and pruning unreferenced blobs.
    pub fn garbage_collect(&self) -> AppResult<GcReport> {
        let mut records = self.load_all_records()?;
        sort_records_newest_first(&mut records);

        let mut removed_batches = 0_usize;
        while records.len() > self.policy.max_batches {
            if let Some(oldest) = records.pop() {
                self.delete_batch_dir(&oldest.batch_id)?;
                removed_batches += 1;
            }
        }

        let mut removed_blobs = self.prune_orphan_blobs(&records)?;
        let mut total_bytes = self.compute_total_bytes(&records);

        while total_bytes > self.policy.max_total_bytes && records.len() > 1 {
            if let Some(oldest) = records.pop() {
                self.delete_batch_dir(&oldest.batch_id)?;
                removed_batches += 1;
                removed_blobs += self.prune_orphan_blobs(&records)?;
                total_bytes = self.compute_total_bytes(&records);
            }
        }

        Ok(GcReport {
            removed_batches,
            removed_blobs,
            remaining_batches: records.len(),
            remaining_bytes: total_bytes,
        })
    }

    /// Computes a non-destructive dry-run preview for undoing `batch_id`.
    pub fn plan_undo(&self, batch_id: &str) -> AppResult<UndoPlan> {
        let record = self.load_batch(batch_id)?;
        if record.undone {
            return Err(AppError::Metadata(format!(
                "batch `{batch_id}` has already been undone"
            )));
        }

        // Collect all active source keys in this undo batch so chains/swaps are recognized.
        let moving_sources: HashSet<String> = record
            .entries
            .iter()
            .filter(|e| !e.undone && e.before_path != e.after_path)
            .map(|e| windows_path_key(&e.after_path))
            .collect();

        let mut items = Vec::new();
        let mut restorable_count = 0_usize;
        let mut blocked_count = 0_usize;

        for entry in record.entries.iter().rev() {
            if entry.undone {
                continue;
            }
            let will_rename = entry.before_path != entry.after_path;
            let mut item_err: Option<BatchItemError> = None;
            let mut diff: Option<FileDiff> = None;

            if let Err(err) = validate_editable_target(&entry.after_path) {
                item_err = Some(BatchItemError::from(&err));
            } else {
                match FileRevision::from_path(&entry.after_path) {
                    Ok(actual_rev) if actual_rev != entry.after_revision => {
                        let stale = AppError::StaleFile {
                            path: entry.after_path.clone(),
                            detail: "file was modified externally after this batch; refusing undo overwrite".into(),
                        };
                        item_err = Some(BatchItemError::from(&stale));
                    }
                    Err(err) => {
                        item_err = Some(BatchItemError::from(&err));
                    }
                    Ok(_) => {
                        if will_rename {
                            if let Err(err) = check_undo_rename_dest(entry, &moving_sources) {
                                item_err = Some(BatchItemError::from(&err));
                            }
                        }
                        if item_err.is_none() && entry.metadata_modified {
                            match read_metadata(&entry.after_path) {
                                Ok(current_snap) => {
                                    if let Some(before_meta) = &entry.before_metadata {
                                        diff = Some(FileDiff::compute(
                                            entry.after_path.clone(),
                                            &current_snap.metadata,
                                            before_meta,
                                            Vec::new(),
                                            Vec::new(),
                                        ));
                                    }
                                }
                                Err(err) => item_err = Some(BatchItemError::from(&err)),
                            }
                        }
                    }
                }
            }

            if item_err.is_some() {
                blocked_count += 1;
            } else {
                restorable_count += 1;
            }

            items.push(UndoPlanItem {
                current_path: entry.after_path.clone(),
                restore_path: entry.before_path.clone(),
                will_restore_metadata: entry.metadata_modified,
                will_rename,
                diff,
                error: item_err,
            });
        }

        Ok(UndoPlan {
            batch_id: record.batch_id,
            summary: record.summary,
            items,
            restorable_count,
            blocked_count,
        })
    }

    /// Executes rollback for `batch_id` in reverse order, refusing to overwrite any file
    /// whose on-disk [`FileRevision`] changed since the batch completed.
    pub fn undo_batch(
        &self,
        batch_id: &str,
        on_error: OnErrorPolicy,
    ) -> AppResult<UndoExecutionResult> {
        let mut record = self.load_batch(batch_id)?;
        if record.undone {
            return Err(AppError::Metadata(format!(
                "batch `{batch_id}` has already been undone"
            )));
        }

        let mut restored_count = 0_usize;
        let mut failed_count = 0_usize;
        let mut errors = Vec::new();

        // Active indices to undo in reverse order.
        let pending_indices: Vec<usize> = (0..record.entries.len())
            .rev()
            .filter(|&i| !record.entries[i].undone)
            .collect();

        // Track remaining active sources (updated as entries move) to detect real
        // external collisions vs intra-batch chains/swaps.
        let mut remaining_sources: HashSet<String> = pending_indices
            .iter()
            .filter(|&&i| record.entries[i].before_path != record.entries[i].after_path)
            .map(|&i| windows_path_key(&record.entries[i].after_path))
            .collect();

        // Phase A: Check whether any pending renames form a cycle/swap (destination is
        // currently occupied by another pending entry). If so, stage colliding sources
        // to sibling temp paths first after restoring their metadata.
        let mut staged_renames: Vec<(usize, PathBuf, PathBuf)> = Vec::new();

        for &idx in &pending_indices {
            let entry = &record.entries[idx];
            let res =
                self.restore_single_entry(entry, &remaining_sources, &mut staged_renames, idx);
            match res {
                Ok(SingleRestoreOutcome::Completed) => {
                    remaining_sources.remove(&windows_path_key(&record.entries[idx].after_path));
                    record.entries[idx].undone = true;
                    restored_count += 1;
                }
                Ok(SingleRestoreOutcome::StagedForSwap) => {
                    remaining_sources.remove(&windows_path_key(&record.entries[idx].after_path));
                }
                Err(err) => {
                    failed_count += 1;
                    errors.push(BatchItemError::from(&err));
                    if on_error == OnErrorPolicy::Stop {
                        break;
                    }
                }
            }
        }

        // Phase B: Finalize any staged swap/chain renames.
        for (idx, temp_path, final_before_path) in staged_renames {
            match execute_safe_rename(&temp_path, &final_before_path) {
                Ok(()) => {
                    record.entries[idx].undone = true;
                    restored_count += 1;
                }
                Err(err) => {
                    // Best-effort restore staged temp back to `after_path`.
                    let _ = execute_safe_rename(&temp_path, &record.entries[idx].after_path);
                    failed_count += 1;
                    errors.push(BatchItemError::from(&err));
                }
            }
        }

        let fully_undone = record.entries.iter().all(|e| e.undone);
        if fully_undone {
            record.undone = true;
            record.undone_at_unix_ms = Some(now_unix_ms());
        }
        self.save_record(&record)?;

        Ok(UndoExecutionResult {
            batch_id: record.batch_id,
            restored_count,
            failed_count,
            errors,
            fully_undone,
        })
    }

    fn restore_single_entry(
        &self,
        entry: &UndoEntry,
        remaining_sources: &HashSet<String>,
        staged_renames: &mut Vec<(usize, PathBuf, PathBuf)>,
        entry_idx: usize,
    ) -> AppResult<SingleRestoreOutcome> {
        validate_editable_target(&entry.after_path)?;
        let current_rev = FileRevision::from_path(&entry.after_path)?;
        if current_rev != entry.after_revision {
            return Err(AppError::StaleFile {
                path: entry.after_path.clone(),
                detail: "file was modified externally after this batch; refusing undo overwrite"
                    .into(),
            });
        }

        let will_rename = entry.before_path != entry.after_path;
        let mut needs_swap_staging = false;
        if will_rename {
            needs_swap_staging = check_undo_rename_dest(entry, remaining_sources)?;
        }

        // Step 1: Restore metadata at `after_path` first (verified atomically).
        if entry.metadata_modified {
            if entry.format == AudioFormat::Wav {
                if let Some(wav_chunks) = &entry.wav_raw_chunks {
                    let restored = self.rebuild_wav_chunks(&entry.after_path, wav_chunks)?;
                    write_wav_chunks_atomic_verified(
                        &entry.after_path,
                        &entry.after_revision,
                        &restored,
                    )?;
                } else if let Some(meta) = &entry.before_metadata {
                    let hydrated = self.hydrate_metadata(meta)?;
                    let opts = entry
                        .restore_write_options
                        .clone()
                        .unwrap_or_else(undo_fallback_options);
                    let _ = write_metadata_atomic_verified(
                        &entry.after_path,
                        entry.format,
                        &entry.after_revision,
                        &hydrated,
                        &opts,
                    )?;
                }
            } else if let Some(meta) = &entry.before_metadata {
                let hydrated = self.hydrate_metadata(meta)?;
                let opts = entry
                    .restore_write_options
                    .clone()
                    .unwrap_or_else(undo_fallback_options);
                let _ = write_metadata_atomic_verified(
                    &entry.after_path,
                    entry.format,
                    &entry.after_revision,
                    &hydrated,
                    &opts,
                )?;
            }
        }

        // Step 2: Rename back to `before_path` if renamed.
        if will_rename {
            if needs_swap_staging {
                let parent = entry
                    .after_path
                    .parent()
                    .ok_or_else(|| AppError::InvalidPath {
                        path: entry.after_path.clone(),
                        detail: "path has no parent directory".into(),
                    })?;
                let temp = unique_rename_staging_path(parent);
                execute_safe_rename(&entry.after_path, &temp)?;
                staged_renames.push((entry_idx, temp, entry.before_path.clone()));
                return Ok(SingleRestoreOutcome::StagedForSwap);
            }
            execute_safe_rename(&entry.after_path, &entry.before_path)?;
        }

        Ok(SingleRestoreOutcome::Completed)
    }

    fn rebuild_wav_chunks(
        &self,
        current_path: &Path,
        spec: &WavUndoChunks,
    ) -> AppResult<Vec<Chunk>> {
        let current_riff =
            RiffFile::read(current_path).map_err(|e| e.at_path("read", current_path))?;
        let preserved: Vec<Chunk> = current_riff
            .chunks
            .into_iter()
            .filter(|c| !is_managed_wav_chunk(c))
            .collect();

        let mut restored = Vec::with_capacity(spec.original_slots.len());
        for slot in &spec.original_slots {
            match slot {
                WavChunkSlotRef::Preserved {
                    id,
                    preserved_index,
                } => {
                    let chunk = preserved.get(*preserved_index).ok_or_else(|| {
                        AppError::VerificationFailed {
                            path: current_path.to_path_buf(),
                            detail: format!(
                                "WAV undo chunk slot #{preserved_index} missing on disk"
                            ),
                        }
                    })?;
                    if &chunk.id != id {
                        return Err(AppError::VerificationFailed {
                            path: current_path.to_path_buf(),
                            detail: format!(
                                "WAV undo preserved chunk FourCC mismatch at slot #{preserved_index}"
                            ),
                        });
                    }
                    restored.push(chunk.clone());
                }
                WavChunkSlotRef::RestoredBlob { id, blob_sha256 } => {
                    let payload = self.load_blob(blob_sha256)?;
                    restored.push(Chunk { id: *id, payload });
                }
            }
        }
        Ok(restored)
    }

    fn hydrate_metadata(&self, dehydrated: &TrackMetadata) -> AppResult<TrackMetadata> {
        let mut hydrated = dehydrated.clone();
        for pic in &mut hydrated.pictures {
            if pic.raw_bytes.is_none() {
                let bytes = self.load_blob(&pic.sha256)?;
                pic.raw_bytes = Some(bytes);
            }
        }
        Ok(hydrated)
    }

    fn save_record(&self, record: &UndoBatchRecord) -> AppResult<()> {
        let record_path = self.batch_record_path(&record.batch_id)?;
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|e| AppError::Metadata(format!("failed to serialize undo record: {e}")))?;
        write_file_atomic(&record_path, &bytes)
    }

    fn load_all_records(&self) -> AppResult<Vec<UndoBatchRecord>> {
        let mut records = Vec::new();
        let entries = fs::read_dir(&self.root).map_err(|source| AppError::Filesystem {
            stage: "read",
            path: self.root.clone(),
            source,
        })?;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name == "blobs" || name.starts_with('.') {
                continue;
            }
            let record_path = entry.path().join("record.json");
            if !record_path.is_file() {
                continue;
            }
            if let Ok(raw) = fs::read(&record_path) {
                if let Ok(record) = serde_json::from_slice::<UndoBatchRecord>(&raw) {
                    records.push(record);
                }
            }
        }
        Ok(records)
    }

    fn delete_batch_dir(&self, batch_id: &str) -> AppResult<()> {
        let dir = self.batch_dir(batch_id)?;
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|source| AppError::Filesystem {
                stage: "cleanup",
                path: dir,
                source,
            })?;
        }
        Ok(())
    }

    fn prune_orphan_blobs(&self, active_records: &[UndoBatchRecord]) -> AppResult<usize> {
        let referenced = collect_referenced_blobs(active_records);
        let blobs_dir = self.blobs_dir();
        if !blobs_dir.exists() {
            return Ok(0);
        }
        let mut removed = 0_usize;
        let entries = fs::read_dir(&blobs_dir).map_err(|source| AppError::Filesystem {
            stage: "cleanup",
            path: blobs_dir.clone(),
            source,
        })?;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if !referenced.contains(name) && entry.path().is_file() {
                let _ = fs::remove_file(entry.path());
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn compute_total_bytes(&self, active_records: &[UndoBatchRecord]) -> u64 {
        let mut total = 0_u64;
        for record in active_records {
            if let Ok(p) = self.batch_record_path(&record.batch_id) {
                if let Ok(meta) = fs::metadata(&p) {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        let referenced = collect_referenced_blobs(active_records);
        for sha in referenced {
            if let Ok(p) = self.blob_path(&sha) {
                if let Ok(meta) = fs::metadata(&p) {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        total
    }

    fn blob_path(&self, sha256: &str) -> AppResult<PathBuf> {
        if !is_valid_sha256_hex(sha256) {
            return Err(AppError::InvalidPath {
                path: self.blobs_dir().join(sha256),
                detail: format!("invalid blob SHA-256 digest `{sha256}`"),
            });
        }
        Ok(self.blobs_dir().join(sha256))
    }

    fn batch_dir(&self, batch_id: &str) -> AppResult<PathBuf> {
        if !is_valid_batch_id(batch_id) {
            return Err(AppError::InvalidPath {
                path: self.root.join(batch_id),
                detail: format!("invalid undo batch_id `{batch_id}`"),
            });
        }
        Ok(self.root.join(batch_id))
    }

    fn batch_record_path(&self, batch_id: &str) -> AppResult<PathBuf> {
        Ok(self.batch_dir(batch_id)?.join("record.json"))
    }
}

enum SingleRestoreOutcome {
    Completed,
    StagedForSwap,
}

/// Validates that `entry.before_path` is a safe destination to rename `entry.after_path` back to.
/// Returns `Ok(true)` when `before_path` is currently occupied by another pending entry in the
/// same undo batch (requiring swap staging), `Ok(false)` when direct/case-only rename can proceed.
fn check_undo_rename_dest(
    entry: &UndoEntry,
    remaining_sources: &HashSet<String>,
) -> AppResult<bool> {
    let ext = entry.format.extension();
    validate_rename_destination(&entry.before_path, ext)?;
    let from_key = windows_path_key(&entry.after_path);
    let to_key = windows_path_key(&entry.before_path);
    if from_key == to_key {
        // Case-only rename back to original casing.
        return Ok(false);
    }
    if path_item_exists(&entry.before_path)? {
        if remaining_sources.contains(&to_key) {
            return Ok(true);
        }
        return Err(AppError::RenameConflict {
            path: entry.before_path.clone(),
            detail: "cannot undo rename: original path is now occupied by another file".into(),
        });
    }
    Ok(false)
}

fn collect_referenced_blobs(records: &[UndoBatchRecord]) -> HashSet<String> {
    let mut set = HashSet::new();
    for record in records {
        for entry in &record.entries {
            if let Some(meta) = &entry.before_metadata {
                for pic in &meta.pictures {
                    set.insert(pic.sha256.clone());
                }
            }
            if let Some(wav) = &entry.wav_raw_chunks {
                for slot in &wav.original_slots {
                    if let WavChunkSlotRef::RestoredBlob { blob_sha256, .. } = slot {
                        set.insert(blob_sha256.clone());
                    }
                }
            }
        }
    }
    set
}

fn build_restore_write_options(
    snapshot: &FileMetadataSnapshot,
    applied_options: &MetadataWriteOptions,
) -> MetadataWriteOptions {
    let id3v2_version = if snapshot
        .diagnostics
        .tag_containers
        .iter()
        .any(|c| c.contains("ID3v2.3"))
    {
        Id3v2VersionPolicy::V23Utf16
    } else if snapshot
        .diagnostics
        .tag_containers
        .iter()
        .any(|c| c.contains("ID3v2.4"))
    {
        Id3v2VersionPolicy::V24Utf8
    } else {
        Id3v2VersionPolicy::Preserve
    };

    let id3v1_policy = if snapshot.format == AudioFormat::Mp3
        && applied_options.id3v1_policy == Id3v1Policy::Strip
        && snapshot
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c == "ID3v1")
    {
        Id3v1Policy::Sync
    } else {
        Id3v1Policy::KeepUntouched
    };

    MetadataWriteOptions {
        wav_tag_policy: applied_options.wav_tag_policy,
        id3v2_version,
        id3v1_policy,
        // Never strip original C2PA when rolling back a user's edit!
        strip_c2pa: false,
        strip_flac_id3v2: false,
        flac_padding_bytes: applied_options.flac_padding_bytes,
    }
}

fn undo_fallback_options() -> MetadataWriteOptions {
    MetadataWriteOptions {
        strip_c2pa: false,
        ..MetadataWriteOptions::default()
    }
}

fn sort_records_newest_first(records: &mut [UndoBatchRecord]) {
    records.sort_by(|a, b| {
        b.created_at_unix_ms
            .cmp(&a.created_at_unix_ms)
            .then_with(|| b.batch_id.cmp(&a.batch_id))
    });
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn generate_batch_id(unix_ms: u64) -> String {
    let seq = BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("bat_{unix_ms:013}_{pid:05}_{seq:04}")
}

pub(crate) fn unique_rename_staging_path(parent: &Path) -> PathBuf {
    loop {
        let seq = BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let candidate = parent.join(format!(".nomayeah-rename-{pid}-{seq}.tmp"));
        if matches!(path_item_exists(&candidate), Ok(false)) {
            return candidate;
        }
    }
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_batch_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s != "blobs"
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Optional extra helper exposed for PR 4/5 tests verifying batch record diagnostics.
#[must_use]
pub fn batch_blob_references(record: &UndoBatchRecord) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for entry in &record.entries {
        if let Some(meta) = &entry.before_metadata {
            for pic in &meta.pictures {
                *counts.entry(pic.sha256.clone()).or_insert(0) += 1;
            }
        }
        if let Some(wav) = &entry.wav_raw_chunks {
            for slot in &wav.original_slots {
                if let WavChunkSlotRef::RestoredBlob { blob_sha256, .. } = slot {
                    *counts.entry(blob_sha256.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_resolution_prefers_nomayeah_env_then_windows_appdata() {
        let overridden = resolve_data_dir_from(
            Some(OsString::from(r"D:\Portable\NomaYeahData")),
            Some(OsString::from(r"C:\Users\u\AppData\Local")),
            None,
            None,
            ".local/share",
        );
        assert_eq!(overridden, PathBuf::from(r"D:\Portable\NomaYeahData"));

        let windows_default = resolve_data_dir_from(
            None,
            Some(OsString::from(r"C:\Users\u\AppData\Local")),
            None,
            None,
            ".local/share",
        );
        assert_eq!(
            windows_default,
            PathBuf::from(r"C:\Users\u\AppData\Local")
                .join("nayuengin")
                .join("NomaYeah")
        );

        let roaming_default = resolve_data_dir_from(
            Some(OsString::new()),
            Some(OsString::from(r"C:\Users\u\AppData\Roaming")),
            None,
            None,
            ".config",
        );
        assert_eq!(
            roaming_default,
            PathBuf::from(r"C:\Users\u\AppData\Roaming")
                .join("nayuengin")
                .join("NomaYeah")
        );
    }

    #[test]
    fn blob_store_deduplicates_verifies_integrity_and_blocks_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = UndoJournal::open(dir.path().join("undo")).unwrap();

        let data = b"identical-artwork-payload-bytes";
        let sha1 = journal.store_blob(data).unwrap();
        let sha2 = journal.store_blob(data).unwrap();
        assert_eq!(sha1, sha2);
        assert_eq!(fs::read_dir(journal.blobs_dir()).unwrap().count(), 1);
        assert_eq!(journal.load_blob(&sha1).unwrap(), data);

        assert_eq!(
            journal.load_blob("../record.json").unwrap_err().code(),
            "invalid_path"
        );
        assert_eq!(
            journal.load_batch("..\\outside").unwrap_err().code(),
            "invalid_path"
        );
        assert_eq!(
            journal.load_batch("blobs").unwrap_err().code(),
            "invalid_path"
        );

        fs::write(journal.blobs_dir().join(&sha1), b"corrupted").unwrap();
        assert_eq!(
            journal.load_blob(&sha1).unwrap_err().code(),
            "verification_failed"
        );
    }

    #[test]
    fn garbage_collect_enforces_max_batches_max_bytes_and_preserves_shared_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let journal = UndoJournal::open_with_policy(
            dir.path().join("undo"),
            UndoRetentionPolicy {
                max_batches: 2,
                max_total_bytes: 10 * 1024 * 1024,
            },
        )
        .unwrap();

        let shared_blob = journal.store_blob(&vec![0xAA; 1024]).unwrap();
        let unique_old_blob = journal.store_blob(&vec![0xBB; 2048]).unwrap();

        let make_entry = |blob: &str| UndoEntry {
            format: AudioFormat::Wav,
            before_path: PathBuf::from(r"C:\a.wav"),
            after_path: PathBuf::from(r"C:\a.wav"),
            after_revision: FileRevision::from_bytes(b"x", 0),
            metadata_modified: true,
            before_metadata: None,
            restore_write_options: None,
            wav_raw_chunks: Some(WavUndoChunks {
                original_slots: vec![
                    WavChunkSlotRef::RestoredBlob {
                        id: *b"id3 ",
                        blob_sha256: shared_blob.clone(),
                    },
                    WavChunkSlotRef::RestoredBlob {
                        id: *b"LIST",
                        blob_sha256: blob.to_owned(),
                    },
                ],
            }),
            undone: false,
        };

        let b1 = journal
            .record_batch("batch 1", vec![make_entry(&unique_old_blob)])
            .unwrap();
        let unique_new_blob = journal.store_blob(&vec![0xCC; 1024]).unwrap();
        let b2 = journal
            .record_batch("batch 2", vec![make_entry(&unique_new_blob)])
            .unwrap();
        let b3 = journal
            .record_batch("batch 3", vec![make_entry(&unique_new_blob)])
            .unwrap();

        let listed = journal.list_batches(10).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].batch_id, b3.batch_id);
        assert_eq!(listed[1].batch_id, b2.batch_id);
        assert!(journal.load_batch(&b1.batch_id).is_err());

        assert!(!journal.blobs_dir().join(&unique_old_blob).exists());
        assert!(journal.blobs_dir().join(&shared_blob).exists());
        assert!(journal.blobs_dir().join(&unique_new_blob).exists());

        let tight = UndoJournal::open_with_policy(
            dir.path().join("undo"),
            UndoRetentionPolicy {
                max_batches: 10,
                max_total_bytes: 2500,
            },
        )
        .unwrap();
        let report = tight.garbage_collect().unwrap();
        assert_eq!(report.removed_batches, 1);
        assert_eq!(report.remaining_batches, 1);
        let remaining = tight.list_batches(10).unwrap();
        assert_eq!(remaining[0].batch_id, b3.batch_id);
    }
}
