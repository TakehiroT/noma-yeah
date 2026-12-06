//! Canonical metadata model, artwork optimizer, multi-format tag codecs
//! (WAV, MP3, OGG Vorbis, and FLAC), format template engine, batch actions,
//! atomic direct-edit engine, and persistent undo journal.

pub mod actions;
pub mod artwork;
pub mod codec;
pub mod edit;
pub mod journal;
pub mod model;
pub mod template;

pub use actions::{
    convert_case, diff_to_tag_patch, evaluate_actions, normalize_width, sanitize_filename_stem,
    ActionItemResult, ActionOptionOverrides, ActionPipelineOutput, ActionSkipNotice, CaseMode,
    FieldScope, SanitizedFilename, TagAction, TagField, WidthMode,
};
pub use artwork::{
    apply_picture_patch, decode_rgba_thumbnail, encode_rgba_to_png, inspect_artwork_bytes,
    inspect_image_c2pa, load_image_input, make_thumbnail_jpeg, optimize_artwork,
    picture_slot_from_embedded, prepare_picture_slot, strip_image_c2pa, ArtworkInfo,
    OptimizedArtwork, PicturePatchOutcome, MAX_ARTWORK_BYTES, MAX_ARTWORK_DIMENSION,
    MAX_ARTWORK_PIXELS, MAX_THUMBNAIL_PX,
};
pub use codec::{read_metadata, write_metadata, AudioTagCodec, WriteMetadataOutcome};
pub use edit::{
    apply_batch_edit, apply_rename_plan, extract_artwork, plan_action_edit, plan_batch_edit,
    plan_draft_edit, plan_rename_from_snapshots, plan_rename_from_tags, AppliedFileResult,
    BatchEditOptions, BatchEditPlan, BatchExecutionResult, BatchItemError, DraftEditTarget,
    EditTarget, ExtractArtworkOptions, ExtractArtworkResult, ExtractedArtworkItem,
    FullBackupPolicy, OnErrorPolicy, PlannedFileEdit, PlannedRenameItem, RenameConflictPolicy,
    RenamePlan, SkippedArtworkItem, MAX_BATCH_FILES,
};
pub use journal::{
    batch_blob_references, default_backup_dir, default_local_data_dir, default_roaming_data_dir,
    default_undo_dir, GcReport, UndoBatchRecord, UndoBatchSummary, UndoEntry, UndoExecutionResult,
    UndoJournal, UndoPlan, UndoPlanItem, UndoRetentionPolicy, WavChunkSlotRef, WavUndoChunks,
    DATA_DIR_ENV, DEFAULT_MAX_UNDO_BATCHES, DEFAULT_MAX_UNDO_BYTES, UNDO_SCHEMA_VERSION,
};
pub use model::{
    ArtworkOptimizeSpec, ArtworkSquareMode, ArtworkTargetFormat, AudioFormat, AudioStreamInfo,
    ContainerDiagnostics, FieldDiff, FieldPatch, FileDiff, FileMetadataSnapshot, FileRevision,
    Id3v1Policy, Id3v2VersionPolicy, ImageInput, MetadataWriteOptions, OggMetadataMode,
    PictureKind, PicturePatch, PictureSlot, PictureSummary, TagPatch, TrackMetadata, WavTagPolicy,
};
pub use template::{
    render_template, CapturePattern, CapturedValues, FunctionKind, Mismatch, MismatchKind,
    Placeholder, Template, TemplateContext, KNOWN_FUNCTIONS, KNOWN_PLACEHOLDERS, MAX_NUM_PAD_WIDTH,
    MAX_REGEX_SIZE, MAX_RENDERED_LEN, MAX_TEMPLATE_DEPTH, MAX_TEMPLATE_LEN,
};

use crate::error::AppResult;

/// Applies a [`TagPatch`] (both text/custom fields and artwork operations) onto `base`,
/// returning the resolved [`TrackMetadata`] and any C2PA removal notes.
pub fn apply_tag_patch(
    base: &TrackMetadata,
    patch: &TagPatch,
    strip_c2pa: bool,
) -> AppResult<(TrackMetadata, Vec<String>)> {
    let mut updated = base.clone();
    updated.apply_field_patches(patch);
    let pic_outcome = apply_picture_patch(&updated.pictures, &patch.pictures, strip_c2pa)?;
    updated.pictures = pic_outcome.pictures;
    Ok((updated, pic_outcome.c2pa_removals))
}
