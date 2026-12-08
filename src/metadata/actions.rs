//! Declarative batch tag transformation actions (design doc §4.3.3 & §5.5):
//! filename → tag, tag → tag, text list → tags, auto-numbering, bounded regex/literal
//! search & replace, case conversion, whitespace trimming, full/half-width normalization,
//! WAV `id3 ` ⇔ `LIST/INFO` sync, C2PA stripping, and ID3v1 stripping.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use regex::{NoExpand, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::metadata::model::{
    AudioFormat, FieldPatch, FileMetadataSnapshot, TagPatch, TrackMetadata,
};
use crate::metadata::template::{
    title_case, CapturePattern, Mismatch, MismatchKind, Template, TemplateContext, MAX_REGEX_SIZE,
};
use crate::pipeline::plan::windows_path_key;

fn default_true() -> bool {
    true
}

fn default_one() -> u32 {
    1
}

fn default_title_pattern() -> String {
    "%title%".to_owned()
}

/// Identifies a single standard or extended tag field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TagField {
    Title,
    Artist,
    Album,
    AlbumArtist,
    TrackNumber,
    TrackTotal,
    DiscNumber,
    DiscTotal,
    Date,
    Genre,
    Composer,
    Comment,
    Lyrics,
    Bpm,
    InitialKey,
    Copyright,
    Publisher,
    Isrc,
    Encoder,
    Custom(String),
}

impl TagField {
    /// All 14 standard string fields targeted by text transforms (`Replace`, `CaseConvert`,
    /// `TrimWhitespace`, `WidthNormalize`) under [`FieldScope::AllTextFields`].
    #[must_use]
    pub const fn all_text_fields() -> &'static [Self] {
        &[
            Self::Title,
            Self::Artist,
            Self::Album,
            Self::AlbumArtist,
            Self::Date,
            Self::Genre,
            Self::Composer,
            Self::Comment,
            Self::Lyrics,
            Self::InitialKey,
            Self::Copyright,
            Self::Publisher,
            Self::Isrc,
            Self::Encoder,
        ]
    }

    #[must_use]
    pub const fn is_numeric(&self) -> bool {
        matches!(
            self,
            Self::TrackNumber | Self::TrackTotal | Self::DiscNumber | Self::DiscTotal | Self::Bpm
        )
    }

    /// Applies an in-place string transform to this field (no-op for numeric fields).
    fn transform_text(&self, meta: &mut TrackMetadata, f: &dyn Fn(&str) -> String) {
        let apply_opt = |slot: &mut Option<String>| {
            if let Some(current) = slot.as_deref() {
                let next = f(current);
                if next.is_empty() {
                    *slot = None;
                } else {
                    *slot = Some(next);
                }
            }
        };

        match self {
            Self::Title => apply_opt(&mut meta.title),
            Self::Artist => apply_opt(&mut meta.artist),
            Self::Album => apply_opt(&mut meta.album),
            Self::AlbumArtist => apply_opt(&mut meta.album_artist),
            Self::Date => apply_opt(&mut meta.date),
            Self::Genre => apply_opt(&mut meta.genre),
            Self::Composer => apply_opt(&mut meta.composer),
            Self::Comment => apply_opt(&mut meta.comment),
            Self::Lyrics => apply_opt(&mut meta.lyrics),
            Self::InitialKey => apply_opt(&mut meta.initial_key),
            Self::Copyright => apply_opt(&mut meta.copyright),
            Self::Publisher => apply_opt(&mut meta.publisher),
            Self::Isrc => apply_opt(&mut meta.isrc),
            Self::Encoder => apply_opt(&mut meta.encoder),
            Self::Custom(raw_key) => {
                let key = TrackMetadata::normalize_custom_key(raw_key);
                if let Some(values) = meta.custom.get_mut(&key) {
                    let transformed: Vec<String> = values
                        .iter()
                        .map(|v| f(v))
                        .filter(|v| !v.is_empty())
                        .collect();
                    if transformed.is_empty() {
                        meta.custom.remove(&key);
                    } else {
                        *values = transformed;
                    }
                }
            }
            Self::TrackNumber
            | Self::TrackTotal
            | Self::DiscNumber
            | Self::DiscTotal
            | Self::Bpm => {}
        }
    }

    /// Sets this field from a rendered string (clearing when empty unless `skip_if_empty`).
    fn set_from_rendered(
        &self,
        meta: &mut TrackMetadata,
        rendered: String,
        skip_if_empty: bool,
    ) -> Result<(), Mismatch> {
        if rendered.is_empty() {
            if skip_if_empty {
                return Ok(());
            }
            return self.clear(meta);
        }

        match self {
            Self::Title => meta.title = Some(rendered),
            Self::Artist => meta.artist = Some(rendered),
            Self::Album => meta.album = Some(rendered),
            Self::AlbumArtist => meta.album_artist = Some(rendered),
            Self::Date => meta.date = Some(rendered),
            Self::Genre => meta.genre = Some(rendered),
            Self::Composer => meta.composer = Some(rendered),
            Self::Comment => meta.comment = Some(rendered),
            Self::Lyrics => meta.lyrics = Some(rendered),
            Self::InitialKey => meta.initial_key = Some(rendered),
            Self::Copyright => meta.copyright = Some(rendered),
            Self::Publisher => meta.publisher = Some(rendered),
            Self::Isrc => meta.isrc = Some(rendered),
            Self::Encoder => meta.encoder = Some(rendered),
            Self::TrackNumber => {
                meta.track_number = Some(parse_numeric_field("track_number", &rendered)?);
            }
            Self::TrackTotal => {
                meta.track_total = Some(parse_numeric_field("track_total", &rendered)?);
            }
            Self::DiscNumber => {
                meta.disc_number = Some(parse_numeric_field("disc_number", &rendered)?);
            }
            Self::DiscTotal => {
                meta.disc_total = Some(parse_numeric_field("disc_total", &rendered)?);
            }
            Self::Bpm => {
                meta.bpm = Some(parse_numeric_field("bpm", &rendered)?);
            }
            Self::Custom(raw_key) => {
                let key = TrackMetadata::normalize_custom_key(raw_key);
                if key.is_empty() {
                    return Err(Mismatch::new(
                        MismatchKind::EmptyKey,
                        "custom field key must not be empty",
                    ));
                }
                meta.custom.insert(key, vec![rendered]);
            }
        }
        Ok(())
    }

    fn clear(&self, meta: &mut TrackMetadata) -> Result<(), Mismatch> {
        match self {
            Self::Title => meta.title = None,
            Self::Artist => meta.artist = None,
            Self::Album => meta.album = None,
            Self::AlbumArtist => meta.album_artist = None,
            Self::TrackNumber => meta.track_number = None,
            Self::TrackTotal => meta.track_total = None,
            Self::DiscNumber => meta.disc_number = None,
            Self::DiscTotal => meta.disc_total = None,
            Self::Date => meta.date = None,
            Self::Genre => meta.genre = None,
            Self::Composer => meta.composer = None,
            Self::Comment => meta.comment = None,
            Self::Lyrics => meta.lyrics = None,
            Self::Bpm => meta.bpm = None,
            Self::InitialKey => meta.initial_key = None,
            Self::Copyright => meta.copyright = None,
            Self::Publisher => meta.publisher = None,
            Self::Isrc => meta.isrc = None,
            Self::Encoder => meta.encoder = None,
            Self::Custom(raw_key) => {
                let key = TrackMetadata::normalize_custom_key(raw_key);
                if !key.is_empty() {
                    meta.custom.remove(&key);
                }
            }
        }
        Ok(())
    }
}

