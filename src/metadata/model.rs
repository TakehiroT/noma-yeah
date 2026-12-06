//! Canonical metadata types shared across codecs, conversion pipeline, GUI, and MCP.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{AppError, AppResult};

/// Audio container formats supported by Phase 1 metadata codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Wav,
    Mp3,
    Ogg,
    Flac,
}

impl AudioFormat {
    /// Detect format from a file extension (without leading dot), ASCII case-insensitive.
    #[must_use]
    pub fn from_extension(ext: &str) -> Option<Self> {
        if ext.eq_ignore_ascii_case("wav") {
            Some(Self::Wav)
        } else if ext.eq_ignore_ascii_case("mp3") {
            Some(Self::Mp3)
        } else if ext.eq_ignore_ascii_case("ogg") {
            Some(Self::Ogg)
        } else if ext.eq_ignore_ascii_case("flac") {
            Some(Self::Flac)
        } else {
            None
        }
    }

    /// Detect format from a path's extension.
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        path.extension()
            .and_then(|ext| ext.to_str())
            .and_then(Self::from_extension)
    }

    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
            Self::Ogg => "ogg",
            Self::Flac => "flac",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.extension()
    }
}

/// Picture role matching ID3v2 APIC / FLAC PICTURE type codes (0..=20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PictureKind {
    Other,
    Icon,
    OtherIcon,
    #[default]
    CoverFront,
    CoverBack,
    Leaflet,
    Media,
    LeadArtist,
    Artist,
    Conductor,
    Band,
    Composer,
    Lyricist,
    RecordingLocation,
    DuringRecording,
    DuringPerformance,
    ScreenCapture,
    BrightFish,
    Illustration,
    BandLogo,
    PublisherLogo,
}

impl PictureKind {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Other => 0,
            Self::Icon => 1,
            Self::OtherIcon => 2,
            Self::CoverFront => 3,
            Self::CoverBack => 4,
            Self::Leaflet => 5,
            Self::Media => 6,
            Self::LeadArtist => 7,
            Self::Artist => 8,
            Self::Conductor => 9,
            Self::Band => 10,
            Self::Composer => 11,
            Self::Lyricist => 12,
            Self::RecordingLocation => 13,
            Self::DuringRecording => 14,
            Self::DuringPerformance => 15,
            Self::ScreenCapture => 16,
            Self::BrightFish => 17,
            Self::Illustration => 18,
            Self::BandLogo => 19,
            Self::PublisherLogo => 20,
        }
    }

    #[must_use]
    pub const fn from_u8(code: u8) -> Self {
        match code {
            0 => Self::Other,
            1 => Self::Icon,
            2 => Self::OtherIcon,
            3 => Self::CoverFront,
            4 => Self::CoverBack,
            5 => Self::Leaflet,
            6 => Self::Media,
            7 => Self::LeadArtist,
            8 => Self::Artist,
            9 => Self::Conductor,
            10 => Self::Band,
            11 => Self::Composer,
            12 => Self::Lyricist,
            13 => Self::RecordingLocation,
            14 => Self::DuringRecording,
            15 => Self::DuringPerformance,
            16 => Self::ScreenCapture,
            17 => Self::BrightFish,
            18 => Self::Illustration,
            19 => Self::BandLogo,
            20 => Self::PublisherLogo,
            _ => Self::Other,
        }
    }

    pub(crate) fn from_lofty(picture_type: lofty::picture::PictureType) -> Self {
        Self::from_u8(picture_type.as_u8())
    }

    pub(crate) fn to_lofty(self) -> lofty::picture::PictureType {
        lofty::picture::PictureType::from_u8(self.as_u8())
    }
}

/// One embedded cover artwork entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PictureSlot {
    pub picture_type: PictureKind,
    pub mime_type: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_bytes: Option<Vec<u8>>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: usize,
    pub sha256: String,
    pub has_c2pa: bool,
}

impl PictureSlot {
    /// Returns a clone with `raw_bytes` cleared (used for compact metadata responses).
    #[must_use]
    pub fn without_raw_bytes(&self) -> Self {
        let mut copy = self.clone();
        copy.raw_bytes = None;
        copy
    }

    /// Allocation-free equality matching [`PictureSummary`] fields.
    #[must_use]
    pub fn summary_eq(&self, other: &Self) -> bool {
        self.picture_type == other.picture_type
            && self.mime_type == other.mime_type
            && self.description == other.description
            && self.width == other.width
            && self.height == other.height
            && self.byte_len == other.byte_len
            && self.sha256 == other.sha256
            && self.has_c2pa == other.has_c2pa
    }

