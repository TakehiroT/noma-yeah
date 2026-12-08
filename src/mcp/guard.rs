//! MCP authorization and path-safety guard (design doc §5.2 & §5.6):
//!
//! - Fail-closed workspace allowlist roots (`--allow-dir`, `NOMAYEAH_ALLOWED_DIRS`,
//!   and optional MCP client `roots/list` when `--accept-client-roots` is set).
//! - Strict path validation on every file/directory argument: absolute paths only,
//!   `validate_safe_path`, ancestor symlink/NTFS reparse-point rejection, canonical
//!   root containment check, and audio/artwork extension whitelists.
//! - Read-only mode (`--read-only`) double defense (omitted from `tools/list` AND
//!   rejected on direct invocation with `read_only_mode`).
//! - Structured tool error model matching design doc §5.6.

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{AppError, ProcessingError};
use crate::metadata::model::{AudioFormat, ImageInput, PicturePatch, TagPatch};
use crate::pipeline::plan::{
    is_existing_real_or_trusted_dir, is_reparse_or_symlink, validate_artwork_path,
    validate_directory_chain, validate_safe_path,
};

/// Environment variable specifying `;`-separated (Windows) / `:`-separated (Unix)
/// allowed workspace directories (design doc §5.2).
pub const ALLOWED_DIRS_ENV: &str = "NOMAYEAH_ALLOWED_DIRS";

/// Structured error returned inside `CallToolResult { is_error: true }` (design doc §5.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpToolError {
    pub code: String,
    pub stage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Box<PathBuf>>,
    pub detail: String,
    pub retryable: bool,
    pub suggestion: String,
}

impl McpToolError {
    #[must_use]
    pub fn new(
        code: impl Into<String>,
        stage: impl Into<String>,
        path: Option<PathBuf>,
        detail: impl Into<String>,
        retryable: bool,
        suggestion: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            stage: stage.into(),
            path: path.map(Box::new),
            detail: detail.into(),
            retryable,
            suggestion: suggestion.into(),
        }
    }

    #[must_use]
    pub fn allowed_roots_not_configured() -> Self {
        Self::new(
            "allowed_roots_not_configured",
            "authz",
            None,
            "no allowed workspace directories are configured (fail-closed)",
            false,
            "Restart nomayeah-mcp with `--allow-dir <PATH>`, set `NOMAYEAH_ALLOWED_DIRS`, or enable `--accept-client-roots`.",
        )
    }

    #[must_use]
    pub fn path_outside_allowed_roots(path: &Path, detail: impl Into<String>) -> Self {
        Self::new(
            "path_outside_allowed_roots",
            "authz",
            Some(path.to_path_buf()),
            detail,
            false,
            "Read `nomayeah://capabilities` to inspect allowed roots and pass an absolute, non-symlink path inside an allowed directory.",
        )
    }

    #[must_use]
    pub fn read_only_mode(tool_name: &str) -> Self {
        Self::new(
            "read_only_mode",
            "authz",
            None,
            format!("tool `{tool_name}` is disabled because the server is running in `--read-only` mode"),
            false,
            "Restart nomayeah-mcp without `--read-only` to allow write operations.",
        )
    }

    #[must_use]
    pub fn plan_not_found(plan_id: &str, detail: impl Into<String>) -> Self {
        Self::new(
            "plan_not_found",
            "commit",
            None,
            format!("plan `{plan_id}`: {}", detail.into()),
            false,
            "Re-run the planning tool with `dry_run: true` to obtain a fresh `plan_id`, then call `nomayeah_apply_plan`.",
        )
    }

    #[must_use]
    pub fn plan_expired(plan_id: &str) -> Self {
        Self::new(
            "plan_expired",
            "commit",
            None,
            format!("plan `{plan_id}` has expired"),
            false,
            "Re-run the planning tool with `dry_run: true` to generate a new `plan_id`, then call `nomayeah_apply_plan`.",
        )
    }

    #[must_use]
    pub fn plan_required(detail: impl Into<String>) -> Self {
        Self::new(
            "plan_required",
            "planning",
            None,
            detail,
            false,
            "Call this tool with `dry_run: true` first to inspect diffs and receive a `plan_id`, then commit with `nomayeah_apply_plan`. Single-file simple tag edits also support `dry_run: false` when `expected_revision` is explicitly provided.",
        )
    }

    #[must_use]
    pub fn invalid_argument(detail: impl Into<String>, suggestion: impl Into<String>) -> Self {
        Self::new(
            "invalid_argument",
            "planning",
            None,
            detail,
            false,
            suggestion,
        )
    }

    /// Converts this structured error into an MCP `CallToolResult` with `is_error = Some(true)`,
    /// attaching both human-readable text and `structuredContent`.
    #[must_use]
    pub fn into_call_tool_result(self) -> CallToolResult {
        let mut text = format!("Error [{}] ({}): {}", self.code, self.stage, self.detail);
        if let Some(path) = &self.path {
            text.push_str(&format!("\nPath: {}", path.display()));
        }
        text.push_str(&format!("\nSuggestion: {}", self.suggestion));

        let structured = serde_json::to_value(&self).unwrap_or_else(|_| {
            serde_json::json!({
                "code": self.code,
                "stage": self.stage,
                "detail": self.detail,
                "retryable": self.retryable,
                "suggestion": self.suggestion,
            })
        });

        let mut result = CallToolResult::structured_error(structured);
        result.content = vec![ContentBlock::text(text)];
        result
    }
}