fn parse_numeric_field(field: &str, raw: &str) -> Result<u32, Mismatch> {
    raw.trim().parse::<u32>().map_err(|_| {
        Mismatch::new(
            MismatchKind::NotANumber,
            format!("rendered value `{raw}` for `{field}` is not a valid integer"),
        )
    })
}

/// Which tag fields a text-level transformation applies to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "scope", content = "fields", rename_all = "snake_case")]
pub enum FieldScope {
    #[default]
    AllTextFields,
    AllTextAndCustom,
    Fields(Vec<TagField>),
}

impl FieldScope {
    fn apply(&self, meta: &mut TrackMetadata, f: &dyn Fn(&str) -> String) {
        match self {
            Self::AllTextFields => {
                for field in TagField::all_text_fields() {
                    field.transform_text(meta, f);
                }
            }
            Self::AllTextAndCustom => {
                for field in TagField::all_text_fields() {
                    field.transform_text(meta, f);
                }
                let keys: Vec<String> = meta.custom.keys().cloned().collect();
                for key in keys {
                    TagField::Custom(key).transform_text(meta, f);
                }
            }
            Self::Fields(fields) => {
                for field in fields {
                    field.transform_text(meta, f);
                }
            }
        }
    }
}

/// Case transformation mode for [`TagAction::CaseConvert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CaseMode {
    Lower,
    Upper,
    Title,
    TitleKeepUpper,
    Sentence,
}

/// Full-width / half-width normalization mode for [`TagAction::WidthNormalize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WidthMode {
    /// Convert full-width ASCII (`！`..`～`, `　`) to half-width ASCII (`!`..`~`, ` `).
    FullwidthToHalfwidthAscii,
    /// Convert half-width ASCII (`!`..`~`, ` `) to full-width ASCII (`！`..`～`, `　`).
    HalfwidthToFullwidthAscii,
    /// Convert JIS X 0201 half-width katakana (`ｱ`..`ﾝ` + dakuten/handakuten) to full-width katakana.
    HalfwidthKatakanaToFullwidth,
}

/// One step in a declarative batch tag transformation pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TagAction {
    /// Parse tags out of filenames (and optional parent directories like `%_directory%\%track% - %title%`).
    FilenameToTag {
        pattern: String,
        #[serde(default = "default_true")]
        overwrite_existing: bool,
    },
    /// Generate or overwrite a field by evaluating a format [`Template`].
    TagToTag {
        target: TagField,
        format: String,
        #[serde(default)]
        skip_if_empty: bool,
    },
    /// Map a multi-line pasted tracklist onto the selected tracks in order.
    TextListToTags {
        text: String,
        #[serde(default = "default_title_pattern")]
        pattern: String,
        #[serde(default = "default_true")]
        skip_blank_lines: bool,
        #[serde(default = "default_true")]
        overwrite_existing: bool,
    },
    /// Auto-number tracks sequentially, optionally setting totals and resetting per directory or disc.
    AutoNumber {
        #[serde(default = "default_one")]
        start: u32,
        #[serde(default = "default_true")]
        set_total: bool,
        #[serde(default)]
        reset_per_directory: bool,
        #[serde(default)]
        reset_per_disc: bool,
        #[serde(default)]
        disc_number: Option<u32>,
        #[serde(default)]
        disc_total: Option<u32>,
    },
    /// Literal or bounded-regex search and replace across selected fields.
    Replace {
        #[serde(default)]
        fields: FieldScope,
        find: String,
        replace_with: String,
        #[serde(default)]
        case_sensitive: bool,
        #[serde(default)]
        use_regex: bool,
    },
    /// Convert character casing across selected fields.
    CaseConvert {
        #[serde(default)]
        fields: FieldScope,
        mode: CaseMode,
    },
    /// Trim leading/trailing whitespace (and optionally collapse consecutive internal whitespace).
    TrimWhitespace {
        #[serde(default)]
        fields: FieldScope,
        #[serde(default)]
        collapse_internal_spaces: bool,
    },
    /// Normalize full-width / half-width characters across selected fields.
    WidthNormalize {
        #[serde(default)]
        fields: FieldScope,
        mode: WidthMode,
    },
    /// Force WAV `id3 ` ⇔ `LIST/INFO` synchronization even when canonical fields did not change.
    SyncWavTags,
    /// Force C2PA removal across all files with detected C2PA stores.
    StripC2pa,
    /// Force ID3v1 removal across MP3 files containing an ID3v1 tag.
    StripId3v1,
}

