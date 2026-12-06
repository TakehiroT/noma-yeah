//! Full MCP server implementation for NomaYeah over `rmcp` stdio transport
//! (design doc §5 & §7.1).
//!
//! Exposes all 18 `nomayeah_*` tools, 3 resources (`nomayeah://capabilities`,
//! `nomayeah://presets`, `nomayeah://history`), and 3 workflow prompts
//! (`tag_album_folder`, `prepare_release_bundle`, `prepare_lightweight_ogg`), enforced
//! by [`guard::PathGuard`] (fail-closed workspace allowlist + `--read-only`) and
//! [`plans::PlanStore`] (15-minute TTL, one-time `plan_id` two-phase commit).

pub mod guard;
pub mod plans;
pub mod schemas;
pub mod tools;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, GetPromptRequestParams, GetPromptResponse,
    GetPromptResult, Implementation, ListPromptsResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, Prompt, PromptArgument, PromptMessage, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, Role, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt};
use serde_json::json;

use crate::metadata::artwork::{MAX_ARTWORK_BYTES, MAX_ARTWORK_DIMENSION, MAX_ARTWORK_PIXELS};
use crate::metadata::edit::MAX_BATCH_FILES;
use crate::metadata::journal::default_undo_dir;
use crate::metadata::template::{KNOWN_FUNCTIONS, KNOWN_PLACEHOLDERS, MAX_REGEX_SIZE};
use crate::preset::{default_presets_path, PresetKindFilter, PresetStore};

use self::guard::{McpToolError, PathGuard};
use self::plans::{PlanStore, DEFAULT_PLAN_CAPACITY, DEFAULT_PLAN_TTL};
use self::tools::{ToolContext, MAX_LIST_FILES_LIMIT, MAX_READ_METADATA_PATHS};

pub const RESOURCE_CAPABILITIES_URI: &str = "nomayeah://capabilities";
pub const RESOURCE_PRESETS_URI: &str = "nomayeah://presets";
pub const RESOURCE_HISTORY_URI: &str = "nomayeah://history";

pub const PROMPT_TAG_ALBUM_FOLDER: &str = "tag_album_folder";
pub const PROMPT_PREPARE_RELEASE_BUNDLE: &str = "prepare_release_bundle";
pub const PROMPT_PREPARE_LIGHTWEIGHT_OGG: &str = "prepare_lightweight_ogg";

/// Startup configuration for [`NomaYeahMcpServer`].
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    /// Allowed workspace directories (from `--allow-dir` and `NOMAYEAH_ALLOWED_DIRS`).
    pub allow_dirs: Vec<PathBuf>,
    /// Accept MCP client `roots/list` entries in addition to static allow dirs.
    pub accept_client_roots: bool,
    /// Disable all write tools (omitted from `tools/list` and rejected on call).
    pub read_only: bool,
    /// Custom `presets.json` path (defaults to `%APPDATA%\nayuengin\NomaYeah\presets.json` or `NOMAYEAH_DATA_DIR`).
    pub presets_path: Option<PathBuf>,
    /// Custom undo journal directory (defaults to `%LOCALAPPDATA%\nayuengin\NomaYeah\undo` or `NOMAYEAH_DATA_DIR`).
    pub undo_dir: Option<PathBuf>,
    /// Lifetime of issued `plan_id` tokens (default: 15 minutes).
    pub plan_ttl: Duration,
    /// Maximum concurrent in-memory plans (default: 32, LRU).
    pub plan_capacity: usize,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            allow_dirs: Vec::new(),
            accept_client_roots: false,
            read_only: false,
            presets_path: None,
            undo_dir: None,
            plan_ttl: DEFAULT_PLAN_TTL,
            plan_capacity: DEFAULT_PLAN_CAPACITY,
        }
    }
}

#[derive(Debug)]
struct McpServerState {
    guard: PathGuard,
    plans: PlanStore,
    presets: PresetStore,
    undo_dir: PathBuf,
    plan_ttl_seconds: u64,
    plan_capacity: usize,
}