impl From<&AppError> for McpToolError {
    fn from(error: &AppError) -> Self {
        let flat = ProcessingError::from(error);
        let suggestion = suggestion_for_code(flat.code);
        Self {
            code: flat.code.to_owned(),
            stage: flat.stage.to_owned(),
            path: flat.path.map(Box::new),
            detail: flat.detail,
            retryable: flat.retryable,
            suggestion: suggestion.to_owned(),
        }
    }
}

impl From<AppError> for McpToolError {
    fn from(error: AppError) -> Self {
        Self::from(&error)
    }
}

#[must_use]
pub fn suggestion_for_code(code: &str) -> &'static str {
    match code {
        "allowed_roots_not_configured" => {
            "Configure `--allow-dir <PATH>` or `NOMAYEAH_ALLOWED_DIRS` when starting the MCP server."
        }
        "path_outside_allowed_roots" | "access_denied" => {
            "Check `nomayeah://capabilities` for allowed roots and pass a non-symlink path inside an allowed directory."
        }
        "output_dir_not_writable" => {
            "Choose an output directory where this user account has permission to create files."
        }
        "read_only_mode" => {
            "The server is running in `--read-only` mode; restart without `--read-only` to write."
        }
        "plan_not_found" | "plan_expired" => {
            "Re-run the tool with `dry_run: true` to obtain a fresh `plan_id`, then call `nomayeah_apply_plan`."
        }
        "stale_file" => {
            "Re-read the file with `nomayeah_read_metadata` to fetch its latest revision, then re-plan."
        }
        "file_locked" => {
            "Close any audio player, DAW, or application holding a lock on this file and retry."
        }
        "verification_failed" => {
            "The original file was left untouched. Inspect container diagnostics with `nomayeah_read_metadata`."
        }
        "rename_conflict" => {
            "Pass `conflict_policy: \"number\"` or adjust the filename template to avoid collisions, reserved names, or the 240 UTF-16 limit."
        }
        "invalid_template" => {
            "Fix the template syntax or regular expression (check `%placeholder%` names and `$function(...)` arguments)."
        }
        "unsupported_image_format" | "image_too_large" => {
            "Provide a valid PNG, JPEG, or WebP image (<= 32 MiB, <= 16384px / 64 MP) or specify artwork optimization."
        }
        "output_conflict" => {
            "Output file already exists (no-clobber protection). Re-plan with `nomayeah_plan_convert` or enable `append_suffix: true`."
        }
        "preset_already_exists" => {
            "Pass `overwrite: true` to replace an existing preset or choose a different preset name."
        }
        "preset_not_found" => {
            "Call `nomayeah_list_presets` to view available preset names."
        }
        "builtin_preset_immutable" => {
            "Built-in presets cannot be deleted. You can save a custom preset under a new name instead."
        }
        "flac_encode_error" => {
            "Verify the input WAV is valid 8/16/24-bit integer PCM (<= 96 kHz, 1..=8 channels) and retry."
        }
        "unsupported_format" => {
            "Verify the input format meets container constraints (e.g. lossless FLAC export supports 8/16/24-bit integer PCM up to 96 kHz and 1..=8 channels; 32-bit PCM and float WAV are rejected to prevent silent quantization)."
        }
        _ => "Check the error detail and input parameters, then retry if appropriate.",
    }
}

