//! Definitions, `ToolAnnotations`, JSON Schemas, and execution handlers for all 18
//! `nomayeah_*` MCP tools (design doc §5.4, §5.5, §5.6, §8 #1 & #6).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use rmcp::handler::server::tool::{schema_for_input, schema_for_output};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use rmcp::ErrorData as McpError;
use schemars::JsonSchema;
use serde::Serialize;

use crate::audio::riff::RiffFile;
use crate::error::AppError;
use crate::metadata::artwork::{
    make_thumbnail_jpeg, prepare_picture_slot, MAX_ARTWORK_DIMENSION, MAX_THUMBNAIL_PX,
};
use crate::metadata::codec::read_metadata;
use crate::metadata::edit::{
    apply_batch_edit, apply_rename_plan, extract_artwork, plan_action_edit, plan_batch_edit,
    plan_rename_from_tags, BatchEditOptions, BatchItemError, EditTarget, ExtractArtworkOptions,
    OnErrorPolicy, MAX_BATCH_FILES,
};
use crate::metadata::journal::UndoJournal;
use crate::metadata::model::{
    ArtworkOptimizeSpec, AudioFormat, FileDiff, FileRevision, ImageInput, PicturePatch, TagPatch,
    TrackMetadata,
};
use crate::metadata::template::Template;
use crate::pipeline::convert::{
    plan_conversion_metadata, ConvertJob, OutputFormat, OutputMetadataOptions,
};
use crate::pipeline::plan::{is_reparse_or_symlink, plan_outputs_with_template, windows_path_key};
use crate::preset::{ConvertFormatName, PresetStore};

use super::guard::{McpToolError, PathGuard};
use super::plans::{
    format_unix_ms_rfc3339, ConvertBatchPlan, PlanLookupError, PlanStore, PlannedConvertItem,
    StoredPlan,
};
use super::schemas::*;

/// Maximum number of paths accepted by `nomayeah_read_metadata` (§5.5).
pub const MAX_READ_METADATA_PATHS: usize = 100;
/// Maximum page size accepted by `nomayeah_list_files` (§5.5).
pub const MAX_LIST_FILES_LIMIT: u32 = 500;
/// Maximum number of audio files scanned during one `nomayeah_list_files` walk.
pub const MAX_SCAN_FILES: usize = 10_000;
/// Maximum history entries returned by `nomayeah_list_history`.
pub const MAX_HISTORY_LIMIT: u32 = 100;

/// Shared runtime context passed into every tool handler.
#[derive(Debug)]
pub struct ToolContext<'a> {
    pub guard: &'a PathGuard,
    pub plans: &'a PlanStore,
    pub presets: &'a PresetStore,
    pub undo_dir: &'a Path,
}

/// Metadata entry for one registered MCP tool.
struct ToolSpec {
    name: &'static str,
    read_only: bool,
    build: fn() -> Tool,
}

fn make_tool<In, Out>(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
) -> Tool
where
    In: JsonSchema + 'static,
    Out: JsonSchema + 'static,
{
    let input_schema = schema_for_input::<In>()
        .unwrap_or_else(|err| panic!("invalid inputSchema for tool `{name}`: {err}"));
    let output_schema = schema_for_output::<Out>();
    Tool::new(name, description, input_schema)
        .with_title(title)
        .with_raw_output_schema(output_schema)
        .with_annotations(
            ToolAnnotations::with_title(title)
                .read_only(read_only)
                .destructive(destructive)
                .idempotent(idempotent)
                .open_world(false),
        )
}