/// Cloneable `rmcp` [`ServerHandler`] exposing NomaYeah's full metadata and conversion API.
#[derive(Debug, Clone)]
pub struct NomaYeahMcpServer {
    state: Arc<McpServerState>,
}

impl NomaYeahMcpServer {
    pub fn new(config: McpServerConfig) -> Result<Self, McpToolError> {
        let guard = PathGuard::new(
            &config.allow_dirs,
            config.accept_client_roots,
            config.read_only,
        )?;
        let plans = PlanStore::with_config(config.plan_ttl, config.plan_capacity);
        let presets = PresetStore::new(config.presets_path.unwrap_or_else(default_presets_path));
        let undo_dir = config.undo_dir.unwrap_or_else(default_undo_dir);

        Ok(Self {
            state: Arc::new(McpServerState {
                guard,
                plans,
                presets,
                undo_dir,
                plan_ttl_seconds: config.plan_ttl.as_secs(),
                plan_capacity: config.plan_capacity,
            }),
        })
    }

    #[must_use]
    pub fn guard(&self) -> &PathGuard {
        &self.state.guard
    }

    #[must_use]
    pub fn plans(&self) -> &PlanStore {
        &self.state.plans
    }

    fn capabilities_json(&self) -> serde_json::Value {
        json!({
            "server_name": "nomayeah-mcp",
            "package_name": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
            "read_only": self.state.guard.is_read_only(),
            "accept_client_roots": self.state.guard.accepts_client_roots(),
            "allowed_roots": self.state.guard.allowed_root_strings(),
            "formats": {
                "metadata_edit": ["wav", "mp3", "ogg", "flac"],
                "convert_input": ["wav"],
                "convert_output": ["wav", "mp3", "ogg", "flac"],
                "artwork_input": ["png", "jpg", "jpeg", "webp"]
            },
            "defaults": {
                "output_suffix": ".nomayeah",
                "strip_c2pa": true,
                "id3v2_new_version": "v24_utf8",
                "id3v2_existing_policy": "preserve",
                "wav_tag_policy": "id3_and_list_info_sync",
                "ogg_metadata_mode": "none",
                "dry_run_direct_edit": true
            },
            "limits": {
                "max_batch_files": MAX_BATCH_FILES,
                "max_read_metadata_paths": MAX_READ_METADATA_PATHS,
                "max_list_files_limit": MAX_LIST_FILES_LIMIT,
                "max_artwork_bytes": MAX_ARTWORK_BYTES,
                "max_artwork_dimension": MAX_ARTWORK_DIMENSION,
                "max_artwork_pixels": MAX_ARTWORK_PIXELS,
                "max_regex_bytes": MAX_REGEX_SIZE,
                "plan_ttl_seconds": self.state.plan_ttl_seconds,
                "max_active_plans": self.state.plan_capacity
            },
            "tag_mapping": {
                "canonical_fields": [
                    { "field": "title", "id3v2": "TIT2", "riff_info": "INAM", "vorbis": "TITLE" },
                    { "field": "artist", "id3v2": "TPE1", "riff_info": "IART", "vorbis": "ARTIST" },
                    { "field": "album", "id3v2": "TALB", "riff_info": "IPRD", "vorbis": "ALBUM" },
                    { "field": "album_artist", "id3v2": "TPE2", "riff_info": null, "vorbis": "ALBUMARTIST" },
                    { "field": "track_number", "id3v2": "TRCK", "riff_info": "ITRK", "vorbis": "TRACKNUMBER" },
                    { "field": "track_total", "id3v2": "TRCK", "riff_info": null, "vorbis": "TRACKTOTAL" },
                    { "field": "disc_number", "id3v2": "TPOS", "riff_info": null, "vorbis": "DISCNUMBER" },
                    { "field": "disc_total", "id3v2": "TPOS", "riff_info": null, "vorbis": "DISCTOTAL" },
                    { "field": "date", "id3v2": "TDRC (v2.4) / TYER+TDAT (v2.3)", "riff_info": "ICRD", "vorbis": "DATE" },
                    { "field": "genre", "id3v2": "TCON", "riff_info": "IGNR", "vorbis": "GENRE" },
                    { "field": "composer", "id3v2": "TCOM", "riff_info": null, "vorbis": "COMPOSER" },
                    { "field": "comment", "id3v2": "COMM", "riff_info": "ICMT", "vorbis": "COMMENT" },
                    { "field": "lyrics", "id3v2": "USLT", "riff_info": null, "vorbis": "LYRICS" },
                    { "field": "bpm", "id3v2": "TBPM", "riff_info": null, "vorbis": "BPM" },
                    { "field": "initial_key", "id3v2": "TKEY", "riff_info": null, "vorbis": "INITIALKEY" },
                    { "field": "copyright", "id3v2": "TCOP", "riff_info": "ICOP", "vorbis": "COPYRIGHT" },
                    { "field": "publisher", "id3v2": "TPUB", "riff_info": null, "vorbis": "ORGANIZATION" },
                    { "field": "isrc", "id3v2": "TSRC", "riff_info": "ISRC", "vorbis": "ISRC" },
                    { "field": "encoder", "id3v2": "TSSE", "riff_info": "ISFT", "vorbis": "ENCODER" },
                    { "field": "custom", "id3v2": "TXXX", "riff_info": null, "vorbis": "UPPERCASE_KEY" },
                    { "field": "pictures", "id3v2": "APIC", "riff_info": null, "vorbis": "METADATA_BLOCK_PICTURE (OGG) / PICTURE block (FLAC)" }
                ],
                "template_placeholders": KNOWN_PLACEHOLDERS,
                "template_functions": KNOWN_FUNCTIONS
            },
            "plan_workflow": {
                "direct_edit_default_dry_run": true,
                "one_call_exception": "Single-file simple tag edits may set dry_run=false only when expected_revision is explicitly supplied and the patch does not rename or clear all tags/artwork.",
                "always_plan_required": ["multi-file edits", "renames", "clear-all tags or artwork"]
            }
        })
    }