/// One validated, canonicalized allowed workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedRoot {
    /// Human-readable absolute path without Windows `\\?\` verbatim prefix.
    pub display: PathBuf,
    /// Canonical path returned by `std::fs::canonicalize`, used for containment checks.
    pub canonical: PathBuf,
}

impl AllowedRoot {
    /// Validates that `dir` is an existing, real (non-symlink / non-reparse) absolute directory.
    pub fn new(dir: &Path) -> Result<Self, McpToolError> {
        validate_safe_path(dir).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                dir,
                format!("invalid allowed root directory: {err}"),
            )
        })?;
        validate_directory_chain(dir).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                dir,
                format!("allowed root directory cannot contain symlinks/reparse points: {err}"),
            )
        })?;
        let canonical = fs::canonicalize(dir).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                dir,
                format!("failed to canonicalize allowed root: {err}"),
            )
        })?;
        Ok(Self {
            display: strip_windows_verbatim_prefix(dir),
            canonical,
        })
    }
}

/// Workspace allowlist & read-only enforcement middleware shared across all MCP tools.
#[derive(Debug)]
pub struct PathGuard {
    static_roots: Vec<AllowedRoot>,
    client_roots: RwLock<Vec<AllowedRoot>>,
    accept_client_roots: bool,
    read_only: bool,
}

impl PathGuard {
    /// Constructs a `PathGuard` from statically configured `--allow-dir` / `NOMAYEAH_ALLOWED_DIRS` paths.
    pub fn new(
        allow_dirs: &[PathBuf],
        accept_client_roots: bool,
        read_only: bool,
    ) -> Result<Self, McpToolError> {
        let mut static_roots = Vec::with_capacity(allow_dirs.len());
        for dir in allow_dirs {
            let root = AllowedRoot::new(dir)?;
            if !static_roots.iter().any(|existing: &AllowedRoot| {
                paths_equal_canonical(&existing.canonical, &root.canonical)
            }) {
                static_roots.push(root);
            }
        }
        Ok(Self {
            static_roots,
            client_roots: RwLock::new(Vec::new()),
            accept_client_roots,
            read_only,
        })
    }

    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[must_use]
    pub const fn accepts_client_roots(&self) -> bool {
        self.accept_client_roots
    }

    /// Replaces dynamic client-supplied roots (from MCP `roots/list`).
    /// Ignored unless `--accept-client-roots` was enabled at startup.
    /// Invalid / symlink / non-`file://` entries are safely skipped and counted.
    pub fn replace_client_roots(&self, root_uris: &[String]) -> usize {
        if !self.accept_client_roots {
            return 0;
        }
        let mut accepted = Vec::new();
        for uri in root_uris {
            let Some(path) = file_uri_to_path(uri) else {
                continue;
            };
            let Ok(root) = AllowedRoot::new(&path) else {
                continue;
            };
            if !accepted.iter().any(|existing: &AllowedRoot| {
                paths_equal_canonical(&existing.canonical, &root.canonical)
            }) {
                accepted.push(root);
            }
        }
        let count = accepted.len();
        if let Ok(mut guard) = self.client_roots.write() {
            *guard = accepted;
        }
        count
    }