    /// Fast equality check that avoids scanning multi-MB `raw_bytes` when
    /// `sha256` is populated (falls back to full byte comparison if empty).
    #[must_use]
    pub fn fast_eq(&self, other: &Self) -> bool {
        self.summary_eq(other)
            && self.raw_bytes.is_some() == other.raw_bytes.is_some()
            && (!self.sha256.is_empty() || self.raw_bytes == other.raw_bytes)
    }

    /// Returns a lightweight summary without image payload bytes.
    #[must_use]
    pub fn summary(&self) -> PictureSummary {
        PictureSummary {
            picture_type: self.picture_type,
            mime_type: self.mime_type.clone(),
            description: self.description.clone(),
            width: self.width,
            height: self.height,
            byte_len: self.byte_len,
            sha256: self.sha256.clone(),
            has_c2pa: self.has_c2pa,
        }
    }
}

/// Lightweight artwork metadata used in diffs and compact summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PictureSummary {
    pub picture_type: PictureKind,
    pub mime_type: String,
    pub description: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: usize,
    pub sha256: String,
    pub has_c2pa: bool,
}

/// Canonical track metadata across WAV, MP3, OGG Vorbis, and FLAC.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrackMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    /// ISO-8601 partial date ("YYYY" or "YYYY-MM-DD") recommended; free strings preserved.
    pub date: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub comment: Option<String>,
    pub lyrics: Option<String>,
    pub bpm: Option<u32>,
    pub initial_key: Option<String>,
    pub copyright: Option<String>,
    pub publisher: Option<String>,
    pub isrc: Option<String>,
    pub encoder: Option<String>,
    /// Extended/custom tags keyed by normalized uppercase name, preserving multiple values.
    #[serde(default)]
    pub custom: BTreeMap<String, Vec<String>>,
    /// Embedded cover artwork entries.
    #[serde(default)]
    pub pictures: Vec<PictureSlot>,
}

impl TrackMetadata {
    /// Normalize an extended tag key (trim surrounding whitespace, ASCII uppercase).
    #[must_use]
    pub fn normalize_custom_key(key: &str) -> String {
        key.trim().to_ascii_uppercase()
    }

