//! Shared GUI/MCP preset persistence (`%APPDATA%\nayuengin\NomaYeah\presets.json`,
//! overridable via `NOMAYEAH_DATA_DIR`, design doc §4.2, §5.4, §5.5, §7.1, §8 #7).
//!
//! Stores reusable conversion, tag-template, and artwork optimization presets
//! alongside curated built-in defaults. Writes go through atomic sibling
//! replacement with ancestor symlink/reparse validation.

use std::fs;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audio::atomic::write_file_atomic;
use crate::audio::mp3::{Mp3BitrateMode, Mp3CbrKbps, Mp3VbrQuality};
use crate::audio::normalize::{FadeOutConfig, NormalizeConfig};
use crate::error::{AppError, AppResult};
use crate::metadata::actions::{FieldScope, TagAction};
use crate::metadata::journal::default_roaming_data_dir;
use crate::metadata::model::{
    ArtworkOptimizeSpec, ArtworkSquareMode, ArtworkTargetFormat, Id3v2VersionPolicy,
    MetadataWriteOptions, OggMetadataMode, PictureKind, TagPatch, WavTagPolicy,
};
use crate::pipeline::convert::{OggQuality, OutputFormat, OutputMetadataOptions};
use crate::pipeline::plan::{is_reparse_or_symlink, validate_directory_chain};
use crate::pipeline::OutputFormatKind;

/// Current on-disk `presets.json` schema version.
pub const PRESET_SCHEMA_VERSION: u32 = 1;
/// Maximum number of user-defined presets stored in `presets.json`.
pub const MAX_USER_PRESETS: usize = 256;
/// Maximum allowed byte size when reading `presets.json` (4 MiB).
pub const MAX_PRESETS_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum character length of a preset name.
pub const MAX_PRESET_NAME_LEN: usize = 100;

/// Resolves the default `presets.json` path (`%APPDATA%\nayuengin\NomaYeah\presets.json`,
/// overridable via `NOMAYEAH_DATA_DIR`).
#[must_use]
pub fn default_presets_path() -> PathBuf {
    default_roaming_data_dir().join("presets.json")
}

/// Category of a saved preset (§5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PresetKind {
    Convert,
    TagTemplate,
    Artwork,
}

impl PresetKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Convert => "convert",
            Self::TagTemplate => "tag_template",
            Self::Artwork => "artwork",
        }
    }
}

/// Filter parameter accepted by `nomayeah_list_presets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PresetKindFilter {
    Convert,
    TagTemplate,
    Artwork,
    #[default]
    All,
}

impl PresetKindFilter {
    #[must_use]
    pub const fn matches(self, kind: PresetKind) -> bool {
        match self {
            Self::All => true,
            Self::Convert => matches!(kind, PresetKind::Convert),
            Self::TagTemplate => matches!(kind, PresetKind::TagTemplate),
            Self::Artwork => matches!(kind, PresetKind::Artwork),
        }
    }
}

/// Conversion output container supported by the conversion pipeline (Phase 1: WAV/MP3/OGG/FLAC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConvertFormatName {
    Wav,
    Mp3,
    Ogg,
    Flac,
}

impl ConvertFormatName {
    #[must_use]
    pub const fn to_output_format_kind(self) -> OutputFormatKind {
        match self {
            Self::Wav => OutputFormatKind::Wav,
            Self::Mp3 => OutputFormatKind::Mp3,
            Self::Ogg => OutputFormatKind::Ogg,
            Self::Flac => OutputFormatKind::Flac,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
            Self::Ogg => "ogg",
            Self::Flac => "flac",
        }
    }
}

/// Serializable auto fade-out parameters shared by presets and MCP conversion tools.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FadeOutSpec {
    #[serde(default = "default_fade_len_ms")]
    pub len_ms: u32,
    #[serde(default = "default_fade_threshold_dbfs")]
    pub threshold_dbfs: f32,
    #[serde(default = "default_fade_window_ms")]
    pub detect_window_ms: u32,
}