    /// Returns all currently active allowed roots (static + accepted client roots).
    #[must_use]
    pub fn effective_roots(&self) -> Vec<AllowedRoot> {
        let mut merged = self.static_roots.clone();
        if self.accept_client_roots {
            if let Ok(client) = self.client_roots.read() {
                for root in client.iter() {
                    if !merged
                        .iter()
                        .any(|existing| paths_equal_canonical(&existing.canonical, &root.canonical))
                    {
                        merged.push(root.clone());
                    }
                }
            }
        }
        merged
    }

    /// Returns human-readable display strings of active allowed roots (for `nomayeah://capabilities`).
    #[must_use]
    pub fn allowed_root_strings(&self) -> Vec<String> {
        self.effective_roots()
            .into_iter()
            .map(|r| r.display.display().to_string())
            .collect()
    }

    /// Enforces `--read-only` mode on mutating tools (defense-in-depth alongside `tools/list` filtering).
    pub fn ensure_writable(&self, tool_name: &str) -> Result<(), McpToolError> {
        if self.read_only {
            return Err(McpToolError::read_only_mode(tool_name));
        }
        Ok(())
    }

    fn require_roots(&self) -> Result<Vec<AllowedRoot>, McpToolError> {
        let roots = self.effective_roots();
        if roots.is_empty() {
            return Err(McpToolError::allowed_roots_not_configured());
        }
        Ok(roots)
    }