const TOOL_SPECS: &[ToolSpec] = &[
    // 1. Discovery & read (6 read-only tools total including plan_convert, list_history, list_presets)
    ToolSpec {
        name: "nomayeah_list_files",
        read_only: true,
        build: || {
            make_tool::<ListFilesInput, ListFilesOutput>(
                "nomayeah_list_files",
                "List Audio Files",
                "List WAV/MP3/OGG/FLAC audio files inside an allowed directory with optional recursion, metadata/C2PA/artwork filters, sorting, and pagination.",
                true,
                false,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_read_metadata",
        read_only: true,
        build: || {
            make_tool::<ReadMetadataInput, ReadMetadataOutput>(
                "nomayeah_read_metadata",
                "Read Audio Metadata",
                "Read canonical tags, extended tags, stream properties, FileRevision lock tokens, and container/C2PA diagnostics for 1..=100 audio files.",
                true,
                false,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_inspect_artwork",
        read_only: true,
        build: || {
            make_tool::<InspectArtworkInput, InspectArtworkOutput>(
                "nomayeah_inspect_artwork",
                "Inspect Cover Artwork",
                "Inspect embedded cover artwork slots (dimensions, MIME type, SHA-256, C2PA presence) and optionally attach resized JPEG thumbnails as ImageContent.",
                true,
                false,
                true,
            )
        },
    },
    // 2. Direct tag editing, transform & rename
    ToolSpec {
        name: "nomayeah_edit_metadata",
        read_only: false,
        build: || {
            make_tool::<EditMetadataInput, EditMetadataOutput>(
                "nomayeah_edit_metadata",
                "Edit Audio Metadata",
                "Edit standard/extended tags and artwork via three-state TagPatch (keep/set/clear). Defaults to dry_run=true returning diffs and a one-time plan_id; dry_run=false is allowed only for single-file simple tag updates with explicit expected_revision.",
                false,
                true,
                false,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_transform_tags",
        read_only: false,
        build: || {
            make_tool::<TransformTagsInput, TransformTagsOutput>(
                "nomayeah_transform_tags",
                "Transform Tags (Batch Actions)",
                "Run ordered batch tag actions (filename_to_tag, tag_to_tag, text_list_to_tags, auto_number, replace, case_convert, trim_whitespace, width_normalize, sync_wav_tags, strip_c2pa, strip_id3v1). Defaults to dry_run=true with plan_id.",
                false,
                true,
                false,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_rename_from_tags",
        read_only: false,
        build: || {
            make_tool::<RenameFromTagsInput, RenameFromTagsOutput>(
                "nomayeah_rename_from_tags",
                "Rename Files from Tags",
                "Plan safe tag-template filename renames with Windows sanitization, collision detection, and 2-stage case-only rename support. Always requires two-phase commit via dry_run=true and nomayeah_apply_plan.",
                false,
                true,
                false,
            )
        },
    },
    // 3. Artwork manipulation
    ToolSpec {
        name: "nomayeah_set_artwork",
        read_only: false,
        build: || {
            make_tool::<SetArtworkInput, SetArtworkOutput>(
                "nomayeah_set_artwork",
                "Set Cover Artwork",
                "Attach or replace embedded cover artwork from an allowed local image path or Base64 payload, with optional resizing/re-encoding and C2PA stripping. Defaults to dry_run=true with plan_id.",
                false,
                true,
                false,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_remove_artwork",
        read_only: false,
        build: || {
            make_tool::<RemoveArtworkInput, RemoveArtworkOutput>(
                "nomayeah_remove_artwork",
                "Remove Cover Artwork",
                "Remove embedded cover artwork by index, picture type, or all slots. Defaults to dry_run=true with plan_id (all=true always requires plan_id).",
                false,
                true,
                false,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_optimize_artwork",
        read_only: false,
        build: || {
            make_tool::<OptimizeArtworkInput, OptimizeArtworkOutput>(
                "nomayeah_optimize_artwork",
                "Optimize Cover Artwork",
                "Resize, square-crop/pad, re-encode (JPEG/PNG), and strip C2PA on existing embedded cover artwork, previewing byte savings before committing via plan_id.",
                false,
                true,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_extract_artwork",
        read_only: false,
        build: || {
            make_tool::<ExtractArtworkInput, ExtractArtworkOutput>(
                "nomayeah_extract_artwork",
                "Extract Cover Artwork",
                "Extract embedded cover artwork to no-clobber image files inside allowed roots with optional template naming, SHA-256 deduplication, and C2PA stripping.",
                false,
                false,
                false,
            )
        },
    },
    // 4. Conversion & silence normalization
    ToolSpec {
        name: "nomayeah_plan_convert",
        read_only: true,
        build: || {
            make_tool::<PlanConvertInput, PlanConvertOutput>(
                "nomayeah_plan_convert",
                "Plan Audio Conversion",
                "Plan non-destructive no-clobber WAV silence normalization and multi-format conversion (WAV/MP3/OGG/FLAC) with integrated tag patching, C2PA stripping, and `.nomayeah` output paths. Issues a plan_id.",
                true,
                false,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_convert_audio",
        read_only: false,
        build: || {
            make_tool::<ConvertAudioInput, ConvertAudioOutput>(
                "nomayeah_convert_audio",
                "Silence-Normalize and Convert Audio",
                "Execute WAV silence normalization and WAV/MP3/OGG/FLAC conversion using either a plan_id from nomayeah_plan_convert or direct parameters (always no-clobber, original WAV files untouched).",
                false,
                false,
                false,
            )
        },
    },
    // 5. Plan commit, history, undo & presets
    ToolSpec {
        name: "nomayeah_apply_plan",
        read_only: false,
        build: || {
            make_tool::<ApplyPlanInput, ApplyPlanOutput>(
                "nomayeah_apply_plan",
                "Apply Planned Changes",
                "Atomically execute a one-time plan_id (edit, rename, convert, or undo) with FileRevision lock verification, post-write validation, and persistent Undo journal recording.",
                false,
                true,
                false,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_list_history",
        read_only: true,
        build: || {
            make_tool::<ListHistoryInput, ListHistoryOutput>(
                "nomayeah_list_history",
                "List Edit History",
                "List recent direct-edit batches recorded in the persistent Undo journal.",
                true,
                false,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_undo_batch",
        read_only: false,
        build: || {
            make_tool::<UndoBatchInput, UndoBatchOutput>(
                "nomayeah_undo_batch",
                "Undo Direct Edit Batch",
                "Preview (dry_run=true, issues plan_id) or execute (dry_run=false) full batch rollback of tags, artwork, and renames from the Undo journal with optimistic revision verification.",
                false,
                true,
                false,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_list_presets",
        read_only: true,
        build: || {
            make_tool::<ListPresetsInput, ListPresetsOutput>(
                "nomayeah_list_presets",
                "List Presets",
                "List built-in and user-saved presets shared with the NomaYeah GUI (`presets.json`).",
                true,
                false,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_save_preset",
        read_only: false,
        build: || {
            make_tool::<SavePresetInput, SavePresetOutput>(
                "nomayeah_save_preset",
                "Save Preset",
                "Save a reusable convert, tag_template, or artwork preset to the shared GUI/MCP preset store.",
                false,
                false,
                true,
            )
        },
    },
    ToolSpec {
        name: "nomayeah_delete_preset",
        read_only: false,
        build: || {
            make_tool::<DeletePresetInput, DeletePresetOutput>(
                "nomayeah_delete_preset",
                "Delete Preset",
                "Delete a user-defined preset from the shared GUI/MCP preset store (built-in presets are immutable).",
                false,
                true,
                false,
            )
        },
    },
];

/// Returns all tool descriptors visible for the given `read_only` mode.
/// When `read_only == true`, all 12 mutating tools are omitted from `tools/list` (§5.2.3).
#[must_use]
pub fn list_tools(read_only: bool) -> Vec<Tool> {
    TOOL_SPECS
        .iter()
        .filter(|spec| !read_only || spec.read_only)
        .map(|spec| (spec.build)())
        .collect()
}

/// Looks up one visible tool descriptor by name (respecting `read_only`).
#[must_use]
pub fn get_tool(name: &str, read_only: bool) -> Option<Tool> {
    TOOL_SPECS
        .iter()
        .find(|spec| spec.name == name && (!read_only || spec.read_only))
        .map(|spec| (spec.build)())
}

/// Synchronously dispatches one MCP tool call (intended to run inside `tokio::task::spawn_blocking`).
///
/// Protocol errors (`Err(McpError)`) are reserved for unknown tools or malformed JSON-RPC
/// arguments; all authorization, validation, filesystem, plan, and codec failures are returned
/// as `Ok(CallToolResult { is_error: Some(true), structured_content: Some(...), .. })` (§5.6).
pub fn dispatch_tool(
    ctx: &ToolContext<'_>,
    name: &str,
    arguments: Option<JsonObject>,
) -> Result<CallToolResult, McpError> {
    let Some(spec) = TOOL_SPECS.iter().find(|s| s.name == name) else {
        return Err(McpError::invalid_params(
            format!("unknown tool `{name}`"),
            None,
        ));
    };

    // Defense-in-depth for `--read-only`: even if a client ignores `tools/list` and invokes a
    // mutating tool directly, return a structured `read_only_mode` tool error (§5.2.3).
    if !spec.read_only {
        if let Err(err) = ctx.guard.ensure_writable(name) {
            return Ok(err.into_call_tool_result());
        }
    }

    let args_value = serde_json::Value::Object(arguments.unwrap_or_default());

    let outcome = match name {
        "nomayeah_list_files" => handle_list_files(ctx, parse_args(args_value)?),
        "nomayeah_read_metadata" => handle_read_metadata(ctx, parse_args(args_value)?),
        "nomayeah_inspect_artwork" => handle_inspect_artwork(ctx, parse_args(args_value)?),
        "nomayeah_edit_metadata" => handle_edit_metadata(ctx, parse_args(args_value)?),
        "nomayeah_transform_tags" => handle_transform_tags(ctx, parse_args(args_value)?),
        "nomayeah_rename_from_tags" => handle_rename_from_tags(ctx, parse_args(args_value)?),
        "nomayeah_set_artwork" => handle_set_artwork(ctx, parse_args(args_value)?),
        "nomayeah_remove_artwork" => handle_remove_artwork(ctx, parse_args(args_value)?),
        "nomayeah_optimize_artwork" => handle_optimize_artwork(ctx, parse_args(args_value)?),
        "nomayeah_extract_artwork" => handle_extract_artwork(ctx, parse_args(args_value)?),
        "nomayeah_plan_convert" => handle_plan_convert(ctx, parse_args(args_value)?),
        "nomayeah_convert_audio" => handle_convert_audio(ctx, parse_args(args_value)?),
        "nomayeah_apply_plan" => handle_apply_plan(ctx, parse_args(args_value)?),
        "nomayeah_list_history" => handle_list_history(ctx, parse_args(args_value)?),
        "nomayeah_undo_batch" => handle_undo_batch(ctx, parse_args(args_value)?),
        "nomayeah_list_presets" => handle_list_presets(ctx, parse_args(args_value)?),
        "nomayeah_save_preset" => handle_save_preset(ctx, parse_args(args_value)?),
        "nomayeah_delete_preset" => handle_delete_preset(ctx, parse_args(args_value)?),
        _ => unreachable!("validated against TOOL_SPECS above"),
    };

    Ok(match outcome {
        Ok(result) => result,
        Err(err) => err.into_call_tool_result(),
    })
}

fn parse_args<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Result<T, McpError> {
    serde_json::from_value(value)
        .map_err(|err| McpError::invalid_params(format!("invalid tool parameters: {err}"), None))
}

fn build_success<T: Serialize>(
    output: &T,
    format: ResponseFormat,
    markdown_summary: String,
    extra_blocks: Vec<ContentBlock>,
) -> Result<CallToolResult, McpToolError> {
    let structured = serde_json::to_value(output).map_err(|err| {
        McpToolError::new(
            "serialization_error",
            "runtime",
            None,
            format!("failed to serialize tool response: {err}"),
            false,
            "Report this internal serialization bug.",
        )
    })?;
    let primary_text = match format {
        ResponseFormat::Markdown => markdown_summary,
        ResponseFormat::Json => {
            serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string())
        }
    };

    let mut content = Vec::with_capacity(1 + extra_blocks.len());
    content.push(ContentBlock::text(primary_text));
    content.extend(extra_blocks);

    let mut result = CallToolResult::structured(structured);
    result.content = content;
    Ok(result)
}

// =========================================================================
// 1. Discovery & read handlers
// =========================================================================

fn handle_list_files(
    ctx: &ToolContext<'_>,
    input: ListFilesInput,
) -> Result<CallToolResult, McpToolError> {
    if input.limit == 0 || input.limit > MAX_LIST_FILES_LIMIT {
        return Err(McpToolError::invalid_argument(
            format!(
                "limit ({}) must be in 1..={MAX_LIST_FILES_LIMIT}",
                input.limit
            ),
            "Pass a limit between 1 and 500.",
        ));
    }
    let dir = ctx.guard.validate_existing_dir(&input.dir)?;
    let allowed_formats: Option<HashSet<AudioFormat>> = input
        .formats
        .filter(|list| !list.is_empty())
        .map(|list| list.into_iter().collect());

    let mut candidates = Vec::new();
    let mut warnings = Vec::new();
    collect_audio_files(
        &dir,
        input.recursive,
        allowed_formats.as_ref(),
        &mut candidates,
        &mut warnings,
    )?;

    let filter = input.filter.unwrap_or_default();
    let query_lower = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let mut matched = Vec::new();
    for path in candidates {
        let snap = match read_metadata(&path) {
            Ok(s) => s,
            Err(err) => {
                warnings.push(format!("skipped {}: {err}", path.display()));
                continue;
            }
        };

        let has_artwork = !snap.metadata.pictures.is_empty();
        let has_c2pa = !snap.diagnostics.c2pa_locations.is_empty();
        let wav_sync_mismatch = !snap.diagnostics.wav_sync_mismatches.is_empty();

        if let Some(want_missing_art) = filter.missing_artwork {
            if want_missing_art != !has_artwork {
                continue;
            }
        }
        if let Some(want_c2pa) = filter.has_c2pa {
            if want_c2pa != has_c2pa {
                continue;
            }
        }
        if let Some(want_mismatch) = filter.wav_sync_mismatch {
            if want_mismatch != wav_sync_mismatch {
                continue;
            }
        }
        if !filter.missing_fields.is_empty()
            && !filter
                .missing_fields
                .iter()
                .any(|f| is_field_missing(&snap.metadata, f))
        {
            continue;
        }
        if let Some(ref q) = query_lower {
            let path_str = path.to_string_lossy().to_lowercase();
            let hit = path_str.contains(q)
                || snap
                    .metadata
                    .title
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(q))
                || snap
                    .metadata
                    .artist
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(q))
                || snap
                    .metadata
                    .album
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(q));
            if !hit {
                continue;
            }
        }

        matched.push(ListedAudioFile {
            path,
            format: snap.format,
            size_bytes: snap.revision.byte_len,
            modified_unix_ns: snap.revision.modified_unix_ns,
            title: snap.metadata.title,
            artist: snap.metadata.artist,
            album: snap.metadata.album,
            track: snap.metadata.track_number,
            has_artwork,
            has_c2pa,
            wav_sync_mismatch,
        });
    }

    match input.sort_by {
        ListFilesSortBy::Name => matched.sort_by(|a, b| {
            let an = a
                .path
                .file_name()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let bn = b
                .path
                .file_name()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            an.cmp(&bn)
                .then_with(|| windows_path_key(&a.path).cmp(&windows_path_key(&b.path)))
        }),
        ListFilesSortBy::Path => matched.sort_by_key(|a| windows_path_key(&a.path)),
        ListFilesSortBy::Size => matched.sort_by(|a, b| {
            a.size_bytes
                .cmp(&b.size_bytes)
                .then_with(|| windows_path_key(&a.path).cmp(&windows_path_key(&b.path)))
        }),
        ListFilesSortBy::Modified => matched.sort_by(|a, b| {
            a.modified_unix_ns
                .cmp(&b.modified_unix_ns)
                .then_with(|| windows_path_key(&a.path).cmp(&windows_path_key(&b.path)))
        }),
    }

    let total_count = matched.len();
    let offset = input.offset as usize;
    let limit = input.limit as usize;
    let items: Vec<ListedAudioFile> = matched.into_iter().skip(offset).take(limit).collect();
    let count = items.len();
    let has_more = offset.saturating_add(count) < total_count;
    let next_offset = has_more.then_some(offset + count);

    let summary = format!(
        "Listed {count} of {total_count} audio file(s) in `{}` (offset={offset}, has_more={has_more}).",
        dir.display()
    );
    let output = ListFilesOutput {
        total_count,
        count,
        offset,
        has_more,
        next_offset,
        items,
        warnings,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn collect_audio_files(
    dir: &Path,
    recursive: bool,
    formats: Option<&HashSet<AudioFormat>>,
    out: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) -> Result<(), McpToolError> {
    let entries = fs::read_dir(dir).map_err(|source| {
        McpToolError::from(AppError::Filesystem {
            stage: "read",
            path: dir.to_path_buf(),
            source,
        })
    })?;

    let mut subdirs = Vec::new();
    for entry_res in entries {
        if out.len() >= MAX_SCAN_FILES {
            warnings.push(format!(
                "directory scan reached limit of {MAX_SCAN_FILES} audio files"
            ));
            return Ok(());
        }
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                warnings.push(format!("failed to read entry in {}: {err}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                warnings.push(format!("cannot inspect {}: {err}", path.display()));
                continue;
            }
        };
        if is_reparse_or_symlink(&meta) {
            warnings.push(format!("skipped symlink/reparse point: {}", path.display()));
            continue;
        }
        if meta.file_type().is_dir() {
            if recursive {
                subdirs.push(path);
            }
        } else if meta.file_type().is_file() {
            let Some(fmt) = AudioFormat::from_path(&path) else {
                continue;
            };
            if formats.is_none_or(|allowed| allowed.contains(&fmt)) {
                out.push(path);
            }
        }
    }

    subdirs.sort_by_key(|p| windows_path_key(p));
    for sub in subdirs {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        collect_audio_files(&sub, true, formats, out, warnings)?;
    }
    Ok(())
}

fn is_field_missing(meta: &TrackMetadata, raw_field: &str) -> bool {
    match raw_field.trim().to_ascii_lowercase().as_str() {
        "title" => meta.title.is_none(),
        "artist" => meta.artist.is_none(),
        "album" => meta.album.is_none(),
        "album_artist" | "albumartist" => meta.album_artist.is_none(),
        "track" | "track_number" => meta.track_number.is_none(),
        "track_total" | "tracktotal" => meta.track_total.is_none(),
        "disc" | "disc_number" => meta.disc_number.is_none(),
        "disc_total" | "disctotal" => meta.disc_total.is_none(),
        "date" | "year" => meta.date.is_none(),
        "genre" => meta.genre.is_none(),
        "composer" => meta.composer.is_none(),
        "comment" => meta.comment.is_none(),
        "lyrics" => meta.lyrics.is_none(),
        "bpm" => meta.bpm.is_none(),
        "key" | "initial_key" => meta.initial_key.is_none(),
        "copyright" => meta.copyright.is_none(),
        "publisher" => meta.publisher.is_none(),
        "isrc" => meta.isrc.is_none(),
        "encoder" => meta.encoder.is_none(),
        other => {
            let key = TrackMetadata::normalize_custom_key(other);
            !meta.custom.contains_key(&key)
        }
    }
}

fn handle_read_metadata(
    ctx: &ToolContext<'_>,
    input: ReadMetadataInput,
) -> Result<CallToolResult, McpToolError> {
    if input.paths.is_empty() || input.paths.len() > MAX_READ_METADATA_PATHS {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_READ_METADATA_PATHS}",
                input.paths.len()
            ),
            "Provide between 1 and 100 audio file paths.",
        ));
    }

    // Fail-closed authorization check across every path before touching any file.
    let mut validated = Vec::with_capacity(input.paths.len());
    for path in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(path, false)?;
        validated.push(clean);
    }

    let mut items = Vec::with_capacity(validated.len());
    let mut errors = Vec::new();

    for path in validated {
        match read_metadata(&path) {
            Ok(snap) => {
                let raw_chunks = if input.include_raw_chunks && snap.format == AudioFormat::Wav {
                    RiffFile::read(&path).ok().map(|riff| {
                        riff.chunks
                            .iter()
                            .map(|c| RawChunkInfo {
                                id: c.id_str(),
                                byte_len: c.payload.len(),
                                has_pad_byte: c.has_pad_byte(),
                            })
                            .collect()
                    })
                } else {
                    None
                };
                items.push(ReadMetadataItem {
                    snapshot: snap.without_picture_bytes(),
                    raw_chunks,
                });
            }
            Err(err) => {
                errors.push(McpToolError::from(&err.at_path("read", &path)));
            }
        }
    }

    let summary = format!(
        "Read metadata for {} file(s) ({} error(s)).",
        items.len(),
        errors.len()
    );
    let output = ReadMetadataOutput { items, errors };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_inspect_artwork(
    ctx: &ToolContext<'_>,
    input: InspectArtworkInput,
) -> Result<CallToolResult, McpToolError> {
    if input.thumbnail_max_px == 0 || input.thumbnail_max_px > MAX_THUMBNAIL_PX {
        return Err(McpToolError::invalid_argument(
            format!(
                "thumbnail_max_px ({}) must be in 1..={MAX_THUMBNAIL_PX}",
                input.thumbnail_max_px
            ),
            "Pass thumbnail_max_px between 1 and 512.",
        ));
    }

    let (path, _fmt) = ctx.guard.validate_audio_file(&input.path, false)?;
    let snap = read_metadata(&path).map_err(McpToolError::from)?;

    let mut pictures = Vec::with_capacity(snap.metadata.pictures.len());
    let mut extra_blocks = Vec::new();

    for (index, pic) in snap.metadata.pictures.iter().enumerate() {
        pictures.push(InspectedPicture {
            index,
            picture_type: pic.picture_type,
            mime_type: pic.mime_type.clone(),
            description: pic.description.clone(),
            width: pic.width,
            height: pic.height,
            byte_len: pic.byte_len,
            sha256: pic.sha256.clone(),
            has_c2pa: pic.has_c2pa,
        });

        if input.include_thumbnail {
            if let Some(raw) = pic.raw_bytes.as_deref() {
                if let Ok(jpeg_bytes) = make_thumbnail_jpeg(raw, input.thumbnail_max_px) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);
                    extra_blocks.push(ContentBlock::image(b64, "image/jpeg"));
                }
            }
        }
    }

    let thumbnails_attached = extra_blocks.len();
    let summary = format!(
        "Found {} embedded picture(s) in `{}` ({thumbnails_attached} thumbnail(s) attached).",
        pictures.len(),
        path.display()
    );
    let output = InspectArtworkOutput {
        path,
        pictures,
        thumbnails_attached,
    };
    build_success(&output, input.response_format, summary, extra_blocks)
}

// =========================================================================
// 2. Direct metadata edit, transform & rename handlers
// =========================================================================

fn handle_edit_metadata(
    ctx: &ToolContext<'_>,
    input: EditMetadataInput,
) -> Result<CallToolResult, McpToolError> {
    let raw_targets = resolve_edit_targets(&input)?;
    if raw_targets.is_empty() || raw_targets.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "target count ({}) must be in 1..={MAX_BATCH_FILES}",
                raw_targets.len()
            ),
            "Provide between 1 and 1000 target audio files.",
        ));
    }

    let mut targets = Vec::with_capacity(raw_targets.len());
    for t in raw_targets {
        let (clean_path, _fmt) = ctx.guard.validate_audio_file(&t.path, false)?;
        ctx.guard.validate_tag_patch_paths(&t.patch)?;
        targets.push(EditTarget {
            path: clean_path,
            patch: t.patch,
            expected_revision: t.expected_revision,
            rename_to: None,
            force_rewrite: false,
        });
    }

    let options = input
        .options
        .as_ref()
        .map(EditOptionsInput::to_batch_edit_options)
        .unwrap_or_default();

    let plan = plan_batch_edit(&targets, &options).map_err(McpToolError::from)?;
    let diffs: Vec<FileDiff> = plan.items.iter().map(|i| i.diff.clone()).collect();
    let expected_revisions: Vec<ExpectedRevisionItem> = plan
        .items
        .iter()
        .map(|i| ExpectedRevisionItem {
            path: i.path.clone(),
            revision: i.expected_revision.clone(),
        })
        .collect();
    let warnings = plan.warnings.clone();
    let affected_count = plan.affected_count;
    let unchanged_count = plan.unchanged_count;

    if !input.dry_run {
        // Design doc §8 #6: direct 1-call execution allowed ONLY for a single file with
        // explicit expected_revision and no full-clear / artwork clear-all.
        if targets.len() != 1 {
            return Err(McpToolError::plan_required(
                "multi-file direct edits require `dry_run: true` and `nomayeah_apply_plan`",
            ));
        }
        if targets[0].expected_revision.is_none() {
            return Err(McpToolError::plan_required(
                "single-file `dry_run: false` edit requires explicit `expected_revision`",
            ));
        }
        if matches!(targets[0].patch.pictures, PicturePatch::ClearAll) {
            return Err(McpToolError::plan_required(
                "clearing all artwork (`clear_all`) requires `dry_run: true` and `nomayeah_apply_plan`",
            ));
        }
        if let Some(first) = plan.items.first() {
            if !first.before_metadata.is_empty() && first.after_metadata.is_empty() {
                return Err(McpToolError::plan_required(
                    "clearing all metadata fields requires `dry_run: true` and `nomayeah_apply_plan`",
                ));
            }
        }

        let journal = UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
        let exec = apply_batch_edit(&plan, Some(&journal), Some("MCP direct metadata edit"))
            .map_err(McpToolError::from)?;

        let summary = format!(
            "Applied metadata edit directly to {} file(s) ({} failed, batch_id={}).",
            exec.succeeded,
            exec.failed,
            exec.batch_id.as_deref().unwrap_or("none")
        );
        let output = EditMetadataOutput {
            dry_run: false,
            plan_id: None,
            expires_at: None,
            affected_count,
            unchanged_count,
            diffs,
            expected_revisions: Vec::new(),
            warnings,
            execution: Some(exec),
        };
        return build_success(&output, input.response_format, summary, Vec::new());
    }

    let ticket = ctx.plans.insert(StoredPlan::Edit {
        summary: format!("MCP edit metadata ({affected_count} file(s))"),
        plan,
    });
    let summary = format!(
        "Planned metadata edit (`{}`): {affected_count} affected, {unchanged_count} unchanged. Call `nomayeah_apply_plan` before {}.",
        ticket.plan_id, ticket.expires_at
    );
    let output = EditMetadataOutput {
        dry_run: true,
        plan_id: Some(ticket.plan_id),
        expires_at: Some(ticket.expires_at),
        affected_count,
        unchanged_count,
        diffs,
        expected_revisions,
        warnings,
        execution: None,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn resolve_edit_targets(input: &EditMetadataInput) -> Result<Vec<EditTarget>, McpToolError> {
    if let Some(targets) = &input.targets {
        if targets.is_empty() {
            return Err(McpToolError::invalid_argument(
                "`targets` must not be empty",
                "Provide at least one target entry or use `paths` + `common_patch`.",
            ));
        }
        return Ok(targets
            .iter()
            .map(|t| {
                let patch = match (&input.common_patch, &t.patch) {
                    (Some(common), Some(specific)) => common.merge(specific),
                    (Some(common), None) => common.clone(),
                    (None, Some(specific)) => specific.clone(),
                    (None, None) => TagPatch::default(),
                };
                EditTarget {
                    path: t.path.clone(),
                    patch,
                    expected_revision: t.expected_revision.clone(),
                    rename_to: None,
                    force_rewrite: false,
                }
            })
            .collect());
    }

    if let Some(paths) = &input.paths {
        if paths.is_empty() {
            return Err(McpToolError::invalid_argument(
                "`paths` must not be empty",
                "Provide at least one audio file path.",
            ));
        }
        let patch = input.common_patch.clone().ok_or_else(|| {
            McpToolError::invalid_argument(
                "`common_patch` is required when using `paths`",
                "Supply `common_patch` or pass per-file patches via `targets`.",
            )
        })?;
        return Ok(paths
            .iter()
            .map(|p| EditTarget {
                path: p.clone(),
                patch: patch.clone(),
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            })
            .collect());
    }

    Err(McpToolError::invalid_argument(
        "either `targets` or `paths` + `common_patch` must be specified",
        "Provide `targets: [{ path, patch }]` or `paths: [...]` with `common_patch`.",
    ))
}

fn handle_transform_tags(
    ctx: &ToolContext<'_>,
    input: TransformTagsInput,
) -> Result<CallToolResult, McpToolError> {
    if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.paths.len()
            ),
            "Provide between 1 and 1000 audio file paths.",
        ));
    }
    if input.actions.is_empty() {
        return Err(McpToolError::invalid_argument(
            "`actions` must contain at least one action",
            "Specify one or more TagAction entries (e.g. `filename_to_tag`, `auto_number`, `replace`).",
        ));
    }

    let mut clean_paths = Vec::with_capacity(input.paths.len());
    for p in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(p, false)?;
        clean_paths.push(clean);
    }

    let options = input
        .options
        .as_ref()
        .map(EditOptionsInput::to_batch_edit_options)
        .unwrap_or_default();

    let (action_out, plan) =
        plan_action_edit(&clean_paths, &input.actions, &options).map_err(McpToolError::from)?;

    let skipped_count = action_out
        .items
        .iter()
        .filter(|i| !i.skipped_actions.is_empty())
        .count();
    let mut warnings = action_out.global_warnings;
    for item in &action_out.items {
        warnings.extend(item.warnings.iter().cloned());
    }
    warnings.extend(plan.warnings.iter().cloned());

    let diffs: Vec<FileDiff> = plan.items.iter().map(|i| i.diff.clone()).collect();
    let affected_count = plan.affected_count;
    let unchanged_count = plan.unchanged_count;

    if !input.dry_run {
        if clean_paths.len() != 1 {
            return Err(McpToolError::plan_required(
                "multi-file tag transforms require `dry_run: true` and `nomayeah_apply_plan`",
            ));
        }
        let Some(expected_rev) = input.expected_revision.as_ref() else {
            return Err(McpToolError::plan_required(
                "single-file `dry_run: false` tag transform requires explicit `expected_revision`",
            ));
        };
        if let Some(first) = plan.items.first() {
            if &first.expected_revision != expected_rev {
                return Err(McpToolError::from(AppError::StaleFile {
                    path: first.path.clone(),
                    detail: "file revision does not match `expected_revision`".into(),
                }));
            }
            if !first.before_metadata.is_empty() && first.after_metadata.is_empty() {
                return Err(McpToolError::plan_required(
                    "transform clearing all tags requires `dry_run: true` and `nomayeah_apply_plan`",
                ));
            }
        }

        let journal = UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
        let exec = apply_batch_edit(&plan, Some(&journal), Some("MCP tag transform"))
            .map_err(McpToolError::from)?;
        let summary = format!(
            "Applied tag transform to {} file(s) ({} failed, {} skipped).",
            exec.succeeded, exec.failed, skipped_count
        );
        let output = TransformTagsOutput {
            dry_run: false,
            plan_id: None,
            expires_at: None,
            affected_count,
            unchanged_count,
            skipped_count,
            diffs,
            warnings,
            execution: Some(exec),
        };
        return build_success(&output, input.response_format, summary, Vec::new());
    }

    let ticket = ctx.plans.insert(StoredPlan::Edit {
        summary: format!(
            "MCP tag transform ({} action(s), {affected_count} file(s))",
            input.actions.len()
        ),
        plan,
    });
    let summary = format!(
        "Planned tag transform (`{}`): {affected_count} affected, {unchanged_count} unchanged, {skipped_count} with skipped actions.",
        ticket.plan_id
    );
    let output = TransformTagsOutput {
        dry_run: true,
        plan_id: Some(ticket.plan_id),
        expires_at: Some(ticket.expires_at),
        affected_count,
        unchanged_count,
        skipped_count,
        diffs,
        warnings,
        execution: None,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_rename_from_tags(
    ctx: &ToolContext<'_>,
    input: RenameFromTagsInput,
) -> Result<CallToolResult, McpToolError> {
    if !input.dry_run {
        return Err(McpToolError::plan_required(
            "rename operations always require two-phase commit (`dry_run: true` -> `nomayeah_apply_plan`)",
        ));
    }
    if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.paths.len()
            ),
            "Provide between 1 and 1000 audio file paths.",
        ));
    }

    let mut clean_paths = Vec::with_capacity(input.paths.len());
    for p in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(p, false)?;
        clean_paths.push(clean);
    }

    let plan = plan_rename_from_tags(
        &clean_paths,
        &input.pattern,
        input.conflict_policy,
        &input.sanitize_char,
    )
    .map_err(McpToolError::from)?;

    let renames: Vec<PlannedRenameDto> = plan
        .items
        .iter()
        .map(|item| PlannedRenameDto {
            from: item.from.clone(),
            to: item.to.clone(),
            collision: item.collision,
            unchanged: item.unchanged,
            is_case_only: item.is_case_only,
            sanitized_notes: item.sanitized_notes.clone(),
            error: item.error.clone(),
        })
        .collect();
    let rename_count = plan.rename_count;
    let unchanged_count = plan.unchanged_count;
    let conflict_count = plan.conflict_count;
    let errors = plan.errors.clone();

    let (plan_id, expires_at) = if conflict_count == 0 {
        let ticket = ctx.plans.insert(StoredPlan::Rename { plan });
        (Some(ticket.plan_id), Some(ticket.expires_at))
    } else {
        (None, None)
    };

    let summary = match &plan_id {
        Some(id) => format!(
            "Planned rename (`{id}`): {rename_count} file(s) to rename, {unchanged_count} unchanged."
        ),
        None => format!(
            "Rename plan has {conflict_count} conflict(s); no `plan_id` issued. Resolve conflicts or pass `conflict_policy: \"number\"`."
        ),
    };
    let output = RenameFromTagsOutput {
        plan_id,
        expires_at,
        rename_count,
        unchanged_count,
        conflict_count,
        renames,
        errors,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

// =========================================================================
// 3. Artwork manipulation handlers
// =========================================================================

fn handle_set_artwork(
    ctx: &ToolContext<'_>,
    input: SetArtworkInput,
) -> Result<CallToolResult, McpToolError> {
    if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.paths.len()
            ),
            "Provide between 1 and 1000 audio file paths.",
        ));
    }

    let mut clean_paths = Vec::with_capacity(input.paths.len());
    for p in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(p, false)?;
        clean_paths.push(clean);
    }

    if let ArtworkSourceInput::Path { path } = &input.source {
        let _ = ctx.guard.validate_artwork_file(path)?;
    }

    let image_input = input.source.to_image_input();
    let effective_picture_type = match input.mode {
        SetArtworkMode::ReplaceFront => crate::metadata::PictureKind::CoverFront,
        SetArtworkMode::Add | SetArtworkMode::ReplaceAll => input.picture_type,
    };

    let (slot, c2pa_note) = prepare_picture_slot(
        effective_picture_type,
        input.description.clone(),
        &image_input,
        input.optimize.as_ref(),
        input.strip_c2pa,
    )
    .map_err(McpToolError::from)?;

    let resolved_image = ResolvedImageInfo {
        width: slot.width,
        height: slot.height,
        mime_type: slot.mime_type.clone(),
        byte_len: slot.byte_len,
        sha256: slot.sha256.clone(),
        c2pa_stripped: c2pa_note.is_some(),
    };

    let processed_input = ImageInput::Bytes {
        bytes: slot.raw_bytes.unwrap_or_default(),
        mime_type: Some(slot.mime_type.clone()),
    };

    let picture_patch = match input.mode {
        SetArtworkMode::ReplaceFront => PicturePatch::ReplaceFront {
            image: processed_input,
            optimize: None,
        },
        SetArtworkMode::Add => PicturePatch::Add {
            picture_type: effective_picture_type,
            description: input.description.clone(),
            image: processed_input,
            optimize: None,
        },
        SetArtworkMode::ReplaceAll => PicturePatch::ReplaceAll {
            picture_type: effective_picture_type,
            description: input.description.clone(),
            image: processed_input,
            optimize: None,
        },
    };

    let patch = TagPatch {
        pictures: picture_patch,
        ..TagPatch::default()
    };

    let targets: Vec<EditTarget> = clean_paths
        .iter()
        .enumerate()
        .map(|(i, p)| EditTarget {
            path: p.clone(),
            patch: patch.clone(),
            expected_revision: if i == 0 && clean_paths.len() == 1 {
                input.expected_revision.clone()
            } else {
                None
            },
            rename_to: None,
            force_rewrite: false,
        })
        .collect();

    let mut options = BatchEditOptions::default();
    options.write.strip_c2pa = input.strip_c2pa;

    let plan = plan_batch_edit(&targets, &options).map_err(McpToolError::from)?;
    let diffs: Vec<FileDiff> = plan
        .items
        .iter()
        .map(|item| {
            let mut d = item.diff.clone();
            if let Some(loc) = c2pa_note {
                let tag = format!("new_picture:{loc}");
                if !d.c2pa_removals.contains(&tag) {
                    d.c2pa_removals.push(tag);
                }
            }
            d
        })
        .collect();
    let affected_count = plan.affected_count;
    let unchanged_count = plan.unchanged_count;
    let warnings = plan.warnings.clone();

    if !input.dry_run {
        if clean_paths.len() != 1
            || input.expected_revision.is_none()
            || input.mode == SetArtworkMode::ReplaceAll
        {
            return Err(McpToolError::plan_required(
                "setting artwork on multiple files, without `expected_revision`, or with `replace_all` requires `dry_run: true` and `nomayeah_apply_plan`",
            ));
        }
        let journal = UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
        let exec = apply_batch_edit(&plan, Some(&journal), Some("MCP set artwork"))
            .map_err(McpToolError::from)?;
        let summary = format!(
            "Applied cover artwork ({} {} bytes) to {} file(s).",
            resolved_image.mime_type, resolved_image.byte_len, exec.succeeded
        );
        let output = SetArtworkOutput {
            dry_run: false,
            plan_id: None,
            expires_at: None,
            resolved_image,
            affected_count,
            unchanged_count,
            diffs,
            warnings,
            execution: Some(exec),
        };
        return build_success(&output, input.response_format, summary, Vec::new());
    }

    let ticket = ctx.plans.insert(StoredPlan::Edit {
        summary: format!("MCP set artwork ({affected_count} file(s))"),
        plan,
    });
    let summary = format!(
        "Planned cover artwork update (`{}`): {} bytes ({}), {affected_count} file(s) affected.",
        ticket.plan_id, resolved_image.byte_len, resolved_image.mime_type
    );
    let output = SetArtworkOutput {
        dry_run: true,
        plan_id: Some(ticket.plan_id),
        expires_at: Some(ticket.expires_at),
        resolved_image,
        affected_count,
        unchanged_count,
        diffs,
        warnings,
        execution: None,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_remove_artwork(
    ctx: &ToolContext<'_>,
    input: RemoveArtworkInput,
) -> Result<CallToolResult, McpToolError> {
    if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.paths.len()
            ),
            "Provide between 1 and 1000 audio file paths.",
        ));
    }

    let has_indices = input.indices.as_ref().is_some_and(|v| !v.is_empty());
    let has_types = input.picture_types.as_ref().is_some_and(|v| !v.is_empty());
    let selector_count = usize::from(input.all) + usize::from(has_indices) + usize::from(has_types);
    if selector_count != 1 {
        return Err(McpToolError::invalid_argument(
            "specify exactly one of `all: true`, non-empty `indices`, or non-empty `picture_types`",
            "Pass `all: true`, `indices: [0]`, or `picture_types: [\"cover_front\"]`.",
        ));
    }

    let picture_patch = if input.all {
        PicturePatch::ClearAll
    } else if let Some(indices) = input.indices {
        PicturePatch::RemoveIndices { indices }
    } else if let Some(picture_types) = input.picture_types {
        PicturePatch::RemoveTypes { picture_types }
    } else {
        unreachable!("selector_count == 1 checked above")
    };

    let mut clean_paths = Vec::with_capacity(input.paths.len());
    for p in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(p, false)?;
        clean_paths.push(clean);
    }

    let patch = TagPatch {
        pictures: picture_patch,
        ..TagPatch::default()
    };
    let targets: Vec<EditTarget> = clean_paths
        .iter()
        .enumerate()
        .map(|(i, p)| EditTarget {
            path: p.clone(),
            patch: patch.clone(),
            expected_revision: if i == 0 && clean_paths.len() == 1 {
                input.expected_revision.clone()
            } else {
                None
            },
            rename_to: None,
            force_rewrite: false,
        })
        .collect();

    let plan =
        plan_batch_edit(&targets, &BatchEditOptions::default()).map_err(McpToolError::from)?;
    let diffs: Vec<FileDiff> = plan.items.iter().map(|i| i.diff.clone()).collect();
    let affected_count = plan.affected_count;
    let unchanged_count = plan.unchanged_count;
    let warnings = plan.warnings.clone();

    if !input.dry_run {
        let clears_all = input.all
            || plan.items.first().is_some_and(|item| {
                !item.before_metadata.pictures.is_empty() && item.after_metadata.pictures.is_empty()
            });
        if clears_all || clean_paths.len() != 1 || input.expected_revision.is_none() {
            return Err(McpToolError::plan_required(
                "removing all artwork, multi-file artwork removal, or missing `expected_revision` requires `dry_run: true` and `nomayeah_apply_plan`",
            ));
        }

        let journal = UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
        let exec = apply_batch_edit(&plan, Some(&journal), Some("MCP remove artwork"))
            .map_err(McpToolError::from)?;
        let summary = format!("Removed artwork from {} file(s).", exec.succeeded);
        let output = RemoveArtworkOutput {
            dry_run: false,
            plan_id: None,
            expires_at: None,
            affected_count,
            unchanged_count,
            diffs,
            warnings,
            execution: Some(exec),
        };
        return build_success(&output, input.response_format, summary, Vec::new());
    }

    let ticket = ctx.plans.insert(StoredPlan::Edit {
        summary: format!("MCP remove artwork ({affected_count} file(s))"),
        plan,
    });
    let summary = format!(
        "Planned artwork removal (`{}`): {affected_count} affected, {unchanged_count} unchanged.",
        ticket.plan_id
    );
    let output = RemoveArtworkOutput {
        dry_run: true,
        plan_id: Some(ticket.plan_id),
        expires_at: Some(ticket.expires_at),
        affected_count,
        unchanged_count,
        diffs,
        warnings,
        execution: None,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_optimize_artwork(
    ctx: &ToolContext<'_>,
    input: OptimizeArtworkInput,
) -> Result<CallToolResult, McpToolError> {
    if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.paths.len()
            ),
            "Provide between 1 and 1000 audio file paths.",
        ));
    }
    if let Some(dim) = input.max_dimension {
        if dim == 0 || dim > MAX_ARTWORK_DIMENSION {
            return Err(McpToolError::invalid_argument(
                format!("max_dimension ({dim}) must be in 1..={MAX_ARTWORK_DIMENSION}"),
                "Pass a positive max_dimension up to 16384.",
            ));
        }
    }
    if let Some(q) = input.jpeg_quality {
        if !(1..=100).contains(&q) {
            return Err(McpToolError::invalid_argument(
                format!("jpeg_quality ({q}) must be in 1..=100"),
                "Pass jpeg_quality between 1 and 100.",
            ));
        }
    }

    let mut clean_paths = Vec::with_capacity(input.paths.len());
    for p in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(p, false)?;
        clean_paths.push(clean);
    }

    let spec = ArtworkOptimizeSpec {
        max_dimension: input.max_dimension,
        square_mode: input.square_mode,
        target_format: input.target_format,
        jpeg_quality: input.jpeg_quality,
        strip_c2pa: input.strip_c2pa,
    };
    let patch = TagPatch {
        pictures: PicturePatch::OptimizeExisting { optimize: spec },
        ..TagPatch::default()
    };

    let targets: Vec<EditTarget> = clean_paths
        .iter()
        .enumerate()
        .map(|(i, p)| EditTarget {
            path: p.clone(),
            patch: patch.clone(),
            expected_revision: if i == 0 && clean_paths.len() == 1 {
                input.expected_revision.clone()
            } else {
                None
            },
            rename_to: None,
            force_rewrite: false,
        })
        .collect();

    let mut options = BatchEditOptions::default();
    options.write.strip_c2pa = input.strip_c2pa;

    let plan = plan_batch_edit(&targets, &options).map_err(McpToolError::from)?;

    let total_before_bytes: usize = plan
        .items
        .iter()
        .flat_map(|item| item.before_metadata.pictures.iter())
        .map(|p| p.byte_len)
        .sum();
    let total_after_bytes: usize = plan
        .items
        .iter()
        .flat_map(|item| item.after_metadata.pictures.iter())
        .map(|p| p.byte_len)
        .sum();
    let diffs: Vec<FileDiff> = plan.items.iter().map(|i| i.diff.clone()).collect();
    let affected_count = plan.affected_count;
    let unchanged_count = plan.unchanged_count;
    let warnings = plan.warnings.clone();

    if !input.dry_run {
        if clean_paths.len() != 1 || input.expected_revision.is_none() {
            return Err(McpToolError::plan_required(
                "multi-file artwork optimization or missing `expected_revision` requires `dry_run: true` and `nomayeah_apply_plan`",
            ));
        }
        let journal = UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
        let exec = apply_batch_edit(&plan, Some(&journal), Some("MCP optimize artwork"))
            .map_err(McpToolError::from)?;
        let summary = format!(
            "Optimized artwork in {} file(s): {total_before_bytes} B -> {total_after_bytes} B.",
            exec.succeeded
        );
        let output = OptimizeArtworkOutput {
            dry_run: false,
            plan_id: None,
            expires_at: None,
            total_before_bytes,
            total_after_bytes,
            affected_count,
            unchanged_count,
            diffs,
            warnings,
            execution: Some(exec),
        };
        return build_success(&output, input.response_format, summary, Vec::new());
    }

    let ticket = ctx.plans.insert(StoredPlan::Edit {
        summary: format!("MCP optimize artwork ({affected_count} file(s))"),
        plan,
    });
    let summary = format!(
        "Planned artwork optimization (`{}`): {total_before_bytes} B -> {total_after_bytes} B across {affected_count} affected file(s).",
        ticket.plan_id
    );
    let output = OptimizeArtworkOutput {
        dry_run: true,
        plan_id: Some(ticket.plan_id),
        expires_at: Some(ticket.expires_at),
        total_before_bytes,
        total_after_bytes,
        affected_count,
        unchanged_count,
        diffs,
        warnings,
        execution: None,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_extract_artwork(
    ctx: &ToolContext<'_>,
    input: ExtractArtworkInput,
) -> Result<CallToolResult, McpToolError> {
    if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "paths length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.paths.len()
            ),
            "Provide between 1 and 1000 audio file paths.",
        ));
    }

    let mut clean_paths = Vec::with_capacity(input.paths.len());
    for p in &input.paths {
        let (clean, _fmt) = ctx.guard.validate_audio_file(p, false)?;
        clean_paths.push(clean);
    }

    let output_dir = match &input.output_dir {
        Some(dir) => Some(ctx.guard.validate_output_dir(dir)?),
        None => None,
    };

    let options = ExtractArtworkOptions {
        output_dir,
        filename_template: input.filename_template,
        picture_index: input.picture_index,
        deduplicate_by_sha256: input.deduplicate_by_sha256,
        strip_c2pa: input.strip_c2pa,
        dry_run: input.dry_run,
        sanitize_replacement: "_".to_owned(),
    };
    let result = extract_artwork(&clean_paths, &options).map_err(McpToolError::from)?;
    let summary = format!(
        "{} {} artwork file(s) ({} skipped, {} error(s)).",
        if input.dry_run {
            "Planned extraction of"
        } else {
            "Extracted"
        },
        result.extracted.len(),
        result.skipped.len(),
        result.errors.len()
    );
    let output = ExtractArtworkOutput {
        dry_run: input.dry_run,
        extracted: result.extracted,
        skipped: result.skipped,
        errors: result.errors,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

// =========================================================================
// 4. Conversion & silence normalization handlers
// =========================================================================

fn handle_plan_convert(
    ctx: &ToolContext<'_>,
    input: PlanConvertInput,
) -> Result<CallToolResult, McpToolError> {
    let response_format = input.response_format;
    let plan = build_convert_batch_plan(ctx.guard, input)?;
    let jobs: Vec<PlannedConvertJobDto> = plan
        .jobs
        .iter()
        .map(|item| PlannedConvertJobDto {
            input: item.job.input.clone(),
            output: item.job.output.clone(),
            format: output_format_to_name(item.job.format),
            metadata_diff: item.metadata_diff.clone(),
            warnings: item.warnings.clone(),
        })
        .collect();
    let warnings = plan.warnings.clone();
    let job_count = jobs.len();

    let ticket = ctx.plans.insert(StoredPlan::Convert { plan });
    let summary = format!(
        "Planned conversion (`{}`): {job_count} output job(s). Call `nomayeah_apply_plan` or `nomayeah_convert_audio` with this `plan_id`.",
        ticket.plan_id
    );
    let output = PlanConvertOutput {
        plan_id: ticket.plan_id,
        expires_at: ticket.expires_at,
        jobs,
        warnings,
    };
    build_success(&output, response_format, summary, Vec::new())
}

fn handle_convert_audio(
    ctx: &ToolContext<'_>,
    input: ConvertAudioInput,
) -> Result<CallToolResult, McpToolError> {
    let response_format = input.response_format;
    let on_error = input.on_error;

    let plan = if let Some(plan_id) = input.plan_id {
        match ctx.plans.take(&plan_id) {
            Ok(StoredPlan::Convert { plan }) => plan,
            Ok(other) => {
                return Err(McpToolError::invalid_argument(
                    format!(
                        "plan `{plan_id}` is a `{}` plan, not a `convert` plan",
                        other.kind()
                    ),
                    "Use `nomayeah_apply_plan` for non-conversion plans or call `nomayeah_plan_convert` for a conversion plan.",
                ));
            }
            Err(lookup) => return Err(plan_lookup_to_error(&plan_id, lookup)),
        }
    } else {
        let Some(inputs) = input.inputs else {
            return Err(McpToolError::invalid_argument(
                "provide either `plan_id` or `inputs` + `formats`",
                "Pass `plan_id` from `nomayeah_plan_convert` or pass `inputs` and `formats` directly.",
            ));
        };
        let Some(formats) = input.formats else {
            return Err(McpToolError::invalid_argument(
                "`formats` is required when calling `nomayeah_convert_audio` without `plan_id`",
                "Provide one or more output formats (`wav`, `mp3`, `ogg`, `flac`).",
            ));
        };
        let plan_input = PlanConvertInput {
            inputs,
            formats,
            append_suffix: input.append_suffix,
            filename_template: input.filename_template,
            sanitize_char: input.sanitize_char,
            normalize: input.normalize,
            mp3: input.mp3,
            ogg: input.ogg,
            wav_tag_policy: input.wav_tag_policy,
            id3v2_version: input.id3v2_version,
            copy_metadata: input.copy_metadata,
            keep_c2pa: input.keep_c2pa,
            metadata_patch: input.metadata_patch,
            per_file_patches: input.per_file_patches,
            transform_actions: input.transform_actions,
            response_format,
        };
        build_convert_batch_plan(ctx.guard, plan_input)?
    };

    let output = execute_convert_batch_plan(ctx.guard, plan, on_error)?;
    let summary = format!(
        "Converted {}/{} job(s) ({} failed).",
        output.succeeded, output.total, output.failed
    );
    build_success(&output, response_format, summary, Vec::new())
}

fn build_convert_batch_plan(
    guard: &PathGuard,
    input: PlanConvertInput,
) -> Result<ConvertBatchPlan, McpToolError> {
    if input.inputs.is_empty() || input.inputs.len() > MAX_BATCH_FILES {
        return Err(McpToolError::invalid_argument(
            format!(
                "inputs length ({}) must be in 1..={MAX_BATCH_FILES}",
                input.inputs.len()
            ),
            "Provide between 1 and 1000 WAV input paths.",
        ));
    }
    if input.formats.is_empty() {
        return Err(McpToolError::invalid_argument(
            "`formats` must contain at least one output format",
            "Specify one or more of: `wav`, `mp3`, `ogg`, `flac`.",
        ));
    }

    // Deduplicate formats preserving order.
    let mut unique_formats = Vec::new();
    for fmt in input.formats {
        if !unique_formats.contains(&fmt) {
            unique_formats.push(fmt);
        }
    }

    let mut clean_inputs = Vec::with_capacity(input.inputs.len());
    let mut input_revisions = Vec::with_capacity(input.inputs.len());
    for p in &input.inputs {
        let (clean, _wav) = guard.validate_audio_file(p, true)?;
        let rev = FileRevision::from_path(&clean).map_err(McpToolError::from)?;
        clean_inputs.push(clean);
        input_revisions.push(rev);
    }

    if let Some(patch) = &input.metadata_patch {
        guard.validate_tag_patch_paths(patch)?;
    }
    for patch in input.per_file_patches.values() {
        guard.validate_tag_patch_paths(patch)?;
    }

    let normalize_cfg = input.normalize.to_config().map_err(McpToolError::from)?;
    let mp3_mode = input.mp3.to_bitrate_mode().map_err(McpToolError::from)?;
    let ogg_format = input.ogg.to_output_format().map_err(McpToolError::from)?;
    let filename_template = input
        .filename_template
        .as_deref()
        .map(Template::parse)
        .transpose()
        .map_err(McpToolError::from)?;

    let output_meta_options = OutputMetadataOptions {
        wav_tag_policy: input.wav_tag_policy,
        id3v2_version: input.id3v2_version,
        ogg_metadata_mode: input.ogg.metadata_mode,
    };

    // Map per_file_patches keys by Windows case-insensitive path key so `/` vs `\` matches cleanly.
    let mut matched_override_keys = HashSet::new();
    let per_file_overrides: Vec<Option<TagPatch>> = clean_inputs
        .iter()
        .map(|p| {
            let key = windows_path_key(p);
            input.per_file_patches.iter().find_map(|(raw_k, patch)| {
                let k = windows_path_key(Path::new(raw_k));
                if k == key {
                    matched_override_keys.insert(raw_k.clone());
                    Some(patch.clone())
                } else {
                    None
                }
            })
        })
        .collect();

    let mut global_warnings = Vec::new();
    for raw_k in input.per_file_patches.keys() {
        if !matched_override_keys.contains(raw_k) {
            global_warnings.push(format!(
                "per_file_patches key `{raw_k}` did not match any input WAV path"
            ));
        }
    }

    let mut jobs = Vec::new();
    for fmt_name in unique_formats {
        let kind = fmt_name.to_output_format_kind();
        let planned_meta = plan_conversion_metadata(
            &clean_inputs,
            kind,
            input.copy_metadata,
            input.keep_c2pa,
            &input.transform_actions,
            input.metadata_patch.as_ref(),
            &per_file_overrides,
            &output_meta_options,
        )
        .map_err(McpToolError::from)?;

        let resolved_metas: Vec<TrackMetadata> = planned_meta
            .iter()
            .map(|p| p.resolved_metadata.clone())
            .collect();

        let planned_outputs = plan_outputs_with_template(
            &clean_inputs,
            kind,
            input.append_suffix,
            filename_template.as_ref(),
            Some(&resolved_metas),
            &input.sanitize_char,
        )
        .map_err(McpToolError::from)?;

        let output_format = match fmt_name {
            ConvertFormatName::Wav => OutputFormat::Wav,
            ConvertFormatName::Mp3 => OutputFormat::Mp3(mp3_mode),
            ConvertFormatName::Ogg => ogg_format,
            ConvertFormatName::Flac => OutputFormat::Flac,
        };

        for ((out, meta), rev) in planned_outputs
            .into_iter()
            .zip(planned_meta)
            .zip(input_revisions.iter())
        {
            global_warnings.extend(meta.warnings.iter().cloned());
            jobs.push(PlannedConvertItem {
                job: ConvertJob {
                    input: out.input,
                    output: out.output,
                    normalize: normalize_cfg,
                    format: output_format,
                    copy_metadata: input.copy_metadata,
                    keep_c2pa: input.keep_c2pa,
                    metadata_patch: meta.effective_patch,
                    metadata_options: output_meta_options,
                },
                expected_input_revision: rev.clone(),
                metadata_diff: meta.diff,
                warnings: meta.warnings,
            });
        }
    }

    Ok(ConvertBatchPlan {
        jobs,
        warnings: global_warnings,
    })
}

fn execute_convert_batch_plan(
    guard: &PathGuard,
    plan: ConvertBatchPlan,
    on_error: OnErrorPolicy,
) -> Result<ConvertAudioOutput, McpToolError> {
    let total = plan.jobs.len();
    let mut reports = Vec::new();
    let mut errors = Vec::new();
    let mut source_cache = crate::pipeline::convert::SourceCache::default();

    for (idx, item) in plan.jobs.iter().enumerate() {
        if let Err(err) = guard
            .validate_audio_file(&item.job.input, true)
            .and_then(|_| guard.validate_file_or_parent_in_roots(&item.job.output))
            .and_then(|_| {
                if let Some(patch) = &item.job.metadata_patch {
                    guard.validate_tag_patch_paths(patch)?;
                }
                Ok(())
            })
        {
            errors.push(err);
            if on_error == OnErrorPolicy::Stop {
                break;
            }
            continue;
        }

        // Verify source WAV has not been modified since planning.
        match FileRevision::from_path(&item.job.input) {
            Ok(actual) if actual != item.expected_input_revision => {
                errors.push(McpToolError::from(AppError::StaleFile {
                    path: item.job.input.clone(),
                    detail: "source WAV was modified externally after conversion planning".into(),
                }));
                if on_error == OnErrorPolicy::Stop {
                    break;
                }
                continue;
            }
            Err(err) => {
                errors.push(McpToolError::from(err));
                if on_error == OnErrorPolicy::Stop {
                    break;
                }
                continue;
            }
            Ok(_) => {}
        }

        let retain_for_next = plan.jobs.get(idx + 1).is_some_and(|next| {
            crate::pipeline::convert::SourceCache::jobs_share_source(&item.job, &next.job)
        });
        match source_cache.convert_with_hint(&item.job, retain_for_next) {
            Ok(report) => reports.push(report),
            Err(err) => {
                errors.push(McpToolError::from(err));
                if on_error == OnErrorPolicy::Stop {
                    break;
                }
            }
        }
    }

    Ok(ConvertAudioOutput {
        succeeded: reports.len(),
        failed: errors.len(),
        total,
        reports,
        errors,
    })
}

const fn output_format_to_name(format: OutputFormat) -> ConvertFormatName {
    match format {
        OutputFormat::Wav => ConvertFormatName::Wav,
        OutputFormat::Mp3(_) => ConvertFormatName::Mp3,
        OutputFormat::Ogg { .. } => ConvertFormatName::Ogg,
        OutputFormat::Flac => ConvertFormatName::Flac,
    }
}

// =========================================================================
// 5. Plan commit, history, undo & preset handlers
// =========================================================================

fn handle_apply_plan(
    ctx: &ToolContext<'_>,
    input: ApplyPlanInput,
) -> Result<CallToolResult, McpToolError> {
    let stored = ctx
        .plans
        .take(&input.plan_id)
        .map_err(|lookup| plan_lookup_to_error(&input.plan_id, lookup))?;

    let kind = stored.kind().to_owned();

    let output = match stored {
        StoredPlan::Edit { summary, mut plan } => {
            for item in &plan.items {
                let _ = ctx.guard.validate_audio_file(&item.path, false)?;
                if let Some(dest) = &item.rename_to {
                    ctx.guard.validate_file_or_parent_in_roots(dest)?;
                }
            }
            plan.options.on_error = input.on_error;
            let journal =
                UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
            let exec = apply_batch_edit(&plan, Some(&journal), Some(&summary))
                .map_err(McpToolError::from)?;
            ApplyPlanOutput {
                kind,
                batch_id: exec.batch_id,
                succeeded: exec.succeeded,
                failed: exec.failed,
                unchanged: exec.unchanged,
                undoable: exec.undoable,
                results: exec.results,
                convert_reports: Vec::new(),
                errors: exec
                    .errors
                    .iter()
                    .map(batch_item_error_to_tool_error)
                    .collect(),
            }
        }
        StoredPlan::Rename { plan } => {
            for item in &plan.items {
                let _ = ctx.guard.validate_audio_file(&item.from, false)?;
                ctx.guard.validate_file_or_parent_in_roots(&item.to)?;
            }
            let journal =
                UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
            let exec = apply_rename_plan(&plan, input.on_error, Some(&journal))
                .map_err(McpToolError::from)?;
            ApplyPlanOutput {
                kind,
                batch_id: exec.batch_id,
                succeeded: exec.succeeded,
                failed: exec.failed,
                unchanged: exec.unchanged,
                undoable: exec.undoable,
                results: exec.results,
                convert_reports: Vec::new(),
                errors: exec
                    .errors
                    .iter()
                    .map(batch_item_error_to_tool_error)
                    .collect(),
            }
        }
        StoredPlan::Convert { plan } => {
            let res = execute_convert_batch_plan(ctx.guard, plan, input.on_error)?;
            ApplyPlanOutput {
                kind,
                batch_id: None,
                succeeded: res.succeeded,
                failed: res.failed,
                unchanged: 0,
                undoable: false,
                results: Vec::new(),
                convert_reports: res.reports,
                errors: res.errors,
            }
        }
        StoredPlan::Undo { batch_id, .. } => {
            let journal =
                UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
            validate_undo_batch_paths(ctx.guard, &journal, &batch_id)?;
            let res = journal
                .undo_batch(&batch_id, input.on_error)
                .map_err(McpToolError::from)?;
            ApplyPlanOutput {
                kind,
                batch_id: Some(res.batch_id),
                succeeded: res.restored_count,
                failed: res.failed_count,
                unchanged: 0,
                undoable: false,
                results: Vec::new(),
                convert_reports: Vec::new(),
                errors: res
                    .errors
                    .iter()
                    .map(batch_item_error_to_tool_error)
                    .collect(),
            }
        }
    };

    let summary = format!(
        "Applied `{}` plan: {} succeeded, {} failed, {} unchanged (batch_id={}, undoable={}).",
        output.kind,
        output.succeeded,
        output.failed,
        output.unchanged,
        output.batch_id.as_deref().unwrap_or("none"),
        output.undoable
    );
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_list_history(
    ctx: &ToolContext<'_>,
    input: ListHistoryInput,
) -> Result<CallToolResult, McpToolError> {
    if input.limit == 0 || input.limit > MAX_HISTORY_LIMIT {
        return Err(McpToolError::invalid_argument(
            format!("limit ({}) must be in 1..={MAX_HISTORY_LIMIT}", input.limit),
            "Pass a limit between 1 and 100.",
        ));
    }

    let batches = list_history_dtos(ctx.undo_dir, input.limit as usize)?;
    let summary = format!("Found {} direct-edit batch record(s).", batches.len());
    let output = ListHistoryOutput { batches };
    build_success(&output, input.response_format, summary, Vec::new())
}

/// Shared helper used by both `nomayeah_list_history` and the `nomayeah://history` resource.
/// Avoids creating directories on disk when the undo folder does not exist yet (safe in `--read-only`).
pub fn list_history_dtos(
    undo_dir: &Path,
    limit: usize,
) -> Result<Vec<HistoryBatchDto>, McpToolError> {
    if !undo_dir.exists() {
        return Ok(Vec::new());
    }
    let journal = UndoJournal::open(undo_dir.to_path_buf()).map_err(McpToolError::from)?;
    let summaries = journal.list_batches(limit).map_err(McpToolError::from)?;
    Ok(summaries
        .into_iter()
        .map(|s| HistoryBatchDto {
            batch_id: s.batch_id,
            created_at: format_unix_ms_rfc3339(s.created_at_unix_ms),
            created_at_unix_ms: s.created_at_unix_ms,
            summary: s.summary,
            file_count: s.file_count,
            undoable: s.undoable,
            undone: s.undone,
        })
        .collect())
}

fn handle_undo_batch(
    ctx: &ToolContext<'_>,
    input: UndoBatchInput,
) -> Result<CallToolResult, McpToolError> {
    let journal = UndoJournal::open(ctx.undo_dir.to_path_buf()).map_err(McpToolError::from)?;
    validate_undo_batch_paths(ctx.guard, &journal, &input.batch_id)?;

    if input.dry_run {
        let plan = journal
            .plan_undo(&input.batch_id)
            .map_err(McpToolError::from)?;
        let errors: Vec<BatchItemError> =
            plan.items.iter().filter_map(|i| i.error.clone()).collect();
        let restorable = plan.restorable_count;
        let blocked = plan.blocked_count;

        let ticket = ctx.plans.insert(StoredPlan::Undo {
            batch_id: input.batch_id.clone(),
            plan: plan.clone(),
        });
        let summary = format!(
            "Planned undo for `{}` (`{}`): {restorable} restorable, {blocked} blocked.",
            input.batch_id, ticket.plan_id
        );
        let output = UndoBatchOutput {
            batch_id: input.batch_id,
            dry_run: true,
            plan_id: Some(ticket.plan_id),
            expires_at: Some(ticket.expires_at),
            plan: Some(plan),
            restored_count: None,
            failed_count: None,
            fully_undone: None,
            errors,
        };
        return build_success(&output, input.response_format, summary, Vec::new());
    }

    let exec = journal
        .undo_batch(&input.batch_id, input.on_error)
        .map_err(McpToolError::from)?;
    let summary = format!(
        "Undid batch `{}`: {} restored, {} failed (fully_undone={}).",
        exec.batch_id, exec.restored_count, exec.failed_count, exec.fully_undone
    );
    let output = UndoBatchOutput {
        batch_id: exec.batch_id,
        dry_run: false,
        plan_id: None,
        expires_at: None,
        plan: None,
        restored_count: Some(exec.restored_count),
        failed_count: Some(exec.failed_count),
        fully_undone: Some(exec.fully_undone),
        errors: exec.errors,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn validate_undo_batch_paths(
    guard: &PathGuard,
    journal: &UndoJournal,
    batch_id: &str,
) -> Result<(), McpToolError> {
    let record = journal.load_batch(batch_id).map_err(McpToolError::from)?;
    for entry in &record.entries {
        if entry.undone {
            continue;
        }
        guard.validate_file_or_parent_in_roots(&entry.after_path)?;
        guard.validate_file_or_parent_in_roots(&entry.before_path)?;
    }
    Ok(())
}

fn handle_list_presets(
    ctx: &ToolContext<'_>,
    input: ListPresetsInput,
) -> Result<CallToolResult, McpToolError> {
    let presets = ctx.presets.list(input.kind).map_err(McpToolError::from)?;
    let summary = format!("Found {} preset(s).", presets.len());
    let output = ListPresetsOutput { presets };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_save_preset(
    ctx: &ToolContext<'_>,
    input: SavePresetInput,
) -> Result<CallToolResult, McpToolError> {
    let preset = ctx
        .presets
        .save(
            &input.name,
            input.kind,
            input.description,
            input.payload,
            input.overwrite,
        )
        .map_err(McpToolError::from)?;
    let summary = format!("Saved `{}` preset `{}`.", preset.kind.as_str(), preset.name);
    let output = SavePresetOutput {
        name: preset.name.clone(),
        kind: preset.kind,
        saved: true,
        preset,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

fn handle_delete_preset(
    ctx: &ToolContext<'_>,
    input: DeletePresetInput,
) -> Result<CallToolResult, McpToolError> {
    let deleted_name = ctx
        .presets
        .delete(&input.name)
        .map_err(McpToolError::from)?;
    let summary = format!("Deleted preset `{deleted_name}`.");
    let output = DeletePresetOutput {
        name: deleted_name,
        deleted: true,
    };
    build_success(&output, input.response_format, summary, Vec::new())
}

// =========================================================================
// Helpers
// =========================================================================

fn plan_lookup_to_error(plan_id: &str, lookup: PlanLookupError) -> McpToolError {
    match lookup {
        PlanLookupError::Expired => McpToolError::plan_expired(plan_id),
        PlanLookupError::Consumed => {
            McpToolError::plan_not_found(plan_id, "plan was already applied (one-time token)")
        }
        PlanLookupError::NotFound => McpToolError::plan_not_found(plan_id, "unknown plan_id"),
    }
}

fn batch_item_error_to_tool_error(err: &BatchItemError) -> ToolItemError {
    McpToolError::new(
        err.code.clone(),
        err.stage.clone(),
        err.path.clone(),
        err.detail.clone(),
        err.retryable,
        super::guard::suggestion_for_code(&err.code),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_all_18_nomayeah_tools_with_schemas_and_annotations() {
        let all = list_tools(false);
        assert_eq!(
            all.len(),
            18,
            "expected all 18 MCP tools per design doc §5.5"
        );

        let mut names = HashSet::new();
        for tool in &all {
            assert!(
                tool.name.starts_with("nomayeah_"),
                "tool `{}` must use `nomayeah_` prefix (§8 #1)",
                tool.name
            );
            assert!(names.insert(tool.name.to_string()), "duplicate tool name");
            assert_eq!(
                tool.input_schema.get("type").and_then(|v| v.as_str()),
                Some("object"),
                "tool `{}` inputSchema must have root type object",
                tool.name
            );
            assert!(
                tool.output_schema.is_some(),
                "tool `{}` must declare outputSchema",
                tool.name
            );
            let ann = tool
                .annotations
                .as_ref()
                .expect("every tool must declare ToolAnnotations");
            assert_eq!(ann.open_world_hint, Some(false));
            assert!(ann.read_only_hint.is_some());
            assert!(ann.destructive_hint.is_some());
            assert!(ann.idempotent_hint.is_some());
        }

        let ro = list_tools(true);
        assert_eq!(
            ro.len(),
            6,
            "read-only mode must expose only the 6 read-only tools"
        );
        for tool in &ro {
            assert_eq!(
                tool.annotations.as_ref().and_then(|a| a.read_only_hint),
                Some(true),
                "read-only mode leaked mutating tool `{}`",
                tool.name
            );
        }
    }
}