    /// Allocation-free equality check matching `self == other` without
    /// byte-comparing multi-MB `PictureSlot::raw_bytes` when `sha256` is present.
    #[must_use]
    pub fn fast_eq(&self, other: &Self) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.album_artist == other.album_artist
            && self.track_number == other.track_number
            && self.track_total == other.track_total
            && self.disc_number == other.disc_number
            && self.disc_total == other.disc_total
            && self.date == other.date
            && self.genre == other.genre
            && self.composer == other.composer
            && self.comment == other.comment
            && self.lyrics == other.lyrics
            && self.bpm == other.bpm
            && self.initial_key == other.initial_key
            && self.copyright == other.copyright
            && self.publisher == other.publisher
            && self.isrc == other.isrc
            && self.encoder == other.encoder
            && self.custom == other.custom
            && self.pictures.len() == other.pictures.len()
            && self
                .pictures
                .iter()
                .zip(&other.pictures)
                .all(|(a, b)| a.fast_eq(b))
    }

    /// Counts individual field changes plus artwork change (0 or 1) between
    /// `self` and `other`, matching [`FileDiff::compute`] with zero allocations
    /// in the common unchanged case.
    #[must_use]
    pub fn diff_item_count(&self, other: &Self) -> usize {
        let mut count = usize::from(self.title != other.title)
            + usize::from(self.artist != other.artist)
            + usize::from(self.album != other.album)
            + usize::from(self.album_artist != other.album_artist)
            + usize::from(self.track_number != other.track_number)
            + usize::from(self.track_total != other.track_total)
            + usize::from(self.disc_number != other.disc_number)
            + usize::from(self.disc_total != other.disc_total)
            + usize::from(self.date != other.date)
            + usize::from(self.genre != other.genre)
            + usize::from(self.composer != other.composer)
            + usize::from(self.comment != other.comment)
            + usize::from(self.lyrics != other.lyrics)
            + usize::from(self.bpm != other.bpm)
            + usize::from(self.initial_key != other.initial_key)
            + usize::from(self.copyright != other.copyright)
            + usize::from(self.publisher != other.publisher)
            + usize::from(self.isrc != other.isrc)
            + usize::from(self.encoder != other.encoder);

        if self.custom != other.custom {
            for (key, b_vals) in &self.custom {
                match other.custom.get(key) {
                    Some(a_vals) if a_vals == b_vals => {}
                    Some(a_vals) => {
                        if b_vals.join("; ") != a_vals.join("; ") {
                            count += 1;
                        }
                    }
                    None => count += 1,
                }
            }
            for key in other.custom.keys() {
                if !self.custom.contains_key(key) {
                    count += 1;
                }
            }
        }

        if self.pictures_differ(other) {
            count += 1;
        }
        count
    }

    /// Whether the two sets of pictures differ, as [`Self::diff_item_count`] counts it.
    #[must_use]
    pub fn pictures_differ(&self, other: &Self) -> bool {
        self.pictures.len() != other.pictures.len()
            || self
                .pictures
                .iter()
                .zip(&other.pictures)
                .any(|(a, b)| !a.summary_eq(b))
    }

    /// Returns `true` when all standard fields, custom tags, and pictures are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
            && self.album_artist.is_none()
            && self.track_number.is_none()
            && self.track_total.is_none()
            && self.disc_number.is_none()
            && self.disc_total.is_none()
            && self.date.is_none()
            && self.genre.is_none()
            && self.composer.is_none()
            && self.comment.is_none()
            && self.lyrics.is_none()
            && self.bpm.is_none()
            && self.initial_key.is_none()
            && self.copyright.is_none()
            && self.publisher.is_none()
            && self.isrc.is_none()
            && self.encoder.is_none()
            && self.custom.is_empty()
            && self.pictures.is_empty()
    }

    /// Returns a clone with all picture `raw_bytes` omitted.
    #[must_use]
    pub fn without_picture_bytes(&self) -> Self {
        let mut copy = self.clone();
        for pic in &mut copy.pictures {
            pic.raw_bytes = None;
        }
        copy
    }

    /// Applies all non-picture field patches in `patch` to `self`.
    pub fn apply_field_patches(&mut self, patch: &TagPatch) {
        patch.title.apply_to(&mut self.title);
        patch.artist.apply_to(&mut self.artist);
        patch.album.apply_to(&mut self.album);
        patch.album_artist.apply_to(&mut self.album_artist);
        patch.track_number.apply_to(&mut self.track_number);
        patch.track_total.apply_to(&mut self.track_total);
        patch.disc_number.apply_to(&mut self.disc_number);
        patch.disc_total.apply_to(&mut self.disc_total);
        patch.date.apply_to(&mut self.date);
        patch.genre.apply_to(&mut self.genre);
        patch.composer.apply_to(&mut self.composer);
        patch.comment.apply_to(&mut self.comment);
        patch.lyrics.apply_to(&mut self.lyrics);
        patch.bpm.apply_to(&mut self.bpm);
        patch.initial_key.apply_to(&mut self.initial_key);
        patch.copyright.apply_to(&mut self.copyright);
        patch.publisher.apply_to(&mut self.publisher);
        patch.isrc.apply_to(&mut self.isrc);
        patch.encoder.apply_to(&mut self.encoder);

        for (raw_key, field_patch) in &patch.custom {
            let key = Self::normalize_custom_key(raw_key);
            if key.is_empty() {
                continue;
            }
            match field_patch {
                FieldPatch::Keep => {}
                FieldPatch::Set(values) => {
                    let filtered: Vec<String> =
                        values.iter().filter(|v| !v.is_empty()).cloned().collect();
                    if filtered.is_empty() {
                        self.custom.remove(&key);
                    } else {
                        self.custom.insert(key, filtered);
                    }
                }
                FieldPatch::Clear => {
                    self.custom.remove(&key);
                }
            }
        }
    }
}

/// Three-state field patch shared by multi-select GUI editing, conversion overlays, and MCP.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum FieldPatch<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}

impl<T> FieldPatch<T> {
    #[must_use]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    pub fn apply_to(&self, target: &mut Option<T>)
    where
        T: Clone,
    {
        match self {
            Self::Keep => {}
            Self::Set(value) => *target = Some(value.clone()),
            Self::Clear => *target = None,
        }
    }

    /// Overlay `higher` on top of `self` (last non-`Keep` wins).
    pub fn merge_over(&mut self, higher: Self) {
        if !higher.is_keep() {
            *self = higher;
        }
    }
}

/// Image input accepted by artwork operations (local path, Base64 payload, or raw bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ImageInput {
    Path {
        path: PathBuf,
    },
    Base64 {
        base64: String,
        mime_type: String,
    },
    Bytes {
        bytes: Vec<u8>,
        #[serde(default)]
        mime_type: Option<String>,
    },
}

/// How non-square artwork is handled during optimization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkSquareMode {
    #[default]
    None,
    CropCenter,
    Pad,
}

/// Target encoding format for artwork optimization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkTargetFormat {
    #[default]
    Keep,
    Jpeg,
    Png,
}

fn default_true() -> bool {
    true
}

fn default_flac_padding() -> u32 {
    4096
}

/// Parameters for resizing, re-encoding, and cleaning cover artwork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArtworkOptimizeSpec {
    #[serde(default)]
    pub max_dimension: Option<u32>,
    #[serde(default)]
    pub square_mode: ArtworkSquareMode,
    #[serde(default)]
    pub target_format: ArtworkTargetFormat,
    #[serde(default)]
    pub jpeg_quality: Option<u8>,
    #[serde(default = "default_true")]
    pub strip_c2pa: bool,
}