    /// Validates an existing directory inside allowed roots (for `nomayeah_list_files`).
    pub fn validate_existing_dir(&self, path: &Path) -> Result<PathBuf, McpToolError> {
        let roots = self.require_roots()?;
        check_safe_non_traversal_path(path)?;
        validate_directory_chain(path).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!("directory is inaccessible or contains a symlink/reparse point: {err}"),
            )
        })?;
        let canonical = fs::canonicalize(path).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!("failed to resolve directory: {err}"),
            )
        })?;
        if !is_within_any_root(&canonical, &roots) {
            return Err(McpToolError::path_outside_allowed_roots(
                path,
                "directory is outside configured allowed roots",
            ));
        }
        Ok(strip_windows_verbatim_prefix(path))
    }

    /// Validates an output directory that may not exist yet (for `nomayeah_extract_artwork`).
    pub fn validate_output_dir(&self, path: &Path) -> Result<PathBuf, McpToolError> {
        let roots = self.require_roots()?;
        check_safe_non_traversal_path(path)?;

        // Walk up to the deepest existing ancestor and verify it has no symlinks and sits inside roots.
        let mut cursor = path;
        let existing_ancestor = loop {
            match fs::symlink_metadata(cursor) {
                Ok(meta) => {
                    if !is_existing_real_or_trusted_dir(cursor, &meta) {
                        return Err(McpToolError::path_outside_allowed_roots(
                            path,
                            "output directory or ancestor is a symlink, reparse point, or non-directory",
                        ));
                    }
                    break cursor;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let Some(parent) = cursor.parent() else {
                        return Err(McpToolError::path_outside_allowed_roots(
                            path,
                            "output directory has no existing ancestor",
                        ));
                    };
                    cursor = parent;
                }
                Err(err) => {
                    return Err(McpToolError::path_outside_allowed_roots(
                        path,
                        format!("cannot inspect output directory ancestor: {err}"),
                    ));
                }
            }
        };

        validate_directory_chain(existing_ancestor).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!("output directory ancestor contains symlink/reparse point: {err}"),
            )
        })?;
        let canonical = fs::canonicalize(existing_ancestor).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!("cannot canonicalize output directory ancestor: {err}"),
            )
        })?;
        if !is_within_any_root(&canonical, &roots) {
            return Err(McpToolError::path_outside_allowed_roots(
                path,
                "output directory is outside configured allowed roots",
            ));
        }

        Ok(strip_windows_verbatim_prefix(path))
    }

    /// Validates an existing audio file inside allowed roots.
    /// When `wav_only == true`, only `.wav` files are accepted (conversion pipeline input).
    pub fn validate_audio_file(
        &self,
        path: &Path,
        wav_only: bool,
    ) -> Result<(PathBuf, AudioFormat), McpToolError> {
        let roots = self.require_roots()?;
        self.validate_existing_regular_file_in_roots(path, &roots)?;

        let format = AudioFormat::from_path(path).ok_or_else(|| {
            McpToolError::from(
                AppError::UnsupportedFormat(format!(
                    "unsupported audio format for {}; supported: .wav, .mp3, .ogg, .flac",
                    path.display()
                ))
                .at_path("validate", path),
            )
        })?;

        if wav_only && format != AudioFormat::Wav {
            return Err(McpToolError::from(
                AppError::UnsupportedFormat(format!(
                    "conversion input must be a .wav file (got .{})",
                    format.extension()
                ))
                .at_path("validate", path),
            ));
        }

        Ok((strip_windows_verbatim_prefix(path), format))
    }

    /// Validates an existing cover artwork file (`.png`/`.jpg`/`.jpeg`/`.webp`) inside allowed roots.
    pub fn validate_artwork_file(&self, path: &Path) -> Result<PathBuf, McpToolError> {
        let roots = self.require_roots()?;
        self.validate_existing_regular_file_in_roots(path, &roots)?;
        validate_artwork_path(path).map_err(McpToolError::from)?;
        Ok(strip_windows_verbatim_prefix(path))
    }

    /// Validates any local filesystem image path referenced inside a [`TagPatch`].
    pub fn validate_tag_patch_paths(&self, patch: &TagPatch) -> Result<(), McpToolError> {
        let image = match &patch.pictures {
            PicturePatch::ReplaceFront { image, .. }
            | PicturePatch::ReplaceAll { image, .. }
            | PicturePatch::Add { image, .. } => Some(image),
            PicturePatch::Keep
            | PicturePatch::RemoveIndices { .. }
            | PicturePatch::RemoveTypes { .. }
            | PicturePatch::ClearAll
            | PicturePatch::OptimizeExisting { .. } => None,
        };
        if let Some(ImageInput::Path { path }) = image {
            let _ = self.validate_artwork_file(path)?;
        }
        Ok(())
    }

    /// Validates that a file path's parent directory is inside allowed roots (used when
    /// checking undo restore targets whose `before_path` may not exist yet).
    pub fn validate_file_or_parent_in_roots(&self, path: &Path) -> Result<(), McpToolError> {
        let roots = self.require_roots()?;
        check_safe_non_traversal_path(path)?;
        let parent = path.parent().ok_or_else(|| {
            McpToolError::path_outside_allowed_roots(path, "path has no parent directory")
        })?;
        validate_directory_chain(parent).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!("parent directory contains symlink/reparse point: {err}"),
            )
        })?;
        let canonical_parent = fs::canonicalize(parent).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!("failed to resolve parent directory: {err}"),
            )
        })?;
        if !is_within_any_root(&canonical_parent, &roots) {
            return Err(McpToolError::path_outside_allowed_roots(
                path,
                "path is outside configured allowed roots",
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if is_reparse_or_symlink(&meta) {
                return Err(McpToolError::path_outside_allowed_roots(
                    path,
                    "target path cannot be a symlink or reparse point",
                ));
            }
        }
        Ok(())
    }

    fn validate_existing_regular_file_in_roots(
        &self,
        path: &Path,
        roots: &[AllowedRoot],
    ) -> Result<(), McpToolError> {
        check_safe_non_traversal_path(path)?;
        let parent = path.parent().ok_or_else(|| {
            McpToolError::path_outside_allowed_roots(path, "path has no parent directory")
        })?;
        validate_directory_chain(parent).map_err(|err| {
            McpToolError::path_outside_allowed_roots(
                path,
                format!(
                    "ancestor directory is inaccessible or contains a symlink/reparse point: {err}"
                ),
            )
        })?;

        let meta = fs::symlink_metadata(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                // Still check whether parent is outside roots so we don't leak existence outside roots!
                if let Ok(canonical_parent) = fs::canonicalize(parent) {
                    if !is_within_any_root(&canonical_parent, roots) {
                        return McpToolError::path_outside_allowed_roots(
                            path,
                            "path is outside configured allowed roots",
                        );
                    }
                }
            }
            McpToolError::from(AppError::Filesystem {
                stage: "validate",
                path: path.to_path_buf(),
                source,
            })
        })?;

        if is_reparse_or_symlink(&meta) {
            return Err(McpToolError::path_outside_allowed_roots(
                path,
                "symlinks and NTFS reparse points are forbidden",
            ));
        }
        if !meta.file_type().is_file() {
            return Err(McpToolError::from(AppError::InvalidPath {
                path: path.to_path_buf(),
                detail: "target must be a regular file".into(),
            }));
        }

        let canonical = fs::canonicalize(path).map_err(|err| {
            McpToolError::path_outside_allowed_roots(path, format!("failed to resolve path: {err}"))
        })?;
        if !is_within_any_root(&canonical, roots) {
            return Err(McpToolError::path_outside_allowed_roots(
                path,
                "file is outside configured allowed roots",
            ));
        }
        Ok(())
    }
}