impl Default for FadeOutSpec {
    fn default() -> Self {
        Self {
            len_ms: default_fade_len_ms(),
            threshold_dbfs: default_fade_threshold_dbfs(),
            detect_window_ms: default_fade_window_ms(),
        }
    }
}

impl FadeOutSpec {
    pub fn to_config(self) -> AppResult<FadeOutConfig> {
        if !(1..=10_000).contains(&self.len_ms) {
            return Err(AppError::Audio(format!(
                "fade_out.len_ms ({}) must be in 1..=10000",
                self.len_ms
            )));
        }
        if !(1..=10_000).contains(&self.detect_window_ms) {
            return Err(AppError::Audio(format!(
                "fade_out.detect_window_ms ({}) must be in 1..=10000",
                self.detect_window_ms
            )));
        }
        if !self.threshold_dbfs.is_finite() || !(-120.0..=0.0).contains(&self.threshold_dbfs) {
            return Err(AppError::Audio(format!(
                "fade_out.threshold_dbfs ({}) must be finite and in -120.0..=0.0",
                self.threshold_dbfs
            )));
        }
        Ok(FadeOutConfig {
            fade_len_ms: self.len_ms,
            threshold_dbfs: self.threshold_dbfs,
            detect_window_ms: self.detect_window_ms,
        })
    }
}

/// Serializable silence-normalization specification shared by presets and MCP tools.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NormalizeSpec {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_head_ms")]
    pub head_ms: u32,
    #[serde(default = "default_tail_ms")]
    pub tail_ms: u32,
    #[serde(default = "default_silence_threshold_dbfs")]
    pub threshold_dbfs: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_out: Option<FadeOutSpec>,
}

impl Default for NormalizeSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            head_ms: default_head_ms(),
            tail_ms: default_tail_ms(),
            threshold_dbfs: default_silence_threshold_dbfs(),
            fade_out: None,
        }
    }
}

impl NormalizeSpec {
    pub fn to_config(self) -> AppResult<Option<NormalizeConfig>> {
        if !self.enabled {
            return Ok(None);
        }
        if self.head_ms > 60_000 {
            return Err(AppError::Audio(format!(
                "normalize.head_ms ({}) exceeds 60000 ms limit",
                self.head_ms
            )));
        }
        if self.tail_ms > 60_000 {
            return Err(AppError::Audio(format!(
                "normalize.tail_ms ({}) exceeds 60000 ms limit",
                self.tail_ms
            )));
        }
        if !self.threshold_dbfs.is_finite() || !(-120.0..=0.0).contains(&self.threshold_dbfs) {
            return Err(AppError::Audio(format!(
                "normalize.threshold_dbfs ({}) must be finite and in -120.0..=0.0",
                self.threshold_dbfs
            )));
        }
        let fade_out = self.fade_out.map(FadeOutSpec::to_config).transpose()?;
        Ok(Some(NormalizeConfig {
            head_ms: self.head_ms,
            tail_ms: self.tail_ms,
            silence_threshold_dbfs: self.threshold_dbfs,
            fade_out,
        }))
    }
}

/// MP3 encoding mode for presets and MCP conversion tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mp3ModeSpec {
    #[default]
    Cbr,
    Vbr,
}

/// MP3 encoding parameters for presets and MCP conversion tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Mp3OptionsSpec {
    #[serde(default)]
    pub mode: Mp3ModeSpec,
    /// Constant bitrate in kbps (32/64/96/128/160/192/256/320). Defaults to 128 when `mode == "cbr"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kbps: Option<u16>,
    /// VBR quality 0 (best) ..= 9 (smallest). Defaults to 4 when `mode == "vbr"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u8>,
}