impl Default for ArtworkOptimizeSpec {
    fn default() -> Self {
        Self {
            max_dimension: Some(1000),
            square_mode: ArtworkSquareMode::None,
            target_format: ArtworkTargetFormat::Jpeg,
            jpeg_quality: Some(85),
            strip_c2pa: true,
        }
    }
}

/// Declarative artwork mutation patch.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PicturePatch {
    #[default]
    Keep,
    /// Replace CoverFront artwork while keeping other picture roles intact.
    ReplaceFront {
        image: ImageInput,
        #[serde(default)]
        optimize: Option<ArtworkOptimizeSpec>,
    },
    /// Replace all existing pictures with a single image.
    ReplaceAll {
        #[serde(default)]
        picture_type: PictureKind,
        #[serde(default)]
        description: String,
        image: ImageInput,
        #[serde(default)]
        optimize: Option<ArtworkOptimizeSpec>,
    },
    /// Append a new picture at the end.
    Add {
        #[serde(default)]
        picture_type: PictureKind,
        #[serde(default)]
        description: String,
        image: ImageInput,
        #[serde(default)]
        optimize: Option<ArtworkOptimizeSpec>,
    },
    /// Remove pictures at the specified zero-based indices.
    RemoveIndices { indices: Vec<usize> },
    /// Remove all pictures matching any of the given roles.
    RemoveTypes { picture_types: Vec<PictureKind> },
    /// Remove all embedded pictures.
    ClearAll,
    /// Re-encode / resize / strip C2PA on existing embedded pictures.
    OptimizeExisting { optimize: ArtworkOptimizeSpec },
}

impl PicturePatch {
    #[must_use]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

/// Declarative patch over a [`TrackMetadata`] record.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct TagPatch {
    #[serde(default)]
    pub title: FieldPatch<String>,
    #[serde(default)]
    pub artist: FieldPatch<String>,
    #[serde(default)]
    pub album: FieldPatch<String>,
    #[serde(default)]
    pub album_artist: FieldPatch<String>,
    #[serde(default)]
    pub track_number: FieldPatch<u32>,
    #[serde(default)]
    pub track_total: FieldPatch<u32>,
    #[serde(default)]
    pub disc_number: FieldPatch<u32>,
    #[serde(default)]
    pub disc_total: FieldPatch<u32>,
    #[serde(default)]
    pub date: FieldPatch<String>,
    #[serde(default)]
    pub genre: FieldPatch<String>,
    #[serde(default)]
    pub composer: FieldPatch<String>,
    #[serde(default)]
    pub comment: FieldPatch<String>,
    #[serde(default)]
    pub lyrics: FieldPatch<String>,
    #[serde(default)]
    pub bpm: FieldPatch<u32>,
    #[serde(default)]
    pub initial_key: FieldPatch<String>,
    #[serde(default)]
    pub copyright: FieldPatch<String>,
    #[serde(default)]
    pub publisher: FieldPatch<String>,
    #[serde(default)]
    pub isrc: FieldPatch<String>,
    #[serde(default)]
    pub encoder: FieldPatch<String>,
    #[serde(default)]
    pub custom: BTreeMap<String, FieldPatch<Vec<String>>>,
    #[serde(default)]
    pub pictures: PicturePatch,
}

impl TagPatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.title.is_keep()
            && self.artist.is_keep()
            && self.album.is_keep()
            && self.album_artist.is_keep()
            && self.track_number.is_keep()
            && self.track_total.is_keep()
            && self.disc_number.is_keep()
            && self.disc_total.is_keep()
            && self.date.is_keep()
            && self.genre.is_keep()
            && self.composer.is_keep()
            && self.comment.is_keep()
            && self.lyrics.is_keep()
            && self.bpm.is_keep()
            && self.initial_key.is_keep()
            && self.copyright.is_keep()
            && self.publisher.is_keep()
            && self.isrc.is_keep()
            && self.encoder.is_keep()
            && self.custom.values().all(FieldPatch::is_keep)
            && self.pictures.is_keep()
    }

    /// Composes `higher` over `self` (non-`Keep` fields in `higher` win).
    #[must_use]
    pub fn merge(&self, higher: &Self) -> Self {
        let mut out = self.clone();
        out.title.merge_over(higher.title.clone());
        out.artist.merge_over(higher.artist.clone());
        out.album.merge_over(higher.album.clone());
        out.album_artist.merge_over(higher.album_artist.clone());
        out.track_number.merge_over(higher.track_number.clone());
        out.track_total.merge_over(higher.track_total.clone());
        out.disc_number.merge_over(higher.disc_number.clone());
        out.disc_total.merge_over(higher.disc_total.clone());
        out.date.merge_over(higher.date.clone());
        out.genre.merge_over(higher.genre.clone());
        out.composer.merge_over(higher.composer.clone());
        out.comment.merge_over(higher.comment.clone());
        out.lyrics.merge_over(higher.lyrics.clone());
        out.bpm.merge_over(higher.bpm.clone());
        out.initial_key.merge_over(higher.initial_key.clone());
        out.copyright.merge_over(higher.copyright.clone());
        out.publisher.merge_over(higher.publisher.clone());
        out.isrc.merge_over(higher.isrc.clone());
        out.encoder.merge_over(higher.encoder.clone());
        let mut normalized_custom: BTreeMap<String, FieldPatch<Vec<String>>> = BTreeMap::new();
        for (key, value) in &out.custom {
            let norm = TrackMetadata::normalize_custom_key(key);
            if norm.is_empty() || value.is_keep() {
                continue;
            }
            normalized_custom.insert(norm, value.clone());
        }
        for (key, value) in &higher.custom {
            let norm = TrackMetadata::normalize_custom_key(key);
            if norm.is_empty() || value.is_keep() {
                continue;
            }
            normalized_custom.insert(norm, value.clone());
        }
        out.custom = normalized_custom;
        if !higher.pictures.is_keep() {
            out.pictures = higher.pictures.clone();
        }
        out
    }
}

