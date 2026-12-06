//! Input and output DTOs (with `serde` + `schemars::JsonSchema`) for all 18 MCP tools
//! and the `nomayeah://capabilities` resource (design doc §5.5 & §5.7).

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::metadata::actions::TagAction;
use crate::metadata::edit::{
    AppliedFileResult, BatchEditOptions, BatchExecutionResult, BatchItemError,
    ExtractedArtworkItem, FullBackupPolicy, OnErrorPolicy, RenameConflictPolicy,
    SkippedArtworkItem,
};
use crate::metadata::journal::UndoPlan;
use crate::metadata::model::{
    ArtworkOptimizeSpec, ArtworkSquareMode, ArtworkTargetFormat, AudioFormat, FileDiff,
    FileMetadataSnapshot, FileRevision, Id3v1Policy, Id3v2VersionPolicy, ImageInput,
    MetadataWriteOptions, PictureKind, TagPatch, WavTagPolicy,
};
use crate::pipeline::convert::ConvertAudioReport;
use crate::preset::{
    ConvertFormatName, Mp3OptionsSpec, NormalizeSpec, OggOptionsSpec, Preset, PresetKind,
    PresetKindFilter,
};

use super::guard::McpToolError;

/// Human-readable text formatting preference for `CallToolResult.content` (§5.5).
/// Note: `structuredContent` is always returned as typed JSON regardless of this setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    Markdown,
    Json,
}

/// Per-item structured error included inside batch tool outputs (§5.5 & §5.6).
pub type ToolItemError = McpToolError;