impl Mp3OptionsSpec {
    pub fn to_bitrate_mode(self) -> AppResult<Mp3BitrateMode> {
        match self.mode {
            Mp3ModeSpec::Cbr => {
                let kbps = self.kbps.unwrap_or(128);
                Ok(Mp3BitrateMode::Cbr(Mp3CbrKbps::from_kbps(kbps)?))
            }
            Mp3ModeSpec::Vbr => {
                let q = self.quality.unwrap_or(4);
                Ok(Mp3BitrateMode::Vbr(Mp3VbrQuality::new(q)?))
            }
        }
    }
}

/// OGG Vorbis encoding & metadata parameters for presets and MCP conversion tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OggOptionsSpec {
    /// Vorbis quality 0 (smallest) ..= 10 (best). Default: 3.
    #[serde(default = "default_ogg_quality")]
    pub quality: u8,
    /// Downmix stereo inputs to mono. Default: false.
    #[serde(default)]
    pub mono: bool,
    /// OGG metadata embedding mode. Default: `none` (minimal file size).
    #[serde(default)]
    pub metadata_mode: OggMetadataMode,
}

impl Default for OggOptionsSpec {
    fn default() -> Self {
        Self {
            quality: default_ogg_quality(),
            mono: false,
            metadata_mode: OggMetadataMode::None,
        }
    }
}

impl OggOptionsSpec {
    pub fn to_output_format(self) -> AppResult<OutputFormat> {
        Ok(OutputFormat::Ogg {
            quality: OggQuality::new(self.quality)?,
            mono: self.mono,
        })
    }
}

/// Payload for a `convert` preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConvertPresetPayload {
    #[serde(default = "default_convert_formats")]
    pub formats: Vec<ConvertFormatName>,
    #[serde(default = "default_true")]
    pub append_suffix: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename_template: Option<String>,
    #[serde(default)]
    pub normalize: NormalizeSpec,
    #[serde(default)]
    pub mp3: Mp3OptionsSpec,
    #[serde(default)]
    pub ogg: OggOptionsSpec,
    #[serde(default = "default_true")]
    pub copy_metadata: bool,
    #[serde(default)]
    pub keep_c2pa: bool,
    #[serde(default)]
    pub wav_tag_policy: WavTagPolicy,
    #[serde(default)]
    pub id3v2_version: Id3v2VersionPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_patch: Option<TagPatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transform_actions: Vec<TagAction>,
}

impl Default for ConvertPresetPayload {
    fn default() -> Self {
        Self {
            formats: default_convert_formats(),
            append_suffix: true,
            filename_template: None,
            normalize: NormalizeSpec::default(),
            mp3: Mp3OptionsSpec::default(),
            ogg: OggOptionsSpec::default(),
            copy_metadata: true,
            keep_c2pa: false,
            wav_tag_policy: WavTagPolicy::default(),
            id3v2_version: Id3v2VersionPolicy::default(),
            metadata_patch: None,
            transform_actions: Vec::new(),
        }
    }
}

impl ConvertPresetPayload {
    #[must_use]
    pub fn output_metadata_options(&self) -> OutputMetadataOptions {
        OutputMetadataOptions {
            wav_tag_policy: self.wav_tag_policy,
            id3v2_version: self.id3v2_version,
            ogg_metadata_mode: self.ogg.metadata_mode,
        }
    }

    pub fn validate(&self) -> AppResult<()> {
        if self.formats.is_empty() {
            return Err(AppError::Metadata(
                "convert preset must specify at least one output format".into(),
            ));
        }
        let _ = self.normalize.to_config()?;
        let _ = self.mp3.to_bitrate_mode()?;
        let _ = self.ogg.to_output_format()?;
        if let Some(tpl) = &self.filename_template {
            let _ = crate::metadata::Template::parse(tpl)?;
        }
        Ok(())
    }
}

/// Payload for a `tag_template` preset.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct TagTemplatePresetPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<TagPatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<TagAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename_pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_options: Option<MetadataWriteOptions>,
}

impl TagTemplatePresetPayload {
    pub fn validate(&self) -> AppResult<()> {
        if let Some(pattern) = &self.rename_pattern {
            let _ = crate::metadata::Template::parse(pattern)?;
        }
        Ok(())
    }
}