/// Optimistic concurrency token computed from file size, modification timestamp,
/// and a fast SHA-256 over the first 64 KiB + last 64 KiB + length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileRevision {
    pub byte_len: u64,
    pub modified_unix_ns: i128,
    pub fingerprint: String,
}

const FINGERPRINT_WINDOW: usize = 64 * 1024;

impl FileRevision {
    /// Compute the revision token for an existing file on disk.
    pub fn from_path(path: &Path) -> AppResult<Self> {
        let mut file = File::open(path).map_err(|source| AppError::Filesystem {
            stage: "read",
            path: path.to_path_buf(),
            source,
        })?;
        let meta = file.metadata().map_err(|source| AppError::Filesystem {
            stage: "read",
            path: path.to_path_buf(),
            source,
        })?;
        let byte_len = meta.len();
        let modified_unix_ns = meta
            .modified()
            .ok()
            .map(system_time_to_unix_ns)
            .unwrap_or(0);

        let head_len = (byte_len as usize).min(FINGERPRINT_WINDOW);
        let mut head = vec![0_u8; head_len];
        file.read_exact(&mut head)
            .map_err(|source| AppError::Filesystem {
                stage: "read",
                path: path.to_path_buf(),
                source,
            })?;

        let tail = if byte_len > FINGERPRINT_WINDOW as u64 {
            let mut tail_buf = vec![0_u8; FINGERPRINT_WINDOW];
            file.seek(SeekFrom::Start(byte_len - FINGERPRINT_WINDOW as u64))
                .and_then(|_| file.read_exact(&mut tail_buf))
                .map_err(|source| AppError::Filesystem {
                    stage: "read",
                    path: path.to_path_buf(),
                    source,
                })?;
            tail_buf
        } else {
            head.clone()
        };

        Ok(Self {
            byte_len,
            modified_unix_ns,
            fingerprint: compute_fast_fingerprint(&head, &tail, byte_len),
        })
    }

    /// Compute the same revision token directly from an in-memory buffer.
    #[must_use]
    pub fn from_bytes(bytes: &[u8], modified_unix_ns: i128) -> Self {
        let byte_len = bytes.len() as u64;
        let head = &bytes[..bytes.len().min(FINGERPRINT_WINDOW)];
        let tail = &bytes[bytes.len().saturating_sub(FINGERPRINT_WINDOW)..];
        Self {
            byte_len,
            modified_unix_ns,
            fingerprint: compute_fast_fingerprint(head, tail, byte_len),
        }
    }
}

fn system_time_to_unix_ns(time: std::time::SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => dur.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    }
}

fn compute_fast_fingerprint(head: &[u8], tail: &[u8], byte_len: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(head);
    hasher.update(tail);
    hasher.update(byte_len.to_le_bytes());
    hex_encode(&hasher.finalize())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Audio stream technical properties captured alongside tags.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct AudioStreamInfo {
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bits_per_sample: Option<u16>,
    pub bitrate_kbps: Option<u32>,
    pub duration_ms: Option<u64>,
}

/// Container-level diagnostics surfaced to GUI and MCP.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ContainerDiagnostics {
    /// Detected tag container labels (e.g., "RIFF LIST/INFO", "RIFF id3 (ID3v2.3)", "ID3v2.4").
    pub tag_containers: Vec<String>,
    /// WAV top-level RIFF chunk IDs (empty for non-WAV formats).
    pub riff_chunks: Vec<String>,
    /// Field names where WAV `id3 ` and `LIST/INFO` disagree.
    pub wav_sync_mismatches: Vec<String>,
    /// Structural locations where C2PA was detected (e.g., "riff:C2PA", "id3:GEOB", "picture[0]:png_cabx").
    pub c2pa_locations: Vec<String>,
    /// Non-standard structure notices (e.g., ID3v2.2 detected, FLAC leading ID3v2 detected).
    pub warnings: Vec<String>,
}