/// Parses `NOMAYEAH_ALLOWED_DIRS` (`;` on Windows, `:` on Unix).
#[must_use]
pub fn parse_allowed_dirs_env(raw: &OsStr) -> Vec<PathBuf> {
    std::env::split_paths(raw)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

/// Decodes a local `file://` URI (as sent by MCP `roots/list`) into an OS [`PathBuf`].
/// Rejects non-`file://` schemes and remote hosts (UNC).
#[must_use]
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // Local file URIs have either empty authority (`file:///C:/...` or `file:///home/...`)
    // or `localhost` (`file://localhost/...`). Reject any other host.
    let raw_path = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        return None;
    };

    let decoded = percent_decode_utf8(&raw_path)?;

    #[cfg(windows)]
    {
        // Strip leading `/` before a Windows drive letter (`/C:/foo` -> `C:\foo`).
        let trimmed = decoded.strip_prefix('/').unwrap_or(&decoded);
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let normalized = trimmed.replace('/', "\\");
            // Ensure bare drive `C:` becomes `C:\`
            let full = if normalized.len() == 2 {
                format!("{normalized}\\")
            } else {
                normalized
            };
            return Some(PathBuf::from(full));
        }
        None
    }

    #[cfg(not(windows))]
    {
        Some(PathBuf::from(decoded))
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn check_safe_non_traversal_path(path: &Path) -> Result<(), McpToolError> {
    if !path.is_absolute() {
        return Err(McpToolError::path_outside_allowed_roots(
            path,
            "path must be an absolute path inside an allowed root",
        ));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(McpToolError::path_outside_allowed_roots(
            path,
            "path traversal (`..`) is forbidden",
        ));
    }
    validate_safe_path(path).map_err(McpToolError::from)
}

fn is_within_any_root(canonical_target: &Path, roots: &[AllowedRoot]) -> bool {
    roots
        .iter()
        .any(|root| is_within_canonical_root(canonical_target, &root.canonical))
}

fn is_within_canonical_root(target: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut target_iter = target.components();
        for root_comp in root.components() {
            let Some(target_comp) = target_iter.next() else {
                return false;
            };
            if !components_equal_windows(root_comp, target_comp) {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        target.starts_with(root)
    }
}

fn paths_equal_canonical(a: &Path, b: &Path) -> bool {
    is_within_canonical_root(a, b) && is_within_canonical_root(b, a)
}

#[cfg(windows)]
fn components_equal_windows(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::RootDir, Component::RootDir) => true,
        (Component::Prefix(pa), Component::Prefix(pb)) => pa
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
        (Component::Normal(na), Component::Normal(nb)) => {
            na.to_string_lossy().to_lowercase() == nb.to_string_lossy().to_lowercase()
        }
        _ => a == b,
    }
}