/// Payload for an `artwork` optimization preset.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ArtworkPresetPayload {
    #[serde(default)]
    pub optimize: ArtworkOptimizeSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_type: Option<PictureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ArtworkPresetPayload {
    pub fn validate(&self) -> AppResult<()> {
        if let Some(max_dim) = self.optimize.max_dimension {
            if max_dim == 0 || max_dim > crate::metadata::MAX_ARTWORK_DIMENSION {
                return Err(AppError::Metadata(format!(
                    "artwork max_dimension ({max_dim}) must be in 1..={}",
                    crate::metadata::MAX_ARTWORK_DIMENSION
                )));
            }
        }
        if let Some(q) = self.optimize.jpeg_quality {
            if !(1..=100).contains(&q) {
                return Err(AppError::Metadata(format!(
                    "artwork jpeg_quality ({q}) must be in 1..=100"
                )));
            }
        }
        Ok(())
    }
}

/// Typed preset payload matching [`PresetKind`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PresetPayload {
    Convert(Box<ConvertPresetPayload>),
    TagTemplate(Box<TagTemplatePresetPayload>),
    Artwork(Box<ArtworkPresetPayload>),
}

impl PresetPayload {
    /// Parses a raw JSON `value` strictly according to `kind` so mismatched
    /// payloads are rejected cleanly instead of matching an unintended variant.
    pub fn parse_for_kind(kind: PresetKind, value: Value) -> AppResult<Self> {
        match kind {
            PresetKind::Convert => {
                let parsed: ConvertPresetPayload = serde_json::from_value(value).map_err(|e| {
                    AppError::Metadata(format!("invalid `convert` preset payload: {e}"))
                })?;
                parsed.validate()?;
                Ok(Self::Convert(Box::new(parsed)))
            }
            PresetKind::TagTemplate => {
                let parsed: TagTemplatePresetPayload =
                    serde_json::from_value(value).map_err(|e| {
                        AppError::Metadata(format!("invalid `tag_template` preset payload: {e}"))
                    })?;
                parsed.validate()?;
                Ok(Self::TagTemplate(Box::new(parsed)))
            }
            PresetKind::Artwork => {
                let parsed: ArtworkPresetPayload = serde_json::from_value(value).map_err(|e| {
                    AppError::Metadata(format!("invalid `artwork` preset payload: {e}"))
                })?;
                parsed.validate()?;
                Ok(Self::Artwork(Box::new(parsed)))
            }
        }
    }

    pub fn validate_for_kind(&self, kind: PresetKind) -> AppResult<()> {
        match (kind, self) {
            (PresetKind::Convert, Self::Convert(p)) => p.validate(),
            (PresetKind::TagTemplate, Self::TagTemplate(p)) => p.validate(),
            (PresetKind::Artwork, Self::Artwork(p)) => p.validate(),
            _ => Err(AppError::Metadata(format!(
                "preset payload does not match kind `{}`",
                kind.as_str()
            ))),
        }
    }
}