impl TagAction {
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::FilenameToTag { .. } => "filename_to_tag",
            Self::TagToTag { .. } => "tag_to_tag",
            Self::TextListToTags { .. } => "text_list_to_tags",
            Self::AutoNumber { .. } => "auto_number",
            Self::Replace { .. } => "replace",
            Self::CaseConvert { .. } => "case_convert",
            Self::TrimWhitespace { .. } => "trim_whitespace",
            Self::WidthNormalize { .. } => "width_normalize",
            Self::SyncWavTags => "sync_wav_tags",
            Self::StripC2pa => "strip_c2pa",
            Self::StripId3v1 => "strip_id3v1",
        }
    }
}

/// Explanation for why one action skipped a specific file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionSkipNotice {
    pub action_index: usize,
    pub action: String,
    pub reason: String,
    /// Machine-readable reason so the GUI can explain it in Japanese (`reason` stays English).
    #[serde(default)]
    pub kind: MismatchKind,
}

impl ActionSkipNotice {
    fn new(action_index: usize, action: &TagAction, mismatch: &Mismatch) -> Self {
        Self {
            action_index,
            action: action.name().to_owned(),
            reason: mismatch.message.clone(),
            kind: mismatch.kind,
        }
    }
}

/// Per-file outcome of [`evaluate_actions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionItemResult {
    pub path: PathBuf,
    pub patch: TagPatch,
    pub after: TrackMetadata,
    pub skipped_actions: Vec<ActionSkipNotice>,
    pub warnings: Vec<String>,
    pub force_rewrite: bool,
    pub force_rewrite_reasons: Vec<String>,
}

/// Write-option overrides requested by container-level actions (`SyncWavTags`, `StripC2pa`, `StripId3v1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ActionOptionOverrides {
    pub force_wav_sync: bool,
    pub force_strip_c2pa: bool,
    pub force_strip_id3v1: bool,
}

/// Aggregate result of running an ordered sequence of [`TagAction`]s over a batch of snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionPipelineOutput {
    pub items: Vec<ActionItemResult>,
    pub option_overrides: ActionOptionOverrides,
    pub global_warnings: Vec<String>,
    /// Pasted list lines beyond the number of files (`text_list_to_tags`), which were not used.
    #[serde(default)]
    pub ignored_list_lines: usize,
}