// =========================================================================
// 1. Discovery & read tools
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListFilesSortBy {
    #[default]
    Name,
    Path,
    Size,
    Modified,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ListFilesFilter {
    /// Case-insensitive substring filter over filename, path, title, artist, and album.
    #[serde(default)]
    pub query: Option<String>,
    /// Match only files with no embedded artwork (when `true`) or with artwork (when `false`).
    #[serde(default)]
    pub missing_artwork: Option<bool>,
    /// Match only files containing C2PA stores (when `true`) or free of C2PA (when `false`).
    #[serde(default)]
    pub has_c2pa: Option<bool>,
    /// Match files missing any of the listed standard fields (e.g. `title`, `artist`, `album`).
    #[serde(default)]
    pub missing_fields: Vec<String>,
    /// Match WAV files whose `id3 ` and `LIST/INFO` tags disagree.
    #[serde(default)]
    pub wav_sync_mismatch: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListFilesInput {
    /// Absolute directory path inside configured allowed roots.
    pub dir: PathBuf,
    /// Recurse into non-symlink subdirectories. Default: `false`.
    #[serde(default)]
    pub recursive: bool,
    /// Optional format filter (`wav`, `mp3`, `ogg`, `flac`). Empty/omitted = all supported formats.
    #[serde(default)]
    pub formats: Option<Vec<AudioFormat>>,
    /// Optional metadata/diagnostic filters.
    #[serde(default)]
    pub filter: Option<ListFilesFilter>,
    /// Sort order (`name`, `path`, `size`, `modified`). Default: `name`.
    #[serde(default)]
    pub sort_by: ListFilesSortBy,
    /// Page size (1..=500). Default: 50.
    #[serde(default = "default_list_limit")]
    pub limit: u32,
    /// Zero-based pagination offset. Default: 0.
    #[serde(default)]
    pub offset: u32,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListedAudioFile {
    pub path: PathBuf,
    pub format: AudioFormat,
    pub size_bytes: u64,
    pub modified_unix_ns: i128,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    pub has_artwork: bool,
    pub has_c2pa: bool,
    pub wav_sync_mismatch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListFilesOutput {
    pub total_count: usize,
    pub count: usize,
    pub offset: usize,
    pub has_more: bool,
    pub next_offset: Option<usize>,
    pub items: Vec<ListedAudioFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadMetadataInput {
    /// Audio file paths to inspect (1..=100 files, inside allowed roots).
    pub paths: Vec<PathBuf>,
    /// Include per-chunk RIFF byte lengths for WAV files. Default: `false`.
    #[serde(default)]
    pub include_raw_chunks: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RawChunkInfo {
    pub id: String,
    pub byte_len: usize,
    pub has_pad_byte: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadMetadataItem {
    #[serde(flatten)]
    pub snapshot: FileMetadataSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_chunks: Option<Vec<RawChunkInfo>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadMetadataOutput {
    pub items: Vec<ReadMetadataItem>,
    pub errors: Vec<ToolItemError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InspectArtworkInput {
    /// Absolute path to an audio file inside allowed roots.
    pub path: PathBuf,
    /// When `true`, attach resized JPEG thumbnails as MCP `ImageContent` blocks. Default: `false`.
    #[serde(default)]
    pub include_thumbnail: bool,
    /// Maximum thumbnail edge length in pixels (1..=512). Default: 256.
    #[serde(default = "default_thumbnail_px")]
    pub thumbnail_max_px: u32,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InspectedPicture {
    pub index: usize,
    pub picture_type: PictureKind,
    pub mime_type: String,
    pub description: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: usize,
    pub sha256: String,
    pub has_c2pa: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InspectArtworkOutput {
    pub path: PathBuf,
    pub pictures: Vec<InspectedPicture>,
    pub thumbnails_attached: usize,
}

// =========================================================================
// 2. Direct metadata edit, transform, and rename tools
// =========================================================================

/// Shared write/backup/error options for direct-edit MCP tools (§5.5).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditOptionsInput {
    #[serde(default)]
    pub wav_tag_policy: Option<WavTagPolicy>,
    #[serde(default)]
    pub id3v2_version: Option<Id3v2VersionPolicy>,
    #[serde(default)]
    pub id3v1_policy: Option<Id3v1Policy>,
    /// Strip C2PA manifests on write (default: `true`, design doc §8 #5).
    #[serde(default)]
    pub strip_c2pa: Option<bool>,
    /// Strip non-standard leading ID3v2 tags from FLAC files. Default: `false`.
    #[serde(default)]
    pub strip_flac_id3v2: Option<bool>,
    /// Create a no-clobber `.bak` full-file backup alongside each edited file. Default: `false`.
    #[serde(default)]
    pub create_full_backup: Option<bool>,
    #[serde(default)]
    pub on_error: Option<OnErrorPolicy>,
}

impl EditOptionsInput {
    #[must_use]
    pub fn to_batch_edit_options(&self) -> BatchEditOptions {
        let mut write = MetadataWriteOptions::default();
        if let Some(p) = self.wav_tag_policy {
            write.wav_tag_policy = p;
        }
        if let Some(v) = self.id3v2_version {
            write.id3v2_version = v;
        }
        if let Some(v1) = self.id3v1_policy {
            write.id3v1_policy = v1;
        }
        if let Some(strip) = self.strip_c2pa {
            write.strip_c2pa = strip;
        }
        if let Some(strip_flac) = self.strip_flac_id3v2 {
            write.strip_flac_id3v2 = strip_flac;
        }
        let full_backup = if self.create_full_backup.unwrap_or(false) {
            FullBackupPolicy::SameDirectory
        } else {
            FullBackupPolicy::Disabled
        };
        BatchEditOptions {
            write,
            on_error: self.on_error.unwrap_or_default(),
            full_backup,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditTargetInput {
    pub path: PathBuf,
    #[serde(default)]
    pub patch: Option<TagPatch>,
    #[serde(default)]
    pub expected_revision: Option<FileRevision>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditMetadataInput {
    /// Per-file edit targets (each with optional `patch` and `expected_revision`).
    #[serde(default)]
    pub targets: Option<Vec<EditTargetInput>>,
    /// Shorthand list of file paths to apply `common_patch` to.
    #[serde(default)]
    pub paths: Option<Vec<PathBuf>>,
    /// Patch applied to all `paths` (or merged under each entry in `targets`).
    #[serde(default)]
    pub common_patch: Option<TagPatch>,
    #[serde(default)]
    pub options: Option<EditOptionsInput>,
    /// Preview only and issue a `plan_id` (default: `true`). Direct `dry_run: false` is
    /// allowed only for a single file with explicit `expected_revision` and no full-clear (§8 #6).
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExpectedRevisionItem {
    pub path: PathBuf,
    pub revision: FileRevision,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditMetadataOutput {
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub affected_count: usize,
    pub unchanged_count: usize,
    pub diffs: Vec<FileDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_revisions: Vec<ExpectedRevisionItem>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<BatchExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TransformTagsInput {
    /// Audio file paths to transform in order (1..=1000).
    pub paths: Vec<PathBuf>,
    /// Ordered sequence of tag actions (`filename_to_tag`, `tag_to_tag`, `text_list_to_tags`,
    /// `auto_number`, `replace`, `case_convert`, `trim_whitespace`, `width_normalize`,
    /// `sync_wav_tags`, `strip_c2pa`, `strip_id3v1`).
    pub actions: Vec<TagAction>,
    /// Optional optimistic lock revision (required for single-file `dry_run: false`).
    #[serde(default)]
    pub expected_revision: Option<FileRevision>,
    #[serde(default)]
    pub options: Option<EditOptionsInput>,
    /// Preview only and issue a `plan_id` (default: `true`).
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TransformTagsOutput {
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub affected_count: usize,
    pub unchanged_count: usize,
    pub skipped_count: usize,
    pub diffs: Vec<FileDiff>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<BatchExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenameFromTagsInput {
    /// Audio file paths to rename based on their tags (1..=1000).
    pub paths: Vec<PathBuf>,
    /// Filename stem format template (e.g. `"$num(%track%,2) - %title%"`).
    pub pattern: String,
    /// How to handle filename collisions (`error` or `number`). Default: `error`.
    #[serde(default)]
    pub conflict_policy: RenameConflictPolicy,
    /// Replacement character/string for forbidden Windows filename characters. Default: `"_"`.
    #[serde(default = "default_sanitize_char")]
    pub sanitize_char: String,
    /// Rename operations always require two-phase `plan_id` confirmation (design doc §8 #6).
    /// Must be `true`.
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlannedRenameDto {
    pub from: PathBuf,
    pub to: PathBuf,
    pub collision: bool,
    pub unchanged: bool,
    pub is_case_only: bool,
    pub sanitized_notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<BatchItemError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenameFromTagsOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub rename_count: usize,
    pub unchanged_count: usize,
    pub conflict_count: usize,
    pub renames: Vec<PlannedRenameDto>,
    pub errors: Vec<BatchItemError>,
}

// =========================================================================
// 3. Artwork manipulation tools
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SetArtworkMode {
    #[default]
    ReplaceFront,
    Add,
    ReplaceAll,
}

/// Image input accepted by `nomayeah_set_artwork` (either a local path or Base64 payload).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ArtworkSourceInput {
    Path { path: PathBuf },
    Base64 { base64: String, mime_type: String },
}

impl ArtworkSourceInput {
    #[must_use]
    pub fn to_image_input(&self) -> ImageInput {
        match self {
            Self::Path { path } => ImageInput::Path { path: path.clone() },
            Self::Base64 { base64, mime_type } => ImageInput::Base64 {
                base64: base64.clone(),
                mime_type: mime_type.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SetArtworkInput {
    pub paths: Vec<PathBuf>,
    pub source: ArtworkSourceInput,
    #[serde(default)]
    pub mode: SetArtworkMode,
    #[serde(default)]
    pub picture_type: PictureKind,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub optimize: Option<ArtworkOptimizeSpec>,
    #[serde(default = "default_true")]
    pub strip_c2pa: bool,
    #[serde(default)]
    pub expected_revision: Option<FileRevision>,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedImageInfo {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub mime_type: String,
    pub byte_len: usize,
    pub sha256: String,
    pub c2pa_stripped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SetArtworkOutput {
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub resolved_image: ResolvedImageInfo,
    pub affected_count: usize,
    pub unchanged_count: usize,
    pub diffs: Vec<FileDiff>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<BatchExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RemoveArtworkInput {
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub picture_types: Option<Vec<PictureKind>>,
    #[serde(default)]
    pub indices: Option<Vec<usize>>,
    /// Remove all embedded pictures. Always requires `plan_id` confirmation (`dry_run: true`).
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub expected_revision: Option<FileRevision>,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RemoveArtworkOutput {
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub affected_count: usize,
    pub unchanged_count: usize,
    pub diffs: Vec<FileDiff>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<BatchExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OptimizeArtworkInput {
    pub paths: Vec<PathBuf>,
    #[serde(default = "default_opt_max_dim")]
    pub max_dimension: Option<u32>,
    #[serde(default)]
    pub square_mode: ArtworkSquareMode,
    #[serde(default = "default_opt_target_format")]
    pub target_format: ArtworkTargetFormat,
    #[serde(default = "default_opt_jpeg_quality")]
    pub jpeg_quality: Option<u8>,
    #[serde(default = "default_true")]
    pub strip_c2pa: bool,
    #[serde(default)]
    pub expected_revision: Option<FileRevision>,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OptimizeArtworkOutput {
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub total_before_bytes: usize,
    pub total_after_bytes: usize,
    pub affected_count: usize,
    pub unchanged_count: usize,
    pub diffs: Vec<FileDiff>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<BatchExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractArtworkInput {
    pub paths: Vec<PathBuf>,
    /// Target output directory inside allowed roots. Defaults to each audio file's parent folder.
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    /// Filename template without extension. Default: `"%_filename%"`.
    #[serde(default = "default_extract_template")]
    pub filename_template: String,
    /// Zero-based picture slot index to extract. Default: 0.
    #[serde(default)]
    pub picture_index: usize,
    /// Skip writing duplicate images with identical SHA-256 digests. Default: `false`.
    #[serde(default)]
    pub deduplicate_by_sha256: bool,
    /// Strip C2PA manifest store from extracted images. Default: `true`.
    #[serde(default = "default_true")]
    pub strip_c2pa: bool,
    /// Preview extraction without writing image files. Default: `false` (no-clobber writes).
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractArtworkOutput {
    pub dry_run: bool,
    pub extracted: Vec<ExtractedArtworkItem>,
    pub skipped: Vec<SkippedArtworkItem>,
    pub errors: Vec<BatchItemError>,
}

// =========================================================================
// 4. Conversion & silence normalization tools
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanConvertInput {
    /// Input WAV file paths inside allowed roots (1..=1000).
    pub inputs: Vec<PathBuf>,
    /// Output container formats (`wav`, `mp3`, `ogg`, `flac`).
    pub formats: Vec<ConvertFormatName>,
    /// Append `.nomayeah` before the output extension. Default: `true`.
    #[serde(default = "default_true")]
    pub append_suffix: bool,
    /// Optional output filename stem template (e.g. `"$num(%track%,2) - %title%"`).
    #[serde(default)]
    pub filename_template: Option<String>,
    /// Replacement for Windows forbidden characters when using `filename_template`. Default: `"_"`.
    #[serde(default = "default_sanitize_char")]
    pub sanitize_char: String,
    /// Silence normalization settings (defaults to enabled: 500ms head, 1000ms tail, -60 dBFS).
    #[serde(default)]
    pub normalize: NormalizeSpec,
    /// MP3 encoder settings (defaults to CBR 128 kbps).
    #[serde(default)]
    pub mp3: Mp3OptionsSpec,
    /// OGG Vorbis encoder & metadata settings (defaults to quality 3, `metadata_mode: "none"`).
    #[serde(default)]
    pub ogg: OggOptionsSpec,
    /// WAV tag write policy when a metadata patch is applied. Default: `id3_and_list_info_sync`.
    #[serde(default)]
    pub wav_tag_policy: WavTagPolicy,
    /// ID3v2 version policy for MP3/WAV output. Default: `preserve` (new tags use ID3v2.4 UTF-8).
    #[serde(default)]
    pub id3v2_version: Id3v2VersionPolicy,
    /// Copy source WAV metadata to output containers. Default: `true`.
    #[serde(default = "default_true")]
    pub copy_metadata: bool,
    /// Preserve C2PA manifest stores instead of stripping them. Default: `false`.
    #[serde(default)]
    pub keep_c2pa: bool,
    /// Batch-wide metadata patch overlaid on all inputs.
    #[serde(default)]
    pub metadata_patch: Option<TagPatch>,
    /// Per-file metadata patches keyed by input path (highest priority).
    #[serde(default)]
    pub per_file_patches: BTreeMap<String, TagPatch>,
    /// Optional tag actions evaluated before `metadata_patch` / `per_file_patches`.
    #[serde(default)]
    pub transform_actions: Vec<TagAction>,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlannedConvertJobDto {
    pub input: PathBuf,
    pub output: PathBuf,
    pub format: ConvertFormatName,
    pub metadata_diff: FileDiff,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanConvertOutput {
    pub plan_id: String,
    pub expires_at: String,
    pub jobs: Vec<PlannedConvertJobDto>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConvertAudioInput {
    /// Execute a previously created conversion plan from `nomayeah_plan_convert`.
    /// When omitted, supply `inputs` and `formats` directly for 1-call no-clobber conversion.
    #[serde(default)]
    pub plan_id: Option<String>,
    #[serde(default)]
    pub inputs: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub formats: Option<Vec<ConvertFormatName>>,
    #[serde(default = "default_true")]
    pub append_suffix: bool,
    #[serde(default)]
    pub filename_template: Option<String>,
    #[serde(default = "default_sanitize_char")]
    pub sanitize_char: String,
    #[serde(default)]
    pub normalize: NormalizeSpec,
    #[serde(default)]
    pub mp3: Mp3OptionsSpec,
    #[serde(default)]
    pub ogg: OggOptionsSpec,
    #[serde(default)]
    pub wav_tag_policy: WavTagPolicy,
    #[serde(default)]
    pub id3v2_version: Id3v2VersionPolicy,
    #[serde(default = "default_true")]
    pub copy_metadata: bool,
    #[serde(default)]
    pub keep_c2pa: bool,
    #[serde(default)]
    pub metadata_patch: Option<TagPatch>,
    #[serde(default)]
    pub per_file_patches: BTreeMap<String, TagPatch>,
    #[serde(default)]
    pub transform_actions: Vec<TagAction>,
    /// Error handling policy across batch jobs (`continue` or `stop`). Default: `continue`.
    #[serde(default)]
    pub on_error: OnErrorPolicy,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConvertAudioOutput {
    pub succeeded: usize,
    pub failed: usize,
    pub total: usize,
    pub reports: Vec<ConvertAudioReport>,
    pub errors: Vec<ToolItemError>,
}

// =========================================================================
// 5. Plan commit, history, undo, and presets tools
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ApplyPlanInput {
    /// One-time `plan_id` returned by a `dry_run: true` or `nomayeah_plan_convert` call.
    pub plan_id: String,
    /// Error handling policy across batch items (`continue` or `stop`). Default: `continue`.
    #[serde(default)]
    pub on_error: OnErrorPolicy,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ApplyPlanOutput {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    pub succeeded: usize,
    pub failed: usize,
    pub unchanged: usize,
    pub undoable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<AppliedFileResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub convert_reports: Vec<ConvertAudioReport>,
    pub errors: Vec<ToolItemError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListHistoryInput {
    /// Maximum number of recent batches to return (1..=100). Default: 20.
    #[serde(default = "default_history_limit")]
    pub limit: u32,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HistoryBatchDto {
    pub batch_id: String,
    pub created_at: String,
    pub created_at_unix_ms: u64,
    pub summary: String,
    pub file_count: usize,
    pub undoable: bool,
    pub undone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListHistoryOutput {
    pub batches: Vec<HistoryBatchDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UndoBatchInput {
    /// Batch ID returned by `nomayeah_apply_plan` or `nomayeah_list_history`.
    pub batch_id: String,
    /// Preview undo diff and issue a `plan_id` (default: `true`), or execute immediately (`false`).
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub on_error: OnErrorPolicy,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UndoBatchOutput {
    pub batch_id: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<UndoPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fully_undone: Option<bool>,
    #[serde(default)]
    pub errors: Vec<BatchItemError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListPresetsInput {
    /// Filter presets by kind (`convert`, `tag_template`, `artwork`, `all`). Default: `all`.
    #[serde(default)]
    pub kind: PresetKindFilter,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListPresetsOutput {
    pub presets: Vec<Preset>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SavePresetInput {
    pub name: String,
    pub kind: PresetKind,
    #[serde(default)]
    pub description: Option<String>,
    /// JSON object matching the schema for `kind` (`convert`, `tag_template`, or `artwork`).
    pub payload: Value,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SavePresetOutput {
    pub name: String,
    pub kind: PresetKind,
    pub saved: bool,
    pub preset: Preset,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeletePresetInput {
    pub name: String,
    #[serde(default)]
    pub response_format: ResponseFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeletePresetOutput {
    pub name: String,
    pub deleted: bool,
}

// =========================================================================
// Defaults
// =========================================================================

fn default_true() -> bool {
    true
}

fn default_list_limit() -> u32 {
    50
}

fn default_thumbnail_px() -> u32 {
    256
}

fn default_sanitize_char() -> String {
    "_".to_owned()
}

fn default_opt_max_dim() -> Option<u32> {
    Some(1000)
}

fn default_opt_target_format() -> ArtworkTargetFormat {
    ArtworkTargetFormat::Jpeg
}

fn default_opt_jpeg_quality() -> Option<u8> {
    Some(85)
}

fn default_extract_template() -> String {
    "%_filename%".to_owned()
}

fn default_history_limit() -> u32 {
    20
}