/// One named preset returned by [`PresetStore::list`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Preset {
    pub name: String,
    pub kind: PresetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub builtin: bool,
    pub payload: PresetPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PresetFile {
    schema_version: u32,
    presets: Vec<StoredPreset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPreset {
    name: String,
    kind: PresetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    payload: Value,
}

/// Curated built-in presets available out of the box in GUI and MCP (§4.2 & §4.3.2).
#[must_use]
pub fn builtin_presets() -> Vec<Preset> {
    vec![
        Preset {
            name: "配信マスター".to_owned(),
            kind: PresetKind::Convert,
            description: Some(
                "無音正規化（冒頭 500 ms / 末尾 1000 ms）+ C2PA 除去 + WAV / MP3 CBR 320 kbps / FLAC ロスレス出力"
                    .to_owned(),
            ),
            builtin: true,
            payload: PresetPayload::Convert(Box::new(ConvertPresetPayload {
                formats: vec![
                    ConvertFormatName::Wav,
                    ConvertFormatName::Mp3,
                    ConvertFormatName::Flac,
                ],
                append_suffix: true,
                filename_template: None,
                normalize: NormalizeSpec::default(),
                mp3: Mp3OptionsSpec {
                    mode: Mp3ModeSpec::Cbr,
                    kbps: Some(320),
                    quality: None,
                },
                ogg: OggOptionsSpec::default(),
                copy_metadata: true,
                keep_c2pa: false,
                wav_tag_policy: WavTagPolicy::Id3AndListInfoSync,
                id3v2_version: Id3v2VersionPolicy::Preserve,
                metadata_patch: None,
                transform_actions: Vec::new(),
            })),
        },
        Preset {
            name: "軽量 OGG".to_owned(),
            kind: PresetKind::Convert,
            description: Some(
                "容量を抑えた軽量 OGG Vorbis（-q3・タグなし・無音正規化・C2PA 除去）".to_owned(),
            ),
            builtin: true,
            payload: PresetPayload::Convert(Box::new(ConvertPresetPayload {
                formats: vec![ConvertFormatName::Ogg],
                append_suffix: true,
                filename_template: None,
                normalize: NormalizeSpec::default(),
                mp3: Mp3OptionsSpec::default(),
                ogg: OggOptionsSpec {
                    quality: 3,
                    mono: false,
                    metadata_mode: OggMetadataMode::None,
                },
                copy_metadata: false,
                keep_c2pa: false,
                wav_tag_policy: WavTagPolicy::Id3AndListInfoSync,
                id3v2_version: Id3v2VersionPolicy::Preserve,
                metadata_patch: None,
                transform_actions: Vec::new(),
            })),
        },
        Preset {
            name: "タグ整理・C2PA 除去".to_owned(),
            kind: PresetKind::TagTemplate,
            description: Some("前後空白トリム・C2PA 一括除去・WAV id3 / LIST INFO 同期".to_owned()),
            builtin: true,
            payload: PresetPayload::TagTemplate(Box::new(TagTemplatePresetPayload {
                patch: None,
                actions: vec![
                    TagAction::TrimWhitespace {
                        fields: FieldScope::AllTextFields,
                        collapse_internal_spaces: false,
                    },
                    TagAction::StripC2pa,
                    TagAction::SyncWavTags,
                ],
                rename_pattern: None,
                write_options: Some(MetadataWriteOptions {
                    strip_c2pa: true,
                    wav_tag_policy: WavTagPolicy::Id3AndListInfoSync,
                    ..MetadataWriteOptions::default()
                }),
            })),
        },
        Preset {
            name: "配信標準ジャケット".to_owned(),
            kind: PresetKind::Artwork,
            description: Some("1400×1400 JPEG Q90 + C2PA 除去".to_owned()),
            builtin: true,
            payload: PresetPayload::Artwork(Box::new(ArtworkPresetPayload {
                optimize: ArtworkOptimizeSpec {
                    max_dimension: Some(1400),
                    square_mode: ArtworkSquareMode::None,
                    target_format: ArtworkTargetFormat::Jpeg,
                    jpeg_quality: Some(90),
                    strip_c2pa: true,
                },
                picture_type: Some(PictureKind::CoverFront),
                description: None,
            })),
        },
        Preset {
            name: "軽量ジャケット".to_owned(),
            kind: PresetKind::Artwork,
            description: Some("800×800 JPEG Q85 + C2PA 除去".to_owned()),
            builtin: true,
            payload: PresetPayload::Artwork(Box::new(ArtworkPresetPayload {
                optimize: ArtworkOptimizeSpec {
                    max_dimension: Some(800),
                    square_mode: ArtworkSquareMode::None,
                    target_format: ArtworkTargetFormat::Jpeg,
                    jpeg_quality: Some(85),
                    strip_c2pa: true,
                },
                picture_type: Some(PictureKind::CoverFront),
                description: None,
            })),
        },
    ]
}

/// Disk-backed preset store shared between the egui GUI and MCP server.
#[derive(Debug, Clone)]
pub struct PresetStore {
    path: PathBuf,
}

impl PresetStore {
    /// Opens a preset store backed by `path` (typically `<roaming_data_dir>/presets.json`).
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Opens the default per-user preset store (`%APPDATA%\nayuengin\NomaYeah\presets.json`,
    /// overridable via `NOMAYEAH_DATA_DIR`).
    #[must_use]
    pub fn open_default() -> Self {
        Self::new(default_presets_path())
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lists all presets matching `filter` (built-ins merged with user presets; user presets
    /// with the same name override the built-in entry).
    pub fn list(&self, filter: PresetKindFilter) -> AppResult<Vec<Preset>> {
        let user_presets = self.load_user_presets()?;
        let mut combined = builtin_presets();

        for user in user_presets {
            if let Some(slot) = combined.iter_mut().find(|p| p.name == user.name) {
                *slot = user;
            } else {
                combined.push(user);
            }
        }

        Ok(combined
            .into_iter()
            .filter(|preset| filter.matches(preset.kind))
            .collect())
    }

    /// Saves a user preset atomically to `presets.json`.
    pub fn save(
        &self,
        name: &str,
        kind: PresetKind,
        description: Option<String>,
        payload: Value,
        overwrite: bool,
    ) -> AppResult<Preset> {
        let normalized_name = validate_preset_name(name)?;
        let parsed_payload = PresetPayload::parse_for_kind(kind, payload)?;

        let mut user_presets = self.load_user_presets()?;
        let exists_in_user = user_presets.iter().position(|p| p.name == normalized_name);
        let exists_in_builtin = builtin_presets().iter().any(|p| p.name == normalized_name);

        if !overwrite && (exists_in_user.is_some() || exists_in_builtin) {
            return Err(AppError::Context {
                code: "preset_already_exists",
                stage: "planning",
                path: self.path.clone(),
                detail: format!(
                    "preset `{normalized_name}` already exists (pass overwrite: true to replace)"
                ),
                retryable: false,
            });
        }

        if exists_in_user.is_none() && user_presets.len() >= MAX_USER_PRESETS {
            return Err(AppError::Metadata(format!(
                "user preset limit ({MAX_USER_PRESETS}) reached"
            )));
        }

        let preset = Preset {
            name: normalized_name,
            kind,
            description: description.and_then(|d| {
                let t = d.trim();
                (!t.is_empty()).then(|| t.to_owned())
            }),
            builtin: false,
            payload: parsed_payload,
        };

        if let Some(idx) = exists_in_user {
            user_presets[idx] = preset.clone();
        } else {
            user_presets.push(preset.clone());
        }

        self.save_user_presets(&user_presets)?;
        Ok(preset)
    }

    /// Deletes a user-defined preset by name. Refuses to delete built-in presets that
    /// have no user override, and fails with `preset_not_found` if unknown.
    pub fn delete(&self, name: &str) -> AppResult<String> {
        let normalized_name = validate_preset_name(name)?;
        let mut user_presets = self.load_user_presets()?;
        let Some(pos) = user_presets.iter().position(|p| p.name == normalized_name) else {
            if builtin_presets().iter().any(|p| p.name == normalized_name) {
                return Err(AppError::Context {
                    code: "builtin_preset_immutable",
                    stage: "planning",
                    path: self.path.clone(),
                    detail: format!("cannot delete built-in preset `{normalized_name}`"),
                    retryable: false,
                });
            }
            return Err(AppError::Context {
                code: "preset_not_found",
                stage: "planning",
                path: self.path.clone(),
                detail: format!("preset `{normalized_name}` not found"),
                retryable: false,
            });
        };

        user_presets.remove(pos);
        self.save_user_presets(&user_presets)?;
        Ok(normalized_name)
    }

    fn load_user_presets(&self) -> AppResult<Vec<Preset>> {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
                    return Err(AppError::InvalidPath {
                        path: self.path.clone(),
                        detail: "presets file must be a regular non-link file".into(),
                    });
                }
                if meta.len() > MAX_PRESETS_FILE_BYTES {
                    return Err(AppError::Metadata(format!(
                        "presets file exceeds maximum size ({MAX_PRESETS_FILE_BYTES} bytes)"
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(AppError::Filesystem {
                    stage: "read",
                    path: self.path.clone(),
                    source,
                });
            }
        }

        if let Some(parent) = self.path.parent() {
            validate_directory_chain(parent)?;
        }

        let raw = fs::read(&self.path).map_err(|source| AppError::Filesystem {
            stage: "read",
            path: self.path.clone(),
            source,
        })?;
        let file: PresetFile = serde_json::from_slice(&raw).map_err(|e| {
            AppError::Metadata(format!("invalid presets.json: {e}")).at_path("read", &self.path)
        })?;

        let mut presets = Vec::with_capacity(file.presets.len());
        for entry in file.presets {
            let name = validate_preset_name(&entry.name)?;
            let payload = PresetPayload::parse_for_kind(entry.kind, entry.payload)?;
            presets.push(Preset {
                name,
                kind: entry.kind,
                description: entry.description,
                builtin: false,
                payload,
            });
        }
        Ok(presets)
    }

    fn save_user_presets(&self, presets: &[Preset]) -> AppResult<()> {
        let parent = self.path.parent().ok_or_else(|| AppError::InvalidPath {
            path: self.path.clone(),
            detail: "presets path has no parent directory".into(),
        })?;
        fs::create_dir_all(parent).map_err(|source| AppError::Filesystem {
            stage: "prepare",
            path: parent.to_path_buf(),
            source,
        })?;
        validate_directory_chain(parent)?;

        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
                return Err(AppError::InvalidPath {
                    path: self.path.clone(),
                    detail: "refusing to overwrite non-regular or symlink presets file".into(),
                });
            }
        }

        let mut stored = Vec::with_capacity(presets.len());
        for p in presets {
            let payload = serde_json::to_value(&p.payload)
                .map_err(|e| AppError::Metadata(format!("failed to serialize preset: {e}")))?;
            stored.push(StoredPreset {
                name: p.name.clone(),
                kind: p.kind,
                description: p.description.clone(),
                payload,
            });
        }

        let file = PresetFile {
            schema_version: PRESET_SCHEMA_VERSION,
            presets: stored,
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|e| AppError::Metadata(format!("failed to serialize presets.json: {e}")))?;
        write_file_atomic(&self.path, &bytes)
    }
}

fn validate_preset_name(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::Metadata("preset name must not be empty".into()));
    }
    if trimmed.chars().count() > MAX_PRESET_NAME_LEN {
        return Err(AppError::Metadata(format!(
            "preset name exceeds maximum length ({MAX_PRESET_NAME_LEN} chars)"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(AppError::Metadata(
            "preset name cannot contain control characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn default_true() -> bool {
    true
}

fn default_head_ms() -> u32 {
    500
}

fn default_tail_ms() -> u32 {
    1000
}

fn default_silence_threshold_dbfs() -> f32 {
    -60.0
}

fn default_fade_len_ms() -> u32 {
    2_000
}

fn default_fade_threshold_dbfs() -> f32 {
    -30.0
}

fn default_fade_window_ms() -> u32 {
    500
}

fn default_ogg_quality() -> u8 {
    3
}

fn default_convert_formats() -> Vec<ConvertFormatName> {
    vec![ConvertFormatName::Wav]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_builtins_and_round_trips_user_presets() {
        let dir = tempfile::tempdir().unwrap();
        let store = PresetStore::new(dir.path().join("presets.json"));

        let initial = store.list(PresetKindFilter::All).unwrap();
        assert!(initial.len() >= 5);
        assert!(initial.iter().all(|p| p.builtin));

        let saved = store
            .save(
                "My Cover 500",
                PresetKind::Artwork,
                Some("Small cover".into()),
                json!({
                    "optimize": {
                        "max_dimension": 500,
                        "target_format": "jpeg",
                        "jpeg_quality": 80,
                        "strip_c2pa": true
                    }
                }),
                false,
            )
            .unwrap();
        assert_eq!(saved.name, "My Cover 500");
        assert!(!saved.builtin);

        // Duplicate without overwrite is rejected.
        let dup_err = store
            .save(
                "My Cover 500",
                PresetKind::Artwork,
                None,
                json!({ "optimize": { "max_dimension": 600 } }),
                false,
            )
            .unwrap_err();
        assert_eq!(dup_err.code(), "preset_already_exists");

        // Overwrite succeeds.
        let updated = store
            .save(
                "My Cover 500",
                PresetKind::Artwork,
                None,
                json!({ "optimize": { "max_dimension": 600 } }),
                true,
            )
            .unwrap();
        assert_eq!(updated.name, "My Cover 500");

        let artwork_only = store.list(PresetKindFilter::Artwork).unwrap();
        assert!(artwork_only.iter().all(|p| p.kind == PresetKind::Artwork));
        assert!(artwork_only.iter().any(|p| p.name == "My Cover 500"));

        // Deleting built-in fails cleanly.
        let builtin_err = store.delete("配信マスター").unwrap_err();
        assert_eq!(builtin_err.code(), "builtin_preset_immutable");

        // Built-in "配信マスター" outputs WAV + MP3 + FLAC.
        let convert_presets = store.list(PresetKindFilter::Convert).unwrap();
        let master = convert_presets
            .iter()
            .find(|p| p.name == "配信マスター")
            .unwrap();
        let PresetPayload::Convert(master_convert) = &master.payload else {
            panic!("expected convert preset");
        };
        assert_eq!(
            master_convert.formats,
            vec![
                ConvertFormatName::Wav,
                ConvertFormatName::Mp3,
                ConvertFormatName::Flac
            ]
        );

        // User Convert preset with FLAC round-trips cleanly.
        let flac_preset = store
            .save(
                "FLAC Archive",
                PresetKind::Convert,
                Some("Lossless archive".into()),
                json!({ "formats": ["flac"], "copy_metadata": true }),
                false,
            )
            .unwrap();
        assert_eq!(flac_preset.name, "FLAC Archive");
        let loaded_flac = store
            .list(PresetKindFilter::Convert)
            .unwrap()
            .into_iter()
            .find(|p| p.name == "FLAC Archive")
            .unwrap();
        assert_eq!(
            loaded_flac.payload,
            PresetPayload::Convert(Box::new(ConvertPresetPayload {
                formats: vec![ConvertFormatName::Flac],
                ..ConvertPresetPayload::default()
            }))
        );
        assert_eq!(store.delete("FLAC Archive").unwrap(), "FLAC Archive");

        // Deleting user preset succeeds, then deleting again fails with preset_not_found.
        assert_eq!(store.delete("My Cover 500").unwrap(), "My Cover 500");
        let missing_err = store.delete("My Cover 500").unwrap_err();
        assert_eq!(missing_err.code(), "preset_not_found");
    }

    #[test]
    fn rejects_invalid_names_and_invalid_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = PresetStore::new(dir.path().join("presets.json"));

        assert!(store
            .save("   ", PresetKind::Artwork, None, json!({}), false)
            .is_err());
        assert!(store
            .save("bad\nname", PresetKind::Artwork, None, json!({}), false)
            .is_err());
        assert!(store
            .save(
                "bad_bitrate",
                PresetKind::Convert,
                None,
                json!({
                    "formats": ["mp3"],
                    "mp3": { "mode": "cbr", "kbps": 999 }
                }),
                false,
            )
            .is_err());
        assert!(store
            .save(
                "bad_quality",
                PresetKind::Artwork,
                None,
                json!({
                    "optimize": { "jpeg_quality": 0 }
                }),
                false,
            )
            .is_err());
    }
}