/// Full read snapshot of an audio file's metadata, stream info, revision, and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileMetadataSnapshot {
    pub path: PathBuf,
    pub format: AudioFormat,
    pub revision: FileRevision,
    pub audio_info: AudioStreamInfo,
    pub metadata: TrackMetadata,
    pub diagnostics: ContainerDiagnostics,
}

impl FileMetadataSnapshot {
    /// Returns a clone with raw picture bytes stripped (for compact MCP responses).
    #[must_use]
    pub fn without_picture_bytes(&self) -> Self {
        let mut copy = self.clone();
        copy.metadata = copy.metadata.without_picture_bytes();
        copy
    }
}

/// Single field difference between two [`TrackMetadata`] values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FieldDiff {
    pub field: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Complete before/after diff for one file, including picture changes and C2PA removals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileDiff {
    pub path: PathBuf,
    pub field_changes: Vec<FieldDiff>,
    pub pictures_before: Vec<PictureSummary>,
    pub pictures_after: Vec<PictureSummary>,
    pub pictures_changed: bool,
    pub c2pa_removals: Vec<String>,
    pub warnings: Vec<String>,
}

impl FileDiff {
    /// Computes the field-level and artwork-level diff between `before` and `after`.
    #[must_use]
    pub fn compute(
        path: PathBuf,
        before: &TrackMetadata,
        after: &TrackMetadata,
        c2pa_removals: Vec<String>,
        warnings: Vec<String>,
    ) -> Self {
        fn push_str(out: &mut Vec<FieldDiff>, name: &str, b: Option<&String>, a: Option<&String>) {
            if b != a {
                out.push(FieldDiff {
                    field: name.to_owned(),
                    before: b.cloned(),
                    after: a.cloned(),
                });
            }
        }
        fn push_u32(out: &mut Vec<FieldDiff>, name: &str, b: Option<u32>, a: Option<u32>) {
            if b != a {
                out.push(FieldDiff {
                    field: name.to_owned(),
                    before: b.map(|v| v.to_string()),
                    after: a.map(|v| v.to_string()),
                });
            }
        }

        let mut field_changes = Vec::new();
        push_str(
            &mut field_changes,
            "title",
            before.title.as_ref(),
            after.title.as_ref(),
        );
        push_str(
            &mut field_changes,
            "artist",
            before.artist.as_ref(),
            after.artist.as_ref(),
        );
        push_str(
            &mut field_changes,
            "album",
            before.album.as_ref(),
            after.album.as_ref(),
        );
        push_str(
            &mut field_changes,
            "album_artist",
            before.album_artist.as_ref(),
            after.album_artist.as_ref(),
        );
        push_u32(
            &mut field_changes,
            "track_number",
            before.track_number,
            after.track_number,
        );
        push_u32(
            &mut field_changes,
            "track_total",
            before.track_total,
            after.track_total,
        );
        push_u32(
            &mut field_changes,
            "disc_number",
            before.disc_number,
            after.disc_number,
        );
        push_u32(
            &mut field_changes,
            "disc_total",
            before.disc_total,
            after.disc_total,
        );
        push_str(
            &mut field_changes,
            "date",
            before.date.as_ref(),
            after.date.as_ref(),
        );
        push_str(
            &mut field_changes,
            "genre",
            before.genre.as_ref(),
            after.genre.as_ref(),
        );
        push_str(
            &mut field_changes,
            "composer",
            before.composer.as_ref(),
            after.composer.as_ref(),
        );
        push_str(
            &mut field_changes,
            "comment",
            before.comment.as_ref(),
            after.comment.as_ref(),
        );
        push_str(
            &mut field_changes,
            "lyrics",
            before.lyrics.as_ref(),
            after.lyrics.as_ref(),
        );
        push_u32(&mut field_changes, "bpm", before.bpm, after.bpm);
        push_str(
            &mut field_changes,
            "initial_key",
            before.initial_key.as_ref(),
            after.initial_key.as_ref(),
        );
        push_str(
            &mut field_changes,
            "copyright",
            before.copyright.as_ref(),
            after.copyright.as_ref(),
        );
        push_str(
            &mut field_changes,
            "publisher",
            before.publisher.as_ref(),
            after.publisher.as_ref(),
        );
        push_str(
            &mut field_changes,
            "isrc",
            before.isrc.as_ref(),
            after.isrc.as_ref(),
        );
        push_str(
            &mut field_changes,
            "encoder",
            before.encoder.as_ref(),
            after.encoder.as_ref(),
        );

        if before.custom != after.custom {
            for (key, b_vals) in &before.custom {
                let a_vals = after.custom.get(key);
                if a_vals == Some(b_vals) {
                    continue;
                }
                let b = Some(b_vals.join("; "));
                let a = a_vals.map(|v| v.join("; "));
                if b != a {
                    field_changes.push(FieldDiff {
                        field: format!("custom.{key}"),
                        before: b,
                        after: a,
                    });
                }
            }
            for (key, a_vals) in &after.custom {
                if before.custom.contains_key(key) {
                    continue;
                }
                field_changes.push(FieldDiff {
                    field: format!("custom.{key}"),
                    before: None,
                    after: Some(a_vals.join("; ")),
                });
            }
        }

        let pictures_before: Vec<PictureSummary> =
            before.pictures.iter().map(PictureSlot::summary).collect();
        let pictures_after: Vec<PictureSummary> =
            after.pictures.iter().map(PictureSlot::summary).collect();
        let pictures_changed = pictures_before != pictures_after;

        Self {
            path,
            field_changes,
            pictures_before,
            pictures_after,
            pictures_changed,
            c2pa_removals,
            warnings,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.field_changes.is_empty() && !self.pictures_changed && self.c2pa_removals.is_empty()
    }
}

/// Policy controlling which ID3v2 version is written for MP3 and WAV `id3 ` chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Id3v2VersionPolicy {
    /// Keep existing ID3v2.3 or ID3v2.4; newly created tags (and upgraded ID3v2.2) use ID3v2.4 UTF-8.
    #[default]
    Preserve,
    /// Always write ID3v2.4 (UTF-8).
    V24Utf8,
    /// Always write ID3v2.3 (UTF-16 for non-Latin1 strings).
    V23Utf16,
}