/// Strips Windows `\\?\` verbatim prefix if accidentally passed in, keeping normal display paths.
#[must_use]
pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_closed_when_no_allowed_roots_configured() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("song.wav");
        fs::write(&wav, b"stub").unwrap();

        let guard = PathGuard::new(&[], false, false).unwrap();
        let err = guard.validate_audio_file(&wav, false).unwrap_err();
        assert_eq!(err.code, "allowed_roots_not_configured");
        assert_eq!(err.stage, "authz");
        assert!(!err.retryable);

        let dir_err = guard.validate_existing_dir(dir.path()).unwrap_err();
        assert_eq!(dir_err.code, "allowed_roots_not_configured");
    }

    #[test]
    fn rejects_paths_outside_allowed_roots_and_parent_traversal() {
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let in_file = allowed.path().join("track.wav");
        let out_file = outside.path().join("secret.wav");
        fs::write(&in_file, b"ok").unwrap();
        fs::write(&out_file, b"no").unwrap();

        let guard = PathGuard::new(&[allowed.path().to_path_buf()], false, false).unwrap();
        assert!(guard.validate_audio_file(&in_file, false).is_ok());

        let outside_err = guard.validate_audio_file(&out_file, false).unwrap_err();
        assert_eq!(outside_err.code, "path_outside_allowed_roots");

        let traversal = allowed.path().join("..").join("secret.wav");
        let trav_err = guard.validate_audio_file(&traversal, false).unwrap_err();
        assert_eq!(trav_err.code, "path_outside_allowed_roots");

        let rel = Path::new("track.wav");
        let rel_err = guard.validate_audio_file(rel, false).unwrap_err();
        assert_eq!(rel_err.code, "path_outside_allowed_roots");

        // Prefix confusion check: sibling directory sharing string prefix must NOT match.
        let sibling_parent = allowed.path().parent().unwrap();
        let sibling_name = format!(
            "{}_evil",
            allowed.path().file_name().unwrap().to_string_lossy()
        );
        let sibling_dir = sibling_parent.join(sibling_name);
        fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_file = sibling_dir.join("sneaky.wav");
        fs::write(&sibling_file, b"no").unwrap();
        let sib_err = guard.validate_audio_file(&sibling_file, false).unwrap_err();
        assert_eq!(sib_err.code, "path_outside_allowed_roots");
        let _ = fs::remove_dir_all(&sibling_dir);
    }

    #[test]
    fn read_only_mode_blocks_writes_and_extension_whitelists_apply() {
        let dir = tempfile::tempdir().unwrap();
        let mp3 = dir.path().join("a.mp3");
        let m4a = dir.path().join("b.m4a");
        let txt = dir.path().join("c.txt");
        let png = dir.path().join("cover.png");
        fs::write(&mp3, b"stub").unwrap();
        fs::write(&m4a, b"stub").unwrap();
        fs::write(&txt, b"stub").unwrap();
        fs::write(&png, b"stub").unwrap();

        let guard = PathGuard::new(&[dir.path().to_path_buf()], false, true).unwrap();
        assert_eq!(
            guard
                .ensure_writable("nomayeah_edit_metadata")
                .unwrap_err()
                .code,
            "read_only_mode"
        );
        assert!(guard.validate_audio_file(&mp3, false).is_ok());
        assert_eq!(
            guard.validate_audio_file(&mp3, true).unwrap_err().code,
            "unsupported_format"
        );
        assert_eq!(
            guard.validate_audio_file(&m4a, false).unwrap_err().code,
            "unsupported_format"
        );
        assert!(guard.validate_artwork_file(&png).is_ok());
        assert_eq!(
            guard.validate_artwork_file(&txt).unwrap_err().code,
            "unsupported_image_format"
        );
    }

    #[test]
    fn client_roots_require_opt_in_and_decode_file_uris() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("song.wav");
        fs::write(&wav, b"stub").unwrap();

        let uri = path_to_file_uri(dir.path());

        let disabled = PathGuard::new(&[], false, false).unwrap();
        assert_eq!(disabled.replace_client_roots(std::slice::from_ref(&uri)), 0);
        assert_eq!(
            disabled.validate_audio_file(&wav, false).unwrap_err().code,
            "allowed_roots_not_configured"
        );

        let enabled = PathGuard::new(&[], true, false).unwrap();
        assert_eq!(enabled.replace_client_roots(&[uri]), 1);
        assert!(enabled.validate_audio_file(&wav, false).is_ok());

        // Remote UNC / non-file URIs are rejected.
        assert!(file_uri_to_path("https://example.com/audio").is_none());
        assert!(file_uri_to_path("file://evil-host/share/audio").is_none());
    }

    fn path_to_file_uri(path: &Path) -> String {
        let s = path.to_string_lossy().replace('\\', "/");
        let encoded = s.replace(' ', "%20");
        if encoded.starts_with('/') {
            format!("file://{encoded}")
        } else {
            format!("file:///{encoded}")
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_root_symlinks_work_with_path_guard() {
        let var_dir = tempfile::tempdir().unwrap();
        let var_wav = var_dir.path().join("song.wav");
        fs::write(&var_wav, b"stub").unwrap();

        let var_guard = PathGuard::new(&[var_dir.path().to_path_buf()], false, false).unwrap();
        assert!(var_guard.validate_audio_file(&var_wav, false).is_ok());
        assert!(var_guard
            .validate_output_dir(&var_dir.path().join("new_out"))
            .is_ok());

        let tmp_dir = tempfile::Builder::new()
            .prefix("nomayeah-guard-")
            .tempdir_in("/tmp")
            .unwrap();
        let tmp_wav = tmp_dir.path().join("song.wav");
        fs::write(&tmp_wav, b"stub").unwrap();

        let tmp_guard = PathGuard::new(&[PathBuf::from("/tmp")], false, false).unwrap();
        assert!(tmp_guard.validate_audio_file(&tmp_wav, false).is_ok());
        let direct_tmp_out = Path::new("/tmp").join(format!(
            "{}-out",
            tmp_dir.path().file_name().unwrap().to_string_lossy()
        ));
        assert!(tmp_guard.validate_output_dir(&direct_tmp_out).is_ok());

        let sub_guard = PathGuard::new(&[tmp_dir.path().to_path_buf()], false, false).unwrap();
        assert!(sub_guard.validate_audio_file(&tmp_wav, false).is_ok());
        assert!(sub_guard
            .validate_output_dir(&tmp_dir.path().join("nested").join("out"))
            .is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn user_symlinks_are_rejected_by_path_guard() {
        use std::os::unix::fs::symlink;

        let check_in_dir = |base: &Path| {
            let real_dir = base.join("real");
            fs::create_dir(&real_dir).unwrap();
            let real_wav = real_dir.join("track.wav");
            fs::write(&real_wav, b"stub").unwrap();

            let dir_link = base.join("dir_link");
            symlink(&real_dir, &dir_link).unwrap();
            let file_link = real_dir.join("file_link.wav");
            symlink(&real_wav, &file_link).unwrap();

            assert_eq!(
                PathGuard::new(std::slice::from_ref(&dir_link), false, false)
                    .unwrap_err()
                    .code,
                "path_outside_allowed_roots"
            );

            let guard = PathGuard::new(&[base.to_path_buf()], false, false).unwrap();
            assert_eq!(
                guard
                    .validate_audio_file(&file_link, false)
                    .unwrap_err()
                    .code,
                "path_outside_allowed_roots"
            );
            assert_eq!(
                guard
                    .validate_audio_file(&dir_link.join("track.wav"), false)
                    .unwrap_err()
                    .code,
                "path_outside_allowed_roots"
            );
            assert_eq!(
                guard.validate_output_dir(&dir_link).unwrap_err().code,
                "path_outside_allowed_roots"
            );
            assert_eq!(
                guard
                    .validate_output_dir(&dir_link.join("new_sub"))
                    .unwrap_err()
                    .code,
                "path_outside_allowed_roots"
            );
        };

        let var_dir = tempfile::tempdir().unwrap();
        check_in_dir(var_dir.path());

        #[cfg(target_os = "macos")]
        {
            let tmp_dir = tempfile::Builder::new()
                .prefix("nomayeah-guard-symlink-")
                .tempdir_in("/tmp")
                .unwrap();
            check_in_dir(tmp_dir.path());
        }
    }
}