/// Evaluates an ordered sequence of [`TagAction`]s over `snapshots` without touching disk.
///
/// Syntax errors in templates, capture patterns, or regexes fail fast with
/// [`AppError::InvalidTemplate`]. Per-file pattern mismatches (e.g. a filename that
/// does not match `%track% - %title%`) are recorded in `skipped_actions` with an
/// explanatory reason rather than aborting the batch.
pub fn evaluate_actions(
    snapshots: &[FileMetadataSnapshot],
    actions: &[TagAction],
) -> AppResult<ActionPipelineOutput> {
    let mut working: Vec<TrackMetadata> = snapshots.iter().map(|s| s.metadata.clone()).collect();
    let mut skipped: Vec<Vec<ActionSkipNotice>> = vec![Vec::new(); snapshots.len()];
    let mut item_warnings: Vec<Vec<String>> = vec![Vec::new(); snapshots.len()];
    let mut force_reasons: Vec<Vec<String>> = vec![Vec::new(); snapshots.len()];
    let mut overrides = ActionOptionOverrides::default();
    let mut global_warnings = Vec::new();
    let mut ignored_list_lines = 0;

    for (action_idx, action) in actions.iter().enumerate() {
        let mut skip = |i: usize, mismatch: Mismatch| {
            skipped[i].push(ActionSkipNotice::new(action_idx, action, &mismatch));
            item_warnings[i].push(mismatch.message);
        };
        match action {
            TagAction::FilenameToTag {
                pattern,
                overwrite_existing,
            } => {
                let compiled = CapturePattern::parse(pattern)?;
                for (i, snap) in snapshots.iter().enumerate() {
                    match compiled.match_path(&snap.path).and_then(|captured| {
                        captured.into_tag_patch(&working[i], *overwrite_existing)
                    }) {
                        Ok(patch) => working[i].apply_field_patches(&patch),
                        Err(mismatch) => skip(i, mismatch),
                    }
                }
            }
            TagAction::TagToTag {
                target,
                format,
                skip_if_empty,
            } => {
                let tpl = Template::parse(format)?;
                for (i, snap) in snapshots.iter().enumerate() {
                    let ctx = TemplateContext::new(&working[i], Some(&snap.path));
                    let rendered = tpl.render(&ctx)?;
                    if let Err(mismatch) =
                        target.set_from_rendered(&mut working[i], rendered, *skip_if_empty)
                    {
                        skip(i, mismatch);
                    }
                }
            }
            TagAction::TextListToTags {
                text,
                pattern,
                skip_blank_lines,
                overwrite_existing,
            } => {
                let compiled = CapturePattern::parse(pattern)?;
                if compiled.segment_count() != 1 {
                    return Err(AppError::InvalidTemplate(
                        "text_list_to_tags pattern cannot contain path separators".into(),
                    ));
                }
                let lines: Vec<&str> = text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !(*skip_blank_lines && line.is_empty()))
                    .collect();

                if lines.len() > snapshots.len() {
                    ignored_list_lines += lines.len() - snapshots.len();
                    global_warnings.push(format!(
                        "text_list_to_tags: {} extra line(s) ignored (only {} file(s) selected)",
                        lines.len() - snapshots.len(),
                        snapshots.len()
                    ));
                }
                for (i, _snap) in snapshots.iter().enumerate() {
                    let Some(&line) = lines.get(i) else {
                        skip(
                            i,
                            Mismatch::new(
                                MismatchKind::MissingLine,
                                format!(
                                    "no tracklist line available for item #{} (only {} line(s) provided)",
                                    i + 1,
                                    lines.len()
                                ),
                            ),
                        );
                        continue;
                    };
                    match compiled.match_line(line).and_then(|captured| {
                        captured.into_tag_patch(&working[i], *overwrite_existing)
                    }) {
                        Ok(patch) => working[i].apply_field_patches(&patch),
                        Err(mismatch) => skip(i, mismatch),
                    }
                }
            }
            TagAction::AutoNumber {
                start,
                set_total,
                reset_per_directory,
                reset_per_disc,
                disc_number,
                disc_total,
            } => {
                apply_auto_number(
                    snapshots,
                    &mut working,
                    *start,
                    *set_total,
                    *reset_per_directory,
                    *reset_per_disc,
                    *disc_number,
                    *disc_total,
                );
            }
            TagAction::Replace {
                fields,
                find,
                replace_with,
                case_sensitive,
                use_regex,
            } => {
                if find.is_empty() {
                    return Err(AppError::InvalidTemplate(
                        "replace `find` pattern must not be empty".into(),
                    ));
                }
                if *use_regex {
                    let re = RegexBuilder::new(find)
                        .case_insensitive(!*case_sensitive)
                        .size_limit(MAX_REGEX_SIZE)
                        .dfa_size_limit(MAX_REGEX_SIZE)
                        .build()
                        .map_err(|e| {
                            AppError::InvalidTemplate(format!("invalid regex `{find}`: {e}"))
                        })?;
                    let replacer = |s: &str| re.replace_all(s, replace_with.as_str()).into_owned();
                    for meta in &mut working {
                        fields.apply(meta, &replacer);
                    }
                } else if *case_sensitive {
                    let replacer = |s: &str| s.replace(find.as_str(), replace_with.as_str());
                    for meta in &mut working {
                        fields.apply(meta, &replacer);
                    }
                } else {
                    let escaped = regex::escape(find);
                    let re = RegexBuilder::new(&escaped)
                        .case_insensitive(true)
                        .size_limit(MAX_REGEX_SIZE)
                        .dfa_size_limit(MAX_REGEX_SIZE)
                        .build()
                        .map_err(|e| {
                            AppError::InvalidTemplate(format!(
                                "failed to compile case-insensitive search `{find}`: {e}"
                            ))
                        })?;
                    let replacer = |s: &str| {
                        re.replace_all(s, NoExpand(replace_with.as_str()))
                            .into_owned()
                    };
                    for meta in &mut working {
                        fields.apply(meta, &replacer);
                    }
                }
            }
            TagAction::CaseConvert { fields, mode } => {
                let converter = |s: &str| convert_case(s, *mode);
                for meta in &mut working {
                    fields.apply(meta, &converter);
                }
            }
            TagAction::TrimWhitespace {
                fields,
                collapse_internal_spaces,
            } => {
                let trimmer = |s: &str| {
                    let trimmed = s.trim();
                    if *collapse_internal_spaces {
                        collapse_spaces(trimmed)
                    } else {
                        trimmed.to_owned()
                    }
                };
                for meta in &mut working {
                    fields.apply(meta, &trimmer);
                }
            }
            TagAction::WidthNormalize { fields, mode } => {
                let normalizer = |s: &str| normalize_width(s, *mode);
                for meta in &mut working {
                    fields.apply(meta, &normalizer);
                }
            }
            TagAction::SyncWavTags => {
                overrides.force_wav_sync = true;
                for (i, snap) in snapshots.iter().enumerate() {
                    if snap.format == AudioFormat::Wav {
                        let has_mismatch = !snap.diagnostics.wav_sync_mismatches.is_empty();
                        let has_only_one =
                            snap.diagnostics.tag_containers.len() == 1 && !working[i].is_empty();
                        if has_mismatch || has_only_one {
                            force_reasons[i].push("sync_wav_tags".to_owned());
                        }
                    }
                }
            }
            TagAction::StripC2pa => {
                overrides.force_strip_c2pa = true;
                for (i, snap) in snapshots.iter().enumerate() {
                    if !snap.diagnostics.c2pa_locations.is_empty() {
                        force_reasons[i].push("strip_c2pa".to_owned());
                    }
                }
            }
            TagAction::StripId3v1 => {
                overrides.force_strip_id3v1 = true;
                for (i, snap) in snapshots.iter().enumerate() {
                    if snap.format == AudioFormat::Mp3
                        && snap.diagnostics.tag_containers.iter().any(|c| c == "ID3v1")
                    {
                        force_reasons[i].push("strip_id3v1".to_owned());
                    }
                }
            }
        }
    }

    let mut items = Vec::with_capacity(snapshots.len());
    for (i, snap) in snapshots.iter().enumerate() {
        let patch = diff_to_tag_patch(&snap.metadata, &working[i]);
        let reasons = std::mem::take(&mut force_reasons[i]);
        let force_rewrite = !reasons.is_empty();
        items.push(ActionItemResult {
            path: snap.path.clone(),
            patch,
            after: working[i].clone(),
            skipped_actions: std::mem::take(&mut skipped[i]),
            warnings: std::mem::take(&mut item_warnings[i]),
            force_rewrite,
            force_rewrite_reasons: reasons,
        });
    }

    Ok(ActionPipelineOutput {
        items,
        option_overrides: overrides,
        global_warnings,
        ignored_list_lines,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_auto_number(
    snapshots: &[FileMetadataSnapshot],
    working: &mut [TrackMetadata],
    start: u32,
    set_total: bool,
    reset_per_directory: bool,
    reset_per_disc: bool,
    disc_number: Option<u32>,
    disc_total: Option<u32>,
) {
    // First apply explicit disc number/total if requested so disc-based grouping sees it.
    if disc_number.is_some() || disc_total.is_some() {
        for meta in working.iter_mut() {
            if let Some(d) = disc_number {
                meta.disc_number = Some(d);
            }
            if let Some(dt) = disc_total {
                meta.disc_total = Some(dt);
            }
        }
    }

    let group_key = |i: usize, meta: &TrackMetadata| -> (String, Option<u32>) {
        let dir = if reset_per_directory {
            snapshots[i]
                .path
                .parent()
                .map(windows_path_key)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let disc = if reset_per_disc {
            meta.disc_number
        } else {
            None
        };
        (dir, disc)
    };

    // Count items per group first so `set_total` knows each group's exact track count.
    let mut group_counts: HashMap<(String, Option<u32>), u32> = HashMap::new();
    for (i, meta) in working.iter().enumerate() {
        let key = group_key(i, meta);
        let count = group_counts.entry(key).or_insert(0);
        *count = count.saturating_add(1);
    }

    let mut group_next: HashMap<(String, Option<u32>), u32> = HashMap::new();
    for (i, meta) in working.iter_mut().enumerate() {
        let key = group_key(i, meta);
        let current = group_next.entry(key.clone()).or_insert(start);
        let assigned = *current;
        *current = current.saturating_add(1);
        meta.track_number = Some(assigned);
        if set_total {
            let group_len = group_counts.get(&key).copied().unwrap_or(0);
            let total = start.saturating_sub(1).saturating_add(group_len);
            meta.track_total = Some(total);
        }
    }
}

/// Computes the minimal field-level [`TagPatch`] turning `before` into `after`.
///
/// Picture patches remain `Keep` (pictures are handled separately via [`PicturePatch`]).
#[must_use]
pub fn diff_to_tag_patch(before: &TrackMetadata, after: &TrackMetadata) -> TagPatch {
    fn field_delta<T: PartialEq + Clone>(b: &Option<T>, a: &Option<T>) -> FieldPatch<T> {
        if b == a {
            FieldPatch::Keep
        } else {
            match a {
                Some(v) => FieldPatch::Set(v.clone()),
                None => FieldPatch::Clear,
            }
        }
    }

    let mut custom = BTreeMap::new();
    for key in before.custom.keys().chain(after.custom.keys()) {
        if custom.contains_key(key) {
            continue;
        }
        let b = before.custom.get(key);
        let a = after.custom.get(key);
        if b != a {
            match a {
                Some(vals) if !vals.is_empty() => {
                    custom.insert(key.clone(), FieldPatch::Set(vals.clone()));
                }
                _ => {
                    custom.insert(key.clone(), FieldPatch::Clear);
                }
            }
        }
    }

    TagPatch {
        title: field_delta(&before.title, &after.title),
        artist: field_delta(&before.artist, &after.artist),
        album: field_delta(&before.album, &after.album),
        album_artist: field_delta(&before.album_artist, &after.album_artist),
        track_number: field_delta(&before.track_number, &after.track_number),
        track_total: field_delta(&before.track_total, &after.track_total),
        disc_number: field_delta(&before.disc_number, &after.disc_number),
        disc_total: field_delta(&before.disc_total, &after.disc_total),
        date: field_delta(&before.date, &after.date),
        genre: field_delta(&before.genre, &after.genre),
        composer: field_delta(&before.composer, &after.composer),
        comment: field_delta(&before.comment, &after.comment),
        lyrics: field_delta(&before.lyrics, &after.lyrics),
        bpm: field_delta(&before.bpm, &after.bpm),
        initial_key: field_delta(&before.initial_key, &after.initial_key),
        copyright: field_delta(&before.copyright, &after.copyright),
        publisher: field_delta(&before.publisher, &after.publisher),
        isrc: field_delta(&before.isrc, &after.isrc),
        encoder: field_delta(&before.encoder, &after.encoder),
        custom,
        pictures: Default::default(),
    }
}

/// Converts text casing according to `mode`.
#[must_use]
pub fn convert_case(text: &str, mode: CaseMode) -> String {
    match mode {
        CaseMode::Lower => text.to_lowercase(),
        CaseMode::Upper => text.to_uppercase(),
        CaseMode::Title => title_case(text, "", true),
        CaseMode::TitleKeepUpper => title_case(text, "", false),
        CaseMode::Sentence => sentence_case(text),
    }
}

fn sentence_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cap_next = true;
    for ch in text.chars() {
        if cap_next && ch.is_alphabetic() {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
            cap_next = false;
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            if matches!(ch, '.' | '!' | '?' | '\n') {
                cap_next = true;
            }
        }
    }
    out
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' || ch == '\u{3000}' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

/// Normalizes character widths per [`WidthMode`].
#[must_use]
pub fn normalize_width(text: &str, mode: WidthMode) -> String {
    match mode {
        WidthMode::FullwidthToHalfwidthAscii => text
            .chars()
            .map(|ch| match ch {
                '\u{3000}' => ' ',
                '\u{FF01}'..='\u{FF5E}' => char::from_u32((ch as u32) - 0xFEE0).unwrap_or(ch),
                _ => ch,
            })
            .collect(),
        WidthMode::HalfwidthToFullwidthAscii => text
            .chars()
            .map(|ch| match ch {
                ' ' => '\u{3000}',
                '!'..='~' => char::from_u32((ch as u32) + 0xFEE0).unwrap_or(ch),
                _ => ch,
            })
            .collect(),
        WidthMode::HalfwidthKatakanaToFullwidth => halfwidth_katakana_to_fullwidth(text),
    }
}

fn halfwidth_katakana_to_fullwidth(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut iter = text.chars().peekable();
    while let Some(ch) = iter.next() {
        let Some(base) = map_halfwidth_kana_base(ch) else {
            out.push(ch);
            continue;
        };
        if let Some(&next) = iter.peek() {
            if next == 'ﾞ' {
                if let Some(voiced) = combine_dakuten(base) {
                    iter.next();
                    out.push(voiced);
                    continue;
                }
            } else if next == 'ﾟ' {
                if let Some(semi) = combine_handakuten(base) {
                    iter.next();
                    out.push(semi);
                    continue;
                }
            }
        }
        out.push(base);
    }
    out
}

fn map_halfwidth_kana_base(ch: char) -> Option<char> {
    const TABLE: [char; 63] = [
        '。', '「', '」', '、', '・', 'ヲ', 'ァ', 'ィ', 'ゥ', 'ェ', 'ォ', 'ャ', 'ュ', 'ョ', 'ッ',
        'ー', 'ア', 'イ', 'ウ', 'エ', 'オ', 'カ', 'キ', 'ク', 'ケ', 'コ', 'サ', 'シ', 'ス', 'セ',
        'ソ', 'タ', 'チ', 'ツ', 'テ', 'ト', 'ナ', 'ニ', 'ヌ', 'ネ', 'ノ', 'ハ', 'ヒ', 'フ', 'ヘ',
        'ホ', 'マ', 'ミ', 'ム', 'メ', 'モ', 'ヤ', 'ユ', 'ヨ', 'ラ', 'リ', 'ル', 'レ', 'ロ', 'ワ',
        'ン', '゛', '゜',
    ];
    let code = ch as u32;
    if (0xFF61..=0xFF9F).contains(&code) {
        TABLE.get((code - 0xFF61) as usize).copied()
    } else {
        None
    }
}

fn combine_dakuten(base: char) -> Option<char> {
    let combined = match base {
        'ウ' => 'ヴ',
        'カ' => 'ガ',
        'キ' => 'ギ',
        'ク' => 'グ',
        'ケ' => 'ゲ',
        'コ' => 'ゴ',
        'サ' => 'ザ',
        'シ' => 'ジ',
        'ス' => 'ズ',
        'セ' => 'ゼ',
        'ソ' => 'ゾ',
        'タ' => 'ダ',
        'チ' => 'ヂ',
        'ツ' => 'ヅ',
        'テ' => 'デ',
        'ト' => 'ド',
        'ハ' => 'バ',
        'ヒ' => 'ビ',
        'フ' => 'ブ',
        'ヘ' => 'ベ',
        'ホ' => 'ボ',
        'ワ' => 'ヷ',
        'ヲ' => 'ヺ',
        _ => return None,
    };
    Some(combined)
}

fn combine_handakuten(base: char) -> Option<char> {
    let combined = match base {
        'ハ' => 'パ',
        'ヒ' => 'ピ',
        'フ' => 'プ',
        'ヘ' => 'ペ',
        'ホ' => 'ポ',
        _ => return None,
    };
    Some(combined)
}

/// Sanitized filename stem returned by [`sanitize_filename_stem`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedFilename {
    pub stem: String,
    pub notes: Vec<String>,
}

/// Sanitizes a rendered filename stem for Windows safety:
/// - Replaces Windows forbidden characters (`< > : " / \ | ? *`) and control
///   characters (`<= 0x1F`, `0x7F`) with `replacement`.
/// - Strips trailing spaces and dots, plus spaces immediately preceding the
///   first dot (`validate_safe_path` contract).
/// - Rejects empty results and Windows reserved device names (`CON`, `PRN`,
///   `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`) with [`AppError::RenameConflict`].
pub fn sanitize_filename_stem(
    raw: &str,
    replacement: &str,
    target_path_hint: &Path,
) -> AppResult<SanitizedFilename> {
    if replacement.chars().any(is_forbidden_filename_char) {
        return Err(AppError::InvalidTemplate(format!(
            "sanitize replacement `{replacement}` contains a forbidden Windows filename character"
        )));
    }

    let mut out = String::with_capacity(raw.len());
    let mut notes = Vec::new();
    let mut replaced_chars: Vec<char> = Vec::new();

    for ch in raw.chars() {
        if is_forbidden_filename_char(ch) {
            if !replaced_chars.contains(&ch) {
                replaced_chars.push(ch);
                notes.push(format!(
                    "replaced forbidden character {:?} with {:?}",
                    ch, replacement
                ));
            }
            out.push_str(replacement);
        } else {
            out.push(ch);
        }
    }

    let trimmed_end = out.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed_end.len() != out.len() {
        notes.push("trimmed trailing spaces or dots".to_owned());
        out = trimmed_end.to_owned();
    }

    // Also guard against trailing spaces right before the first dot (e.g. `"foo .bar"`),
    // which `plan::validate_safe_path` rejects as a Windows reserved/unsafe stem.
    if let Some(dot_idx) = out.find('.') {
        let prefix = &out[..dot_idx];
        let trimmed_prefix = prefix.trim_end();
        if trimmed_prefix.len() != prefix.len() {
            notes.push("trimmed spaces before dot".to_owned());
            out = format!("{trimmed_prefix}{}", &out[dot_idx..]);
        }
    }

    if out.is_empty() {
        return Err(AppError::RenameConflict {
            path: target_path_hint.to_path_buf(),
            detail: "rendered filename stem is empty after sanitization".into(),
        });
    }
    if crate::pipeline::plan::is_windows_reserved_name(&out) {
        return Err(AppError::RenameConflict {
            path: target_path_hint.to_path_buf(),
            detail: format!("rendered filename `{out}` is a reserved Windows device name"),
        });
    }

    Ok(SanitizedFilename { stem: out, notes })
}

#[must_use]
const fn is_forbidden_filename_char(ch: char) -> bool {
    ch <= '\u{1f}'
        || ch == '\u{7f}'
        || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::model::{AudioStreamInfo, ContainerDiagnostics, FileRevision};
    use crate::pipeline::plan::validate_safe_path;
    use proptest::prelude::*;

    fn fake_snapshot(
        path: &str,
        format: AudioFormat,
        metadata: TrackMetadata,
    ) -> FileMetadataSnapshot {
        FileMetadataSnapshot {
            path: PathBuf::from(path),
            format,
            revision: FileRevision {
                byte_len: 100,
                modified_unix_ns: 0,
                fingerprint: "0".repeat(64),
            },
            audio_info: AudioStreamInfo::default(),
            metadata,
            diagnostics: ContainerDiagnostics::default(),
        }
    }

    #[test]
    fn pipeline_chains_filename_to_tag_trim_case_and_auto_number() {
        #[cfg(windows)]
        let (p1, p2, p3) = (
            r"D:\Audio\AlbumA\01 - nayu -  opening theme .wav",
            r"D:\Audio\AlbumA\bad_name.wav",
            r"D:\Audio\AlbumB\02 - nayu - ending song.wav",
        );
        #[cfg(not(windows))]
        let (p1, p2, p3) = (
            "/Audio/AlbumA/01 - nayu -  opening theme .wav",
            "/Audio/AlbumA/bad_name.wav",
            "/Audio/AlbumB/02 - nayu - ending song.wav",
        );

        let snaps = vec![
            fake_snapshot(p1, AudioFormat::Wav, TrackMetadata::default()),
            fake_snapshot(p2, AudioFormat::Wav, TrackMetadata::default()),
            fake_snapshot(p3, AudioFormat::Wav, TrackMetadata::default()),
        ];

        let actions = vec![
            TagAction::FilenameToTag {
                pattern: r"%album%\%track% - %artist% - %title%".into(),
                overwrite_existing: true,
            },
            TagAction::TrimWhitespace {
                fields: FieldScope::AllTextFields,
                collapse_internal_spaces: true,
            },
            TagAction::CaseConvert {
                fields: FieldScope::Fields(vec![TagField::Title, TagField::Artist]),
                mode: CaseMode::Title,
            },
            TagAction::AutoNumber {
                start: 1,
                set_total: true,
                reset_per_directory: true,
                reset_per_disc: false,
                disc_number: None,
                disc_total: None,
            },
        ];

        let out = evaluate_actions(&snaps, &actions).unwrap();
        assert_eq!(out.items[0].after.album.as_deref(), Some("AlbumA"));
        assert_eq!(out.items[0].after.artist.as_deref(), Some("Nayu"));
        assert_eq!(out.items[0].after.title.as_deref(), Some("Opening Theme"));
        assert_eq!(out.items[0].after.track_number, Some(1));
        assert_eq!(out.items[0].after.track_total, Some(2));
        assert!(out.items[0].skipped_actions.is_empty());

        // Second file didn't match filename pattern, so it recorded a skip notice but still got auto-numbered.
        assert_eq!(out.items[1].skipped_actions.len(), 1);
        assert_eq!(out.items[1].skipped_actions[0].action, "filename_to_tag");
        assert_eq!(out.items[1].after.track_number, Some(2));
        assert_eq!(out.items[1].after.track_total, Some(2));

        // Third file is in AlbumB so auto-number reset to 1/1.
        assert_eq!(out.items[2].after.album.as_deref(), Some("AlbumB"));
        assert_eq!(out.items[2].after.track_number, Some(1));
        assert_eq!(out.items[2].after.track_total, Some(1));
    }

    #[test]
    fn text_list_to_tags_and_tag_to_tag_work_with_warnings_for_mismatch_counts() {
        let snaps = vec![
            fake_snapshot(
                r"D:\Audio\01.wav",
                AudioFormat::Wav,
                TrackMetadata::default(),
            ),
            fake_snapshot(
                r"D:\Audio\02.wav",
                AudioFormat::Wav,
                TrackMetadata::default(),
            ),
        ];

        let actions = vec![
            TagAction::TextListToTags {
                text:
                    "\n01. First Track - Nayu\n02. Second Track - Guest\n03. Unused Line - Extra\n"
                        .into(),
                pattern: "%track%. %title% - %artist%".into(),
                skip_blank_lines: true,
                overwrite_existing: true,
            },
            TagAction::TagToTag {
                target: TagField::Comment,
                format: "Track $num(%track%,2): %title%".into(),
                skip_if_empty: false,
            },
        ];

        let out = evaluate_actions(&snaps, &actions).unwrap();
        assert_eq!(out.global_warnings.len(), 1);
        assert_eq!(out.items[0].after.title.as_deref(), Some("First Track"));
        assert_eq!(out.items[0].after.artist.as_deref(), Some("Nayu"));
        assert_eq!(
            out.items[0].after.comment.as_deref(),
            Some("Track 01: First Track")
        );
        assert_eq!(out.items[1].after.track_number, Some(2));
        assert_eq!(out.items[1].after.artist.as_deref(), Some("Guest"));
    }

    #[test]
    fn replace_supports_literal_case_insensitive_regex_and_guards_oversized_regex() {
        let mut meta = TrackMetadata {
            title: Some("Track_01 (DEMO)".into()),
            comment: Some("demo version".into()),
            ..TrackMetadata::default()
        };
        meta.custom
            .insert("NOTE".into(), vec!["DEMO_A".into(), "demo_b".into()]);
        let snaps = vec![fake_snapshot(r"D:\a.mp3", AudioFormat::Mp3, meta)];

        // Literal case-insensitive replacement does not interpret `$1`.
        let out = evaluate_actions(
            &snaps,
            &[TagAction::Replace {
                fields: FieldScope::AllTextAndCustom,
                find: "demo".into(),
                replace_with: "$1Final".into(),
                case_sensitive: false,
                use_regex: false,
            }],
        )
        .unwrap();
        assert_eq!(
            out.items[0].after.title.as_deref(),
            Some("Track_01 ($1Final)")
        );
        assert_eq!(
            out.items[0].after.custom.get("NOTE"),
            Some(&vec!["$1Final_A".into(), "$1Final_b".into()])
        );

        // Regex replacement with capture group.
        let re_out = evaluate_actions(
            &snaps,
            &[TagAction::Replace {
                fields: FieldScope::Fields(vec![TagField::Title]),
                find: r"Track_(\d+)".into(),
                replace_with: "Part $1".into(),
                case_sensitive: true,
                use_regex: true,
            }],
        )
        .unwrap();
        assert_eq!(
            re_out.items[0].after.title.as_deref(),
            Some("Part 01 (DEMO)")
        );

        // Oversized regex is rejected by MAX_REGEX_SIZE ReDoS/memory guard.
        let huge_err = evaluate_actions(
            &snaps,
            &[TagAction::Replace {
                fields: FieldScope::AllTextFields,
                find: "a{1000}{1000}".into(),
                replace_with: "b".into(),
                case_sensitive: true,
                use_regex: true,
            }],
        )
        .unwrap_err();
        assert_eq!(huge_err.code(), "invalid_template");
    }

    #[test]
    fn width_normalization_and_cleaning_actions_behave_as_designed() {
        assert_eq!(
            normalize_width("ＡＢＣ　１２３！", WidthMode::FullwidthToHalfwidthAscii),
            "ABC 123!"
        );
        assert_eq!(
            normalize_width("ABC 123!", WidthMode::HalfwidthToFullwidthAscii),
            "ＡＢＣ　１２３！"
        );
        assert_eq!(
            normalize_width("ｶﾞｷﾞｸﾞｹﾞｺﾞ ﾊﾟﾋﾟﾌﾟﾍﾟﾎﾟ ｳﾞ ｱｲｳ", WidthMode::HalfwidthKatakanaToFullwidth),
            "ガギグゲゴ パピプペポ ヴ アイウ"
        );
        assert_eq!(
            convert_case("hELLO wORLD. sECOND SENTENCE!", CaseMode::Sentence),
            "Hello world. Second sentence!"
        );

        let mut wav_snap = fake_snapshot(r"D:\a.wav", AudioFormat::Wav, TrackMetadata::default());
        wav_snap
            .diagnostics
            .wav_sync_mismatches
            .push("title".into());
        wav_snap.diagnostics.c2pa_locations.push("riff:C2PA".into());

        let mut mp3_snap = fake_snapshot(r"D:\b.mp3", AudioFormat::Mp3, TrackMetadata::default());
        mp3_snap.diagnostics.tag_containers.push("ID3v1".into());

        let out = evaluate_actions(
            &[wav_snap, mp3_snap],
            &[
                TagAction::SyncWavTags,
                TagAction::StripC2pa,
                TagAction::StripId3v1,
            ],
        )
        .unwrap();

        assert!(out.option_overrides.force_wav_sync);
        assert!(out.option_overrides.force_strip_c2pa);
        assert!(out.option_overrides.force_strip_id3v1);
        assert!(out.items[0].force_rewrite);
        assert_eq!(
            out.items[0].force_rewrite_reasons,
            vec!["sync_wav_tags", "strip_c2pa"]
        );
        assert!(out.items[1].force_rewrite);
        assert_eq!(out.items[1].force_rewrite_reasons, vec!["strip_id3v1"]);
    }

    #[test]
    fn sanitizer_replaces_forbidden_chars_and_rejects_reserved_names() {
        let hint = Path::new(r"D:\Audio\test.mp3");
        let ok = sanitize_filename_stem("AC/DC: Back*In?Black...", "_", hint).unwrap();
        assert_eq!(ok.stem, "AC_DC_ Back_In_Black");
        assert!(!ok.notes.is_empty());

        for reserved in ["CON", "nul", "COM1", "lpt9", "AUX.extra"] {
            let err = sanitize_filename_stem(reserved, "_", hint).unwrap_err();
            assert_eq!(
                err.code(),
                "rename_conflict",
                "expected conflict for {reserved}"
            );
        }
    }

    proptest! {
        /// Design doc §7.3.5: filename sanitizer never panics on arbitrary UTF-8 and
        /// every `Ok` output passes `validate_safe_path`.
        #[test]
        fn sanitizer_never_panics_and_produces_safe_windows_paths(
            raw in ".*",
        ) {
            #[cfg(windows)]
            let dir = Path::new(r"C:\Audio");
            #[cfg(not(windows))]
            let dir = Path::new("/Audio");
            let hint = dir.join("hint.wav");
            if let Ok(sanitized) = sanitize_filename_stem(&raw, "_", &hint) {
                let candidate = dir.join(format!("{}.wav", sanitized.stem));
                prop_assert!(
                    validate_safe_path(&candidate).is_ok(),
                    "sanitized path {:?} failed validate_safe_path",
                    candidate
                );
            }
        }

        /// Design doc §7.3.5: bounded regex replace never panics on arbitrary patterns/inputs.
        #[test]
        fn regex_replace_never_panics_on_arbitrary_utf8(
            pattern in ".{0,64}",
            replacement in ".{0,32}",
            title in ".{0,64}",
        ) {
            let snap = fake_snapshot(
                r"D:\a.wav",
                AudioFormat::Wav,
                TrackMetadata {
                    title: Some(title),
                    ..TrackMetadata::default()
                },
            );
            let _ = evaluate_actions(
                &[snap],
                &[TagAction::Replace {
                    fields: FieldScope::Fields(vec![TagField::Title]),
                    find: pattern,
                    replace_with: replacement,
                    case_sensitive: false,
                    use_regex: true,
                }],
            );
        }
    }
}