/// Policy controlling ID3v1 tags when editing MP3 files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Id3v1Policy {
    #[default]
    KeepUntouched,
    Sync,
    Strip,
}

/// Policy controlling how WAV `id3 ` and `LIST/INFO` chunks are updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WavTagPolicy {
    #[default]
    Id3AndListInfoSync,
    Id3Only,
    ListInfoOnly,
}

/// Controls whether OGG conversion output embeds Vorbis comments / artwork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OggMetadataMode {
    #[default]
    None,
    TextOnly,
    Full,
}

/// Per-write options shared by direct metadata editing and conversion pipelines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetadataWriteOptions {
    #[serde(default)]
    pub wav_tag_policy: WavTagPolicy,
    #[serde(default)]
    pub id3v2_version: Id3v2VersionPolicy,
    #[serde(default)]
    pub id3v1_policy: Id3v1Policy,
    /// Strip C2PA manifest stores by default (design doc §8 #5).
    #[serde(default = "default_true")]
    pub strip_c2pa: bool,
    /// Strip non-standard leading ID3v2 tag on FLAC save.
    #[serde(default)]
    pub strip_flac_id3v2: bool,
    /// Preferred FLAC PADDING block size in bytes when adding padding (default 4096).
    #[serde(default = "default_flac_padding")]
    pub flac_padding_bytes: u32,
}