    fn refresh_client_roots_async(&self, peer: rmcp::Peer<RoleServer>) {
        if !self.state.guard.accepts_client_roots() {
            return;
        }
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            #[allow(deprecated)]
            match peer.list_roots().await {
                Ok(result) => {
                    let uris: Vec<String> = result.roots.into_iter().map(|r| r.uri).collect();
                    let accepted = state.guard.replace_client_roots(&uris);
                    eprintln!(
                        "[nomayeah-mcp] synchronized {accepted} client root(s) from roots/list"
                    );
                }
                Err(err) => {
                    eprintln!("[nomayeah-mcp] roots/list not available from client: {err}");
                }
            }
        });
    }
}

impl ServerHandler for NomaYeahMcpServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .build();

        let server_info = Implementation::new("nomayeah-mcp", env!("CARGO_PKG_VERSION"))
            .with_title("NomaYeah Audio Metadata & Silence Normalization MCP Server")
            .with_description(
                "Safe, lossless audio metadata editor (WAV/MP3/OGG/FLAC), cover artwork optimizer, C2PA stripper, and WAV silence normalization & conversion server.",
            );

        let instructions = if self.state.guard.is_read_only() {
            "NomaYeah MCP server is running in READ-ONLY mode. Read `nomayeah://capabilities` for allowed roots and supported formats."
        } else {
            "NomaYeah MCP server: inspect `nomayeah://capabilities` for allowed roots. Direct metadata edits default to `dry_run: true` and return a one-time `plan_id` to commit via `nomayeah_apply_plan`. Conversions always write non-destructively (no-clobber, default `.nomayeah` suffix)."
        };

        ServerConfig::new(capabilities)
            .with_server_info(server_info)
            .with_instructions(instructions)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools::list_tools(
            self.state.guard.is_read_only(),
        )))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools::get_tool(name, self.state.guard.is_read_only())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let state = Arc::clone(&self.state);
        let name = request.name.into_owned();
        let arguments = request.arguments;

        let result = tokio::task::spawn_blocking(move || {
            let ctx = ToolContext {
                guard: &state.guard,
                plans: &state.plans,
                presets: &state.presets,
                undo_dir: &state.undo_dir,
            };
            tools::dispatch_tool(&ctx, &name, arguments)
        })
        .await
        .map_err(|err| McpError::internal_error(format!("worker task failed: {err}"), None))??;

        Ok(CallToolResponse::from(result))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let resources = vec![
            Resource::new(RESOURCE_CAPABILITIES_URI, "capabilities")
                .with_title("NomaYeah Capabilities & Allowed Roots")
                .with_description(
                    "Supported formats, tag mapping table, active allowed workspace roots, read_only flag, and server version.",
                )
                .with_mime_type("application/json"),
            Resource::new(RESOURCE_PRESETS_URI, "presets")
                .with_title("Saved & Built-in Presets")
                .with_description(
                    "All conversion, tag template, and artwork optimization presets shared with the GUI.",
                )
                .with_mime_type("application/json"),
            Resource::new(RESOURCE_HISTORY_URI, "history")
                .with_title("Direct-Edit Batch History")
                .with_description(
                    "Latest 20 direct-edit batches recorded in the persistent Undo journal.",
                )
                .with_mime_type("application/json"),
        ];
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        let state = Arc::clone(&self.state);
        let server = self.clone();

        let payload = match uri.as_str() {
            RESOURCE_CAPABILITIES_URI => server.capabilities_json(),
            RESOURCE_PRESETS_URI => {
                let presets =
                    tokio::task::spawn_blocking(move || state.presets.list(PresetKindFilter::All))
                        .await
                        .map_err(|err| {
                            McpError::internal_error(format!("worker task failed: {err}"), None)
                        })?
                        .map_err(|err| {
                            McpError::internal_error(format!("failed to read presets: {err}"), None)
                        })?;
                json!({ "presets": presets })
            }
            RESOURCE_HISTORY_URI => {
                let batches = tokio::task::spawn_blocking(move || {
                    tools::list_history_dtos(&state.undo_dir, 20)
                })
                .await
                .map_err(|err| {
                    McpError::internal_error(format!("worker task failed: {err}"), None)
                })?
                .map_err(|err| {
                    McpError::internal_error(
                        format!("failed to read history: {}", err.detail),
                        None,
                    )
                })?;
                json!({ "batches": batches })
            }
            _ => {
                return Err(McpError::resource_not_found(
                    format!("unknown resource URI `{uri}`"),
                    None,
                ));
            }
        };

        let text = serde_json::to_string_pretty(&payload).map_err(|err| {
            McpError::internal_error(format!("failed to serialize resource: {err}"), None)
        })?;

        Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
            ResourceContents::text(text, uri).with_mime_type("application/json"),
        ])))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = vec![
            Prompt::new(
                PROMPT_TAG_ALBUM_FOLDER,
                Some(
                    "Enumerate an album folder, propose tags from filenames or a tracklist, present dry_run diffs for user approval, and apply via nomayeah_apply_plan.",
                ),
                Some(vec![
                    PromptArgument::new("dir")
                        .with_description("Absolute directory path containing album tracks (inside allowed roots).")
                        .with_required(true),
                    PromptArgument::new("album")
                        .with_description("Optional album title to set across all tracks.")
                        .with_required(false),
                    PromptArgument::new("artist")
                        .with_description("Optional artist / album artist name.")
                        .with_required(false),
                    PromptArgument::new("tracklist")
                        .with_description("Optional newline-separated tracklist to map in track order.")
                        .with_required(false),
                ]),
            )
            .with_title("Tag Album Folder"),
            Prompt::new(
                PROMPT_PREPARE_RELEASE_BUNDLE,
                Some(
                    "Plan silence normalization, cover artwork optimization (C2PA stripped), and unified tagging across master WAV files to export WAV/MP3/FLAC release bundles.",
                ),
                Some(vec![
                    PromptArgument::new("dir")
                        .with_description("Absolute directory path containing master WAV files.")
                        .with_required(true),
                    PromptArgument::new("album")
                        .with_description("Release album title.")
                        .with_required(false),
                    PromptArgument::new("artist")
                        .with_description("Release artist name.")
                        .with_required(false),
                    PromptArgument::new("cover_path")
                        .with_description("Optional cover artwork image path (PNG/JPEG/WebP inside allowed roots).")
                        .with_required(false),
                    PromptArgument::new("formats")
                        .with_description("Comma-separated output formats (default: wav,mp3,flac).")
                        .with_required(false),
                ]),
            )
            .with_title("Prepare Release Bundle"),
            Prompt::new(
                PROMPT_PREPARE_LIGHTWEIGHT_OGG,
                Some(
                    "Plan silence normalization, C2PA stripping, and lightweight tag-free OGG Vorbis (-q3) conversion.",
                ),
                Some(vec![
                    PromptArgument::new("dir")
                        .with_description("Absolute directory path containing source WAV files.")
                        .with_required(true),
                    PromptArgument::new("quality")
                        .with_description("Vorbis quality 0..=10 (default: 3).")
                        .with_required(false),
                    PromptArgument::new("mono")
                        .with_description("Downmix stereo to mono (`true` or `false`, default: `false`).")
                        .with_required(false),
                ]),
            )
            .with_title("Prepare Lightweight OGG Audio"),
        ];
        Ok(ListPromptsResult::with_all_items(prompts))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        let args = request.arguments.unwrap_or_default();
        let get_str = |key: &str| -> Option<String> {
            args.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };

        let (description, prompt_text) = match request.name.as_str() {
            PROMPT_TAG_ALBUM_FOLDER => {
                let dir = get_str("dir").ok_or_else(|| {
                    McpError::invalid_params("missing required argument `dir`", None)
                })?;
                let album_line = get_str("album")
                    .map(|v| format!("- Target album: `{v}`\n"))
                    .unwrap_or_default();
                let artist_line = get_str("artist")
                    .map(|v| format!("- Target artist: `{v}`\n"))
                    .unwrap_or_default();
                let tracklist_line = get_str("tracklist")
                    .map(|v| format!("- Provided tracklist:\n```\n{v}\n```\n"))
                    .unwrap_or_default();
                (
                    "Safe two-phase workflow for tagging all audio files in an album folder.",
                    format!(
                        "Tag the audio files in `{dir}` using NomaYeah MCP tools:\n\
                         {album_line}{artist_line}{tracklist_line}\n\
                         Steps:\n\
                         1. Call `nomayeah_list_files` on `{dir}` and `nomayeah_read_metadata` to inspect existing tags, WAV sync mismatches, artwork, and C2PA.\n\
                         2. Propose edits with `nomayeah_transform_tags` (e.g. `filename_to_tag` or `text_list_to_tags`, `auto_number`, `trim_whitespace`) and/or `nomayeah_edit_metadata` with `dry_run: true`.\n\
                         3. Present the exact before/after diffs, C2PA removals, and `plan_id` to the user for confirmation.\n\
                         4. Only after user confirmation, call `nomayeah_apply_plan` with the `plan_id` and report the resulting `batch_id` (which can be reverted via `nomayeah_undo_batch`)."
                    ),
                )
            }
            PROMPT_PREPARE_RELEASE_BUNDLE => {
                let dir = get_str("dir").ok_or_else(|| {
                    McpError::invalid_params("missing required argument `dir`", None)
                })?;
                let formats = get_str("formats").unwrap_or_else(|| "wav,mp3,flac".to_owned());
                let album_line = get_str("album")
                    .map(|v| format!("- Album: `{v}`\n"))
                    .unwrap_or_default();
                let artist_line = get_str("artist")
                    .map(|v| format!("- Artist: `{v}`\n"))
                    .unwrap_or_default();
                let cover_line = get_str("cover_path")
                    .map(|v| {
                        format!(
                            "- Cover artwork: `{v}` (optimize to max 1400px JPEG Q90 with `strip_c2pa: true`)\n"
                        )
                    })
                    .unwrap_or_default();
                (
                    "Prepare a silence-normalized, tagged, C2PA-free release bundle from master WAV files.",
                    format!(
                        "Prepare a release bundle from the master WAV files in `{dir}`:\n\
                         - Output formats: `{formats}`\n\
                         {album_line}{artist_line}{cover_line}\n\
                         Steps:\n\
                         1. Call `nomayeah_list_files` with `dir: \"{dir}\"` and `formats: [\"wav\"]`.\n\
                         2. Call `nomayeah_plan_convert` with `normalize: {{ enabled: true, head_ms: 500, tail_ms: 1000 }}`, `keep_c2pa: false`, `copy_metadata: true`, and any album/artist/artwork `metadata_patch` + `transform_actions`.\n\
                         3. Review planned `.nomayeah` output filenames, tag diffs, and C2PA removals with the user.\n\
                         4. Commit via `nomayeah_apply_plan` using the returned `plan_id` (originals stay untouched)."
                    ),
                )
            }
            PROMPT_PREPARE_LIGHTWEIGHT_OGG => {
                let dir = get_str("dir").ok_or_else(|| {
                    McpError::invalid_params("missing required argument `dir`", None)
                })?;
                let quality = get_str("quality").unwrap_or_else(|| "3".to_owned());
                let mono = get_str("mono").unwrap_or_else(|| "false".to_owned());
                (
                    "Prepare lightweight silence-normalized OGG Vorbis audio.",
                    format!(
                        "Prepare lightweight OGG Vorbis files from WAV inputs in `{dir}`:\n\
                         - Target OGG quality: `-q{quality}`, mono: `{mono}`, `metadata_mode: \"none\"` (minimum file size).\n\n\
                         Steps:\n\
                         1. Call `nomayeah_list_files` with `dir: \"{dir}\"` and `formats: [\"wav\"]`.\n\
                         2. Call `nomayeah_plan_convert` with `formats: [\"ogg\"]`, `normalize: {{ enabled: true, head_ms: 500, tail_ms: 1000 }}`, `ogg: {{ quality: {quality}, mono: {mono}, metadata_mode: \"none\" }}`, `keep_c2pa: false`.\n\
                         3. Present the planned `.nomayeah.ogg` outputs and confirm before running `nomayeah_apply_plan`."
                    ),
                )
            }
            other => {
                return Err(McpError::invalid_params(
                    format!("unknown prompt `{other}`"),
                    None,
                ));
            }
        };

        let result = GetPromptResult::new(vec![PromptMessage::new_text(Role::User, prompt_text)])
            .with_description(description);
        Ok(GetPromptResponse::from(result))
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        self.refresh_client_roots_async(context.peer);
    }

    async fn on_roots_list_changed(&self, context: NotificationContext<RoleServer>) {
        self.refresh_client_roots_async(context.peer);
    }
}

/// Runs [`NomaYeahMcpServer`] on standard input/output (JSON-RPC frames on stdout, logs on stderr).
pub async fn run_stdio(
    server: NomaYeahMcpServer,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let running = server.serve(rmcp::transport::stdio()).await?;
    let _ = running.waiting().await?;
    Ok(())
}

/// Runs [`NomaYeahMcpServer`] over any Tokio async reader/writer pair (used by tests and embedding).
pub async fn run_on_io<R, W>(
    server: NomaYeahMcpServer,
    reader: R,
    writer: W,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let running = server.serve((reader, writer)).await?;
    let _ = running.waiting().await?;
    Ok(())
}