impl Default for MetadataWriteOptions {
    fn default() -> Self {
        Self {
            wav_tag_policy: WavTagPolicy::Id3AndListInfoSync,
            id3v2_version: Id3v2VersionPolicy::Preserve,
            id3v1_policy: Id3v1Policy::KeepUntouched,
            strip_c2pa: true,
            strip_flac_id3v2: false,
            flac_padding_bytes: default_flac_padding(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_format_matches_extensions_case_insensitively() {
        assert_eq!(AudioFormat::from_extension("wav"), Some(AudioFormat::Wav));
        assert_eq!(AudioFormat::from_extension("WAV"), Some(AudioFormat::Wav));
        assert_eq!(AudioFormat::from_extension("Mp3"), Some(AudioFormat::Mp3));
        assert_eq!(AudioFormat::from_extension("ogg"), Some(AudioFormat::Ogg));
        assert_eq!(AudioFormat::from_extension("FLAC"), Some(AudioFormat::Flac));
        assert_eq!(AudioFormat::from_extension("m4a"), None);
    }

    #[test]
    fn picture_kind_round_trips_all_standard_codes() {
        for code in 0..=20_u8 {
            let kind = PictureKind::from_u8(code);
            assert_eq!(kind.as_u8(), code);
            assert_eq!(PictureKind::from_lofty(kind.to_lofty()), kind);
        }
        assert_eq!(PictureKind::from_u8(99), PictureKind::Other);
    }

    #[test]
    fn tag_patch_partial_json_deserializes_and_merges_with_last_write_wins() {
        let json = r#"{
            "album": { "op": "set", "value": "Winter EP" },
            "comment": { "op": "clear" },
            "custom": {
                "mood": { "op": "set", "value": ["Calm", "Ambient"] }
            }
        }"#;
        let base: TagPatch = serde_json::from_str(json).expect("deserialize TagPatch");
        assert_eq!(base.album, FieldPatch::Set("Winter EP".into()));
        assert_eq!(base.comment, FieldPatch::Clear);
        assert!(base.title.is_keep());
        assert!(base.pictures.is_keep());

        let override_patch = TagPatch {
            title: FieldPatch::Set("Opening".into()),
            album: FieldPatch::Keep,
            ..TagPatch::default()
        };
        let merged = base.merge(&override_patch);
        assert_eq!(merged.title, FieldPatch::Set("Opening".into()));
        assert_eq!(merged.album, FieldPatch::Set("Winter EP".into()));
        assert_eq!(merged.comment, FieldPatch::Clear);

        let mut meta = TrackMetadata {
            title: Some("Old".into()),
            comment: Some("Drop me".into()),
            ..TrackMetadata::default()
        };
        meta.apply_field_patches(&merged);
        assert_eq!(meta.title.as_deref(), Some("Opening"));
        assert_eq!(meta.album.as_deref(), Some("Winter EP"));
        assert_eq!(meta.comment, None);
        assert_eq!(
            meta.custom.get("MOOD"),
            Some(&vec!["Calm".to_owned(), "Ambient".to_owned()])
        );
    }

    #[test]
    fn file_revision_matches_between_path_and_memory_for_small_and_large_files() {
        let dir = tempfile::tempdir().unwrap();
        for size in [0_usize, 17, 65_536, 200_000] {
            let bytes: Vec<u8> = (0..size)
                .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
                .collect();
            let path = dir.path().join(format!("sample_{size}.bin"));
            std::fs::write(&path, &bytes).unwrap();
            let from_disk = FileRevision::from_path(&path).unwrap();
            let from_mem = FileRevision::from_bytes(&bytes, from_disk.modified_unix_ns);
            assert_eq!(from_disk, from_mem, "mismatch for size {size}");
        }
    }

    #[test]
    fn file_diff_reports_field_and_custom_changes() {
        let before = TrackMetadata {
            title: Some("Old".into()),
            track_number: Some(1),
            custom: BTreeMap::from([("KEY_A".into(), vec!["v1".into()])]),
            ..TrackMetadata::default()
        };
        let after = TrackMetadata {
            title: Some("New".into()),
            track_number: Some(1),
            custom: BTreeMap::from([("KEY_A".into(), vec!["v2".into()])]),
            ..TrackMetadata::default()
        };
        let diff = FileDiff::compute(PathBuf::from("a.wav"), &before, &after, vec![], vec![]);
        assert!(!diff.is_empty());
        assert_eq!(diff.field_changes.len(), 2);
        assert_eq!(diff.field_changes[0].field, "title");
        assert_eq!(diff.field_changes[1].field, "custom.KEY_A");
    }

    #[test]
    fn fast_eq_and_diff_item_count_agree_with_full_equality_and_file_diff() {
        let pic_a = PictureSlot {
            picture_type: PictureKind::CoverFront,
            mime_type: "image/png".into(),
            description: "Cover".into(),
            raw_bytes: Some(vec![1, 2, 3, 4]),
            width: Some(2),
            height: Some(2),
            byte_len: 4,
            sha256: sha256_hex(&[1, 2, 3, 4]),
            has_c2pa: false,
        };
        let pic_b = PictureSlot {
            raw_bytes: Some(vec![5, 6, 7, 8]),
            sha256: sha256_hex(&[5, 6, 7, 8]),
            ..pic_a.clone()
        };
        let base = TrackMetadata {
            title: Some("Old".into()),
            artist: Some("Artist".into()),
            track_number: Some(1),
            custom: BTreeMap::from([("MOOD".into(), vec!["Warm".into()])]),
            pictures: vec![pic_a],
            ..TrackMetadata::default()
        };
        assert!(base.fast_eq(&base));
        assert_eq!(base.diff_item_count(&base), 0);

        let modified = TrackMetadata {
            title: Some("New".into()),
            custom: BTreeMap::from([
                ("MOOD".into(), vec!["Cool".into()]),
                ("EXTRA".into(), vec!["1".into()]),
            ]),
            pictures: vec![pic_b],
            ..base.clone()
        };
        assert!(!base.fast_eq(&modified));
        let diff = FileDiff::compute(PathBuf::from("a.wav"), &base, &modified, vec![], vec![]);
        let expected = diff.field_changes.len() + usize::from(diff.pictures_changed);
        assert_eq!(base.diff_item_count(&modified), expected);
    }
}
