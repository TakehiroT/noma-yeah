//! One-file conversion for the WAV/MP3/OGG/FLAC pipeline with integrated metadata patching.
//!
//! The pipeline in [`execute_convert`] mirrors the normalize-only path
//! (see [`crate::audio::normalize`]) and connects the shared metadata core
//! (`crate::metadata`) in Stage 4:
//!
//! - WAV output with `metadata_patch == None` bypasses Stage 4 completely so
//!   every non-`data` chunk remains 100% byte-exact (except C2PA removal when
//!   `keep_c2pa == false`).
//! - WAV output with `metadata_patch == Some(_)` updates only `id3 ` and
//!   (per [`WavTagPolicy`]) `LIST/INFO`, leaving `fmt `, `data`, `bext`,
//!   `iXML`, `cue `, `smpl`, `LIST/adtl`, and vendor chunks byte-exact.
//! - MP3 output encodes ID3v2.4/v2.3 via the shared `lofty` codec, carrying
//!   forward unknown frames when `copy_metadata == true`.
//! - OGG output defaults to lightweight tag-free exports with
//!   [`OggMetadataMode::None`] by default and supports `TextOnly` / `Full`
//!   Vorbis Comment + `METADATA_BLOCK_PICTURE` injection when opted in.
//! - FLAC output losslessly encodes 8/16/24-bit integer PCM via pure-Rust
//!   `flacenc` (rejecting 32-bit PCM and float WAV without silent quantization)
//!   and attaches `VORBIS_COMMENT`, native `PICTURE`, and `PADDING` via `lofty`.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lofty::tag::TagExt as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::plan::{validate_artwork_path, validate_input, validate_output_path};
use super::OutputFormatKind;
use crate::audio::atomic::write_noclobber;
use crate::audio::c2pa::{inspect_c2pa, strip_chunks, ImageC2paKind, RiffC2paInspection, Stripped};
use crate::audio::flac::encode_pcm_chunk_to_flac_with_metadata;
use crate::audio::metadata::{encode_id3v2_for_mp3, extract_riff_id3_payload};
use crate::audio::mp3::{encode_pcm_chunk_to_mp3_with_id3_bytes, Mp3BitrateMode, Mp3Config};
use crate::audio::normalize::transform_in_memory;
use crate::audio::ogg::encode_pcm_chunk_to_ogg_with_metadata;
use crate::audio::riff::{Chunk, FmtInfo, RiffFile};
use crate::audio::NormalizeConfig;
use crate::error::{AppError, AppResult};
use crate::metadata::actions::{evaluate_actions, TagAction};
use crate::metadata::apply_tag_patch;
use crate::metadata::artwork::strip_image_c2pa;
use crate::metadata::codec::id3v2::parse_id3v2_bytes;
use crate::metadata::codec::{wav as wav_codec, WriteMetadataOutcome};
use crate::metadata::model::{
    sha256_hex, FileDiff, FileMetadataSnapshot, Id3v2VersionPolicy, ImageInput,
    MetadataWriteOptions, OggMetadataMode, PictureKind, PicturePatch, PictureSlot, TagPatch,
    TrackMetadata, WavTagPolicy,
};

/// Container-specific metadata output options for conversion jobs (design doc §3.2).
///
/// The [`Default`] implementation preserves 100% compatibility with existing
/// NomaYeah conversion behavior:
/// - `wav_tag_policy`: [`WavTagPolicy::Id3AndListInfoSync`] (used only when a
///   `metadata_patch` is supplied on WAV output).
/// - `id3v2_version`: [`Id3v2VersionPolicy::Preserve`] (existing ID3v2.3 stays
///   v2.3; newly created tags default to ID3v2.4 UTF-8 per §8 #2).
/// - `ogg_metadata_mode`: [`OggMetadataMode::None`] (lightweight tag-free export).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct OutputMetadataOptions {
    #[serde(default)]
    pub wav_tag_policy: WavTagPolicy,
    #[serde(default)]
    pub id3v2_version: Id3v2VersionPolicy,
    #[serde(default)]
    pub ogg_metadata_mode: OggMetadataMode,
}

impl OutputMetadataOptions {
    /// Converts these conversion options plus `keep_c2pa` into codec write options.
    #[must_use]
    pub fn to_write_options(&self, keep_c2pa: bool) -> MetadataWriteOptions {
        MetadataWriteOptions {
            wav_tag_policy: self.wav_tag_policy,
            id3v2_version: self.id3v2_version,
            strip_c2pa: !keep_c2pa,
            ..MetadataWriteOptions::default()
        }
    }
}

/// One validated conversion.
///
/// - `normalize: None` runs a pure format conversion (no silence trim,
///   no fade). WAV output with `normalize: None` and `metadata_patch: None`
///   is a byte-exact copy (modulo C2PA removal when `keep_c2pa: false`).
/// - WAV output with `metadata_patch: None` bypasses Stage 4 and preserves
///   all non-`data` metadata chunks byte-exact (`copy_metadata` is ignored in
///   that case because WAV already carries its metadata natively).
/// - WAV output with `metadata_patch: Some(_)` resolves metadata from source
///   (if `copy_metadata`) + patch and updates only `id3 ` / `LIST/INFO`.
/// - MP3 output encodes via LAME and prepends ID3v2 built from source metadata
///   (if `copy_metadata`) + optional `metadata_patch`.
/// - OGG output encodes via Vorbis and injects Vorbis Comment / artwork only
///   when `metadata_options.ogg_metadata_mode` is `TextOnly` or `Full`.
/// - FLAC output losslessly encodes 8/16/24-bit integer PCM via `flacenc` and
///   writes `VORBIS_COMMENT` + native `PICTURE` + `PADDING` from source
///   metadata (if `copy_metadata`) + optional `metadata_patch`.
/// - `keep_c2pa: false` removes C2PA manifest stores from the WAV chunks
///   and embedded / newly attached cover artwork before writing.
#[derive(Debug, Clone)]
pub struct ConvertJob {
    pub input: PathBuf,
    pub output: PathBuf,
    pub normalize: Option<NormalizeConfig>,
    pub format: OutputFormat,
    pub copy_metadata: bool,
    pub keep_c2pa: bool,
    pub metadata_patch: Option<TagPatch>,
    pub metadata_options: OutputMetadataOptions,
}

/// Validated output format: an out-of-range OGG quality cannot be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Wav,
    Mp3(Mp3BitrateMode),
    Ogg { quality: OggQuality, mono: bool },
    Flac,
}

impl OutputFormat {
    pub const fn kind(self) -> OutputFormatKind {
        match self {
            Self::Wav => OutputFormatKind::Wav,
            Self::Mp3(_) => OutputFormatKind::Mp3,
            Self::Ogg { .. } => OutputFormatKind::Ogg,
            Self::Flac => OutputFormatKind::Flac,
        }
    }
}

/// Vorbis `-q` scale, 0 (smallest) through 10 (best).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OggQuality(u8);

impl OggQuality {
    pub fn new(value: u8) -> AppResult<Self> {
        if value > 10 {
            return Err(AppError::Audio(
                "OGG quality must be between 0 and 10".into(),
            ));
        }
        Ok(Self(value))
    }

    pub fn value(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConvertAudioReport {
    pub output_size_bytes: u64,
    pub ogg: Option<OggSummary>,
    pub input_path: String,
    pub output_path: String,
    pub original_duration_ms: u64,
    pub resulting_duration_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub preserved_chunks: Vec<String>,
    /// "wav", "mp3", "ogg" or "flac".
    pub output_format: String,
    /// CBR bitrate that LAME actually applied. `None` for WAV output
    /// or VBR MP3 output.
    pub mp3_bitrate_kbps: Option<u16>,
    /// VBR quality that LAME actually applied. `None` for WAV output
    /// or CBR MP3 output.
    pub mp3_vbr_quality: Option<u8>,
    /// `Some(true)` when LAME was fed a 48 kHz stream because the
    /// source rate exceeded LAME's ceiling. `Some(false)` when the
    /// source rate was already within LAME's range. `None` for WAV.
    pub mp3_resampled_to_48khz: Option<bool>,
    pub metadata_copied: bool,
    /// `true` when Stage 4 wrote or updated a metadata tag container in the output file.
    pub metadata_written: bool,
    /// `true` when at least one cover artwork image was embedded in the output file.
    pub artwork_embedded: bool,
    /// `true` when C2PA was found and left out of this output file.
    pub c2pa_removed: bool,
    /// Non-fatal warnings surfaced while synthesizing output metadata.
    #[serde(default)]
    pub metadata_warnings: Vec<String>,
    pub normalize_applied: bool,
    pub detected_head_silence_ms: Option<u64>,
    pub detected_tail_silence_ms: Option<u64>,
    pub fade_out_applied: Option<bool>,
    pub fade_out_detect_rms_dbfs: Option<f32>,
}

/// Composes conversion-time metadata patches in priority order (design doc §3.2):
/// `action_patch` < `batch_patch` < `file_override` (later non-`Keep` field wins).
///
/// Returns `None` when the composed patch contains no effective mutations so WAV
/// conversions stay on the byte-exact Stage 4 bypass path.
#[must_use]
pub fn compose_conversion_patch(
    action_patch: Option<&TagPatch>,
    batch_patch: Option<&TagPatch>,
    file_override: Option<&TagPatch>,
) -> Option<TagPatch> {
    let mut combined = TagPatch::default();
    if let Some(patch) = action_patch {
        combined = combined.merge(patch);
    }
    if let Some(patch) = batch_patch {
        combined = combined.merge(patch);
    }
    if let Some(patch) = file_override {
        combined = combined.merge(patch);
    }
    (!combined.is_empty()).then_some(combined)
}

/// Planned metadata resolution and diff preview for one input WAV file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedConversionMetadata {
    pub input: PathBuf,
    /// Effective composed patch (`transform_actions` -> `batch_patch` -> `per_file_override`),
    /// or `None` when no metadata mutation was requested.
    pub effective_patch: Option<TagPatch>,
    /// Final resolved metadata that will be written to the target format (also used
    /// to render optional tag-template output filenames).
    pub resolved_metadata: TrackMetadata,
    /// Before/after diff against the source WAV's metadata, including explicit C2PA removals.
    pub diff: FileDiff,
    /// Warnings produced by actions or container limitations.
    pub warnings: Vec<String>,
}

/// Evaluates `transform_actions`, `batch_patch`, and `per_file_overrides` over a
/// batch of input WAV files without writing anything to disk (design doc §3.2 & §5.5).
#[allow(clippy::too_many_arguments)]
pub fn plan_conversion_metadata(
    inputs: &[PathBuf],
    format: OutputFormatKind,
    copy_metadata: bool,
    keep_c2pa: bool,
    transform_actions: &[TagAction],
    batch_patch: Option<&TagPatch>,
    per_file_overrides: &[Option<TagPatch>],
    options: &OutputMetadataOptions,
) -> AppResult<Vec<PlannedConversionMetadata>> {
    if !per_file_overrides.is_empty() && per_file_overrides.len() != inputs.len() {
        return Err(AppError::Metadata(format!(
            "per_file_overrides count ({}) does not match input count ({})",
            per_file_overrides.len(),
            inputs.len()
        )));
    }
    if let Some(patch) = batch_patch {
        validate_patch_artwork_paths(patch)?;
    }
    for override_patch in per_file_overrides.iter().flatten() {
        validate_patch_artwork_paths(override_patch)?;
    }

    let mut snapshots = Vec::with_capacity(inputs.len());
    for path in inputs {
        validate_input(path)?;
        snapshots.push(wav_codec::read_path(path)?);
    }

    plan_conversion_metadata_from_snapshots(
        &snapshots,
        format,
        copy_metadata,
        keep_c2pa,
        transform_actions,
        batch_patch,
        per_file_overrides,
        options,
    )
}

/// Pure metadata resolution over already-scanned [`FileMetadataSnapshot`]s,
/// decoupled from WAV disk I/O so track sheet UI and planning share one engine (§8.2 #4).
#[allow(clippy::too_many_arguments)]
pub fn plan_conversion_metadata_from_snapshots(
    snapshots: &[FileMetadataSnapshot],
    format: OutputFormatKind,
    copy_metadata: bool,
    keep_c2pa: bool,
    transform_actions: &[TagAction],
    batch_patch: Option<&TagPatch>,
    per_file_overrides: &[Option<TagPatch>],
    options: &OutputMetadataOptions,
) -> AppResult<Vec<PlannedConversionMetadata>> {
    if !per_file_overrides.is_empty() && per_file_overrides.len() != snapshots.len() {
        return Err(AppError::Metadata(format!(
            "per_file_overrides count ({}) does not match input count ({})",
            per_file_overrides.len(),
            snapshots.len()
        )));
    }
    if let Some(patch) = batch_patch {
        validate_patch_artwork_paths(patch)?;
    }
    for override_patch in per_file_overrides.iter().flatten() {
        validate_patch_artwork_paths(override_patch)?;
    }

    let action_results = if transform_actions.is_empty() {
        None
    } else {
        let action_inputs: Vec<FileMetadataSnapshot> = if copy_metadata {
            snapshots.to_vec()
        } else {
            snapshots
                .iter()
                .map(|snap| {
                    let mut blank = snap.clone();
                    blank.metadata = TrackMetadata::default();
                    blank
                })
                .collect()
        };
        Some(evaluate_actions(&action_inputs, transform_actions)?)
    };

    let mut planned = Vec::with_capacity(snapshots.len());
    for (idx, snap) in snapshots.iter().enumerate() {
        let mut warnings = Vec::new();
        let (action_patch, force_wav_sync) = match action_results.as_ref() {
            Some(out) => {
                let item = &out.items[idx];
                warnings.extend(item.warnings.iter().cloned());
                for skipped in &item.skipped_actions {
                    warnings.push(format!("{} skipped: {}", skipped.action, skipped.reason));
                }
                (
                    Some(&item.patch),
                    out.option_overrides.force_wav_sync && format == OutputFormatKind::Wav,
                )
            }
            None => (None, false),
        };
        let file_override = per_file_overrides.get(idx).and_then(Option::as_ref);
        let mut effective_patch =
            compose_conversion_patch(action_patch, batch_patch, file_override);
        if force_wav_sync && effective_patch.is_none() {
            effective_patch = Some(TagPatch::default());
        }

        let (resolved_metadata, c2pa_removals, format_warnings) = preview_output_metadata(
            snap,
            format,
            copy_metadata,
            keep_c2pa,
            effective_patch.as_ref(),
            options,
        )?;
        warnings.extend(format_warnings);

        let diff = FileDiff::compute(
            snap.path.clone(),
            &snap.metadata,
            &resolved_metadata,
            c2pa_removals,
            warnings.clone(),
        );
        planned.push(PlannedConversionMetadata {
            input: snap.path.clone(),
            effective_patch,
            resolved_metadata,
            diff,
            warnings,
        });
    }

    Ok(planned)
}

/// Validates input/output/artwork paths, then converts. Every conversion enters
/// here, so path safety is checked in one place.
/// Executes one validated conversion job.
pub fn convert(job: &ConvertJob) -> AppResult<ConvertAudioReport> {
    validate_job_paths(job)?;
    execute_convert(job)
}

fn execute_convert(job: &ConvertJob) -> AppResult<ConvertAudioReport> {
    let mut prepared = prepare_source(&job.input, job.normalize.as_ref(), job.keep_c2pa)?;
    execute_convert_prepared(&mut prepared, job)
}

/// Single-entry cache of the most recently prepared source WAV (Stages 1–3).
///
/// Multi-format conversion queues emit all formats for a track consecutively
/// (e.g. WAV → MP3 → OGG → FLAC). On a candidate hit—including the final job
/// for that track at the tail of the queue—the cache re-reads the input file to
/// verify `(len, modified)` and a full-file SHA-256 digest so external
/// replacements between jobs are never missed; when the content matches,
/// reusing the cached `PreparedSource` skips RIFF parsing, C2PA
/// inspection/stripping, silence detection, fade/trim/pad, and lazy source
/// metadata parsing while keeping peak memory strictly bounded to one track.
///
/// Jobs that neither match the previously cached source nor share their
/// prepared source with the next job in the queue bypass hashing and caching
/// completely via [`Self::convert_with_hint`].
#[derive(Default)]
pub(crate) struct SourceCache {
    cached: Option<(SourceCacheKey, PreparedSource)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceCacheKey {
    input: PathBuf,
    file_len: u64,
    modified: Option<SystemTime>,
    content_sha256: [u8; 32],
    normalize: Option<NormalizeCacheKey>,
    keep_c2pa: bool,
}

struct SourceFileFingerprint {
    file_len: u64,
    modified: Option<SystemTime>,
    content_sha256: [u8; 32],
}

/// Streaming reader wrapper that feeds every byte pulled from the underlying
/// reader into a SHA-256 hasher in a single pass.
struct Sha256Reader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Sha256Reader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// Reads and hashes any trailing bytes after the RIFF envelope so the
    /// digest always covers the complete `0..EOF` byte stream.
    fn drain_to_eof(&mut self) -> std::io::Result<()> {
        let mut buf = [0_u8; 32 * 1024];
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
        }
    }

    fn finalize(self) -> [u8; 32] {
        self.hasher.finalize().into()
    }
}

impl<R: Read> Read for Sha256Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

fn hash_file_sha256(file: &mut File) -> std::io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 32 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn file_matches_cached_key(path: &Path, cached: &SourceCacheKey) -> AppResult<bool> {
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
    if meta.len() != cached.file_len || meta.modified().ok() != cached.modified {
        return Ok(false);
    }
    let actual_sha256 = hash_file_sha256(&mut file).map_err(|source| AppError::Filesystem {
        stage: "read",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(actual_sha256 == cached.content_sha256)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NormalizeCacheKey {
    head_ms: u32,
    tail_ms: u32,
    silence_threshold_bits: u32,
    fade_out: Option<(u32, u32, u32)>,
}

impl NormalizeCacheKey {
    fn from_config(cfg: &NormalizeConfig) -> Self {
        Self {
            head_ms: cfg.head_ms,
            tail_ms: cfg.tail_ms,
            silence_threshold_bits: cfg.silence_threshold_dbfs.to_bits(),
            fade_out: cfg.fade_out.map(|f| {
                (
                    f.fade_len_ms,
                    f.threshold_dbfs.to_bits(),
                    f.detect_window_ms,
                )
            }),
        }
    }
}

impl SourceCache {
    /// Returns `true` when `a` and `b` share the same Stages 1–3 identity
    /// (`input`, `normalize`, `keep_c2pa`) and could reuse a cached
    /// [`PreparedSource`].
    pub(crate) fn jobs_share_source(a: &ConvertJob, b: &ConvertJob) -> bool {
        a.input == b.input
            && a.keep_c2pa == b.keep_c2pa
            && a.normalize.as_ref().map(NormalizeCacheKey::from_config)
                == b.normalize.as_ref().map(NormalizeCacheKey::from_config)
    }

    /// Converts `job`, reusing the cached Stages 1–3 result only when the input
    /// path, normalization settings, `keep_c2pa` flag, file metadata `(len,
    /// modified)`, and full-file SHA-256 content digest all match the previous job.
    ///
    /// When `retain_for_next` is `false`:
    /// - A cache miss bypasses SHA-256 hashing and cache retention via the
    ///   direct single-shot [`execute_convert`] path.
    /// - A cache hit consumes and drops the cached entry as soon as `job`
    ///   finishes so its PCM buffer is released immediately.
    pub(crate) fn convert_with_hint(
        &mut self,
        job: &ConvertJob,
        retain_for_next: bool,
    ) -> AppResult<ConvertAudioReport> {
        validate_job_paths(job)?;
        let normalize_key = job.normalize.as_ref().map(NormalizeCacheKey::from_config);

        let identity_matches = self.cached.as_ref().is_some_and(|(cached_key, _)| {
            cached_key.input == job.input
                && cached_key.normalize == normalize_key
                && cached_key.keep_c2pa == job.keep_c2pa
        });

        let hit = if identity_matches {
            let (cached_key, _) = self.cached.as_ref().expect("checked above");
            file_matches_cached_key(&job.input, cached_key)?
        } else {
            false
        };

        if hit {
            if retain_for_next {
                let (_, prepared) = self.cached.as_mut().expect("hit implies cached is Some");
                execute_convert_prepared(prepared, job)
            } else {
                let (_, mut prepared) = self.cached.take().expect("hit implies cached is Some");
                execute_convert_prepared(&mut prepared, job)
            }
        } else {
            // Drop the previous track before reading the next so peak memory
            // never holds two WAV files simultaneously.
            self.cached = None;
            if !retain_for_next {
                return execute_convert(job);
            }
            let (fingerprint, prepared) =
                prepare_source_with_fingerprint(&job.input, job.normalize.as_ref(), job.keep_c2pa)?;
            let key = SourceCacheKey {
                input: job.input.clone(),
                file_len: fingerprint.file_len,
                modified: fingerprint.modified,
                content_sha256: fingerprint.content_sha256,
                normalize: normalize_key,
                keep_c2pa: job.keep_c2pa,
            };
            self.cached = Some((key, prepared));
            let (_, prepared) = self
                .cached
                .as_mut()
                .expect("cache populated immediately above");
            execute_convert_prepared(prepared, job)
        }
    }

    /// Converts `job` and always retains the prepared source in the cache for a
    /// possible subsequent job.
    #[cfg(test)]
    pub(crate) fn convert(&mut self, job: &ConvertJob) -> AppResult<ConvertAudioReport> {
        self.convert_with_hint(job, true)
    }
}

struct PreparedSource {
    riff: RiffFile,
    fmt: FmtInfo,
    data_index: usize,
    pre_strip_c2pa: RiffC2paInspection,
    c2pa: Stripped,
    original_duration_ms: u64,
    resulting_duration_ms: u64,
    preserved_chunks: Vec<String>,
    normalize_info: Option<NormalizeMetrics>,
    /// Lazily parsed WAV metadata (`LIST/INFO` + `id3 ` + artwork) so consecutive
    /// MP3 / OGG / FLAC encodes of the same track avoid re-parsing cover art.
    parsed_source_metadata: Option<(TrackMetadata, bool)>,
}

impl PreparedSource {
    fn source_metadata(&mut self, input: &Path) -> AppResult<(&TrackMetadata, bool)> {
        if self.parsed_source_metadata.is_none() {
            let read = wav_codec::read_from_riff(&self.riff)
                .map_err(|error| error.at_path("validate", input))?;
            let had_any = !read.metadata.is_empty()
                || extract_riff_id3_payload(&self.riff.chunks).is_some_and(raw_id3_has_frames);
            self.parsed_source_metadata = Some((read.metadata, had_any));
        }
        let (meta, had) = self
            .parsed_source_metadata
            .as_ref()
            .expect("populated above");
        Ok((meta, *had))
    }

    /// Clones only non-`data` chunks (leaving an empty `data` placeholder) so
    /// WAV Stage 4 patching never duplicates multi-MB PCM payloads.
    fn clone_metadata_skeleton(&self) -> RiffFile {
        RiffFile {
            chunks: self
                .riff
                .chunks
                .iter()
                .enumerate()
                .map(|(idx, chunk)| {
                    if idx == self.data_index {
                        Chunk {
                            id: chunk.id,
                            payload: Vec::new(),
                        }
                    } else {
                        chunk.clone()
                    }
                })
                .collect(),
        }
    }
}

fn validate_job_paths(job: &ConvertJob) -> AppResult<()> {
    validate_input(&job.input)?;
    validate_output_path(&job.output, job.format.kind().extension())?;
    if let Some(patch) = job.metadata_patch.as_ref() {
        validate_patch_artwork_paths(patch)?;
    }
    Ok(())
}

fn validate_patch_artwork_paths(patch: &TagPatch) -> AppResult<()> {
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
        validate_artwork_path(path)?;
    }
    Ok(())
}

fn prepare_source(
    input: &Path,
    normalize: Option<&NormalizeConfig>,
    keep_c2pa: bool,
) -> AppResult<PreparedSource> {
    let riff = RiffFile::read(input).map_err(|error| error.at_path("read", input))?;
    prepare_source_from_riff(riff, input, normalize, keep_c2pa)
}

fn prepare_source_with_fingerprint(
    input: &Path,
    normalize: Option<&NormalizeConfig>,
    keep_c2pa: bool,
) -> AppResult<(SourceFileFingerprint, PreparedSource)> {
    let file = File::open(input)
        .map_err(|source| crate::audio::atomic::map_lock_or_fs_error("read", input, source))?;
    let meta = file.metadata().map_err(|source| AppError::Filesystem {
        stage: "read",
        path: input.to_path_buf(),
        source,
    })?;
    let mut reader = BufReader::with_capacity(64 * 1024, Sha256Reader::new(file));
    let riff = RiffFile::parse(&mut reader).map_err(|error| error.at_path("read", input))?;
    let mut sha_reader = reader.into_inner();
    sha_reader
        .drain_to_eof()
        .map_err(|source| AppError::Filesystem {
            stage: "read",
            path: input.to_path_buf(),
            source,
        })?;
    let fingerprint = SourceFileFingerprint {
        file_len: meta.len(),
        modified: meta.modified().ok(),
        content_sha256: sha_reader.finalize(),
    };
    let prepared = prepare_source_from_riff(riff, input, normalize, keep_c2pa)?;
    Ok((fingerprint, prepared))
}

fn prepare_source_from_riff(
    mut riff: RiffFile,
    input: &Path,
    normalize: Option<&NormalizeConfig>,
    keep_c2pa: bool,
) -> AppResult<PreparedSource> {
    // Inspect C2PA structurally before Stage 2 stripping so OGG `Full` and FLAC can
    // still tell whether inherited embedded artwork/ID3 originally carried C2PA.
    let pre_strip_c2pa = if keep_c2pa {
        RiffC2paInspection::default()
    } else {
        inspect_c2pa(&riff.chunks)
    };
    // Stage 2: strip C2PA before normalization so the reported chunk list no longer names C2PA.
    let c2pa = if keep_c2pa {
        Stripped::default()
    } else if pre_strip_c2pa.riff_chunk
        || pre_strip_c2pa.id3.has_geob
        || !pre_strip_c2pa.id3.apic_c2pa.is_empty()
    {
        strip_chunks(&mut riff.chunks)
    } else {
        Stripped::default()
    };
    let fmt = riff
        .fmt_info()
        .map_err(|error| error.at_path("validate", input))?;
    let frame_bytes = fmt.frame_bytes();
    if frame_bytes == 0 {
        return Err(AppError::UnsupportedFormat(
            "zero-size frame in fmt chunk".into(),
        ));
    }
    let data_index_pre = riff
        .data_chunk_index()
        .map_err(|error| error.at_path("validate", input))?;
    let original_data_len = riff.chunks[data_index_pre].payload.len();
    let original_frames = (original_data_len / frame_bytes) as u64;
    let original_duration_ms = ms_for_frames(original_frames, u64::from(fmt.sample_rate));

    // Stage 3: optional in-memory normalization (mutates only the `data` chunk).
    let normalize_info = if let Some(cfg) = normalize {
        let transform =
            transform_in_memory(&mut riff, cfg).map_err(|error| error.at_path("convert", input))?;
        Some(NormalizeMetrics {
            detected_head_silence_ms: transform.detected_head_silence_ms,
            detected_tail_silence_ms: transform.detected_tail_silence_ms,
            fade_out_applied: transform.fade_out_applied,
            fade_out_detect_rms_dbfs: transform.fade_out_detect_rms_dbfs,
            resulting_duration_ms: transform.resulting_duration_ms,
            preserved_chunks: transform.preserved_chunks,
        })
    } else {
        None
    };

    let data_index = riff
        .data_chunk_index()
        .map_err(|error| error.at_path("validate", input))?;
    let current_data_len = riff.chunks[data_index].payload.len();
    let current_frames = (current_data_len / frame_bytes) as u64;

    let preserved_chunks: Vec<String> = normalize_info
        .as_ref()
        .map(|m| m.preserved_chunks.clone())
        .unwrap_or_else(|| riff.chunks.iter().map(Chunk::id_str).collect());

    let resulting_duration_ms = normalize_info
        .as_ref()
        .map(|m| m.resulting_duration_ms)
        .unwrap_or_else(|| ms_for_frames(current_frames, u64::from(fmt.sample_rate)));

    Ok(PreparedSource {
        riff,
        fmt,
        data_index,
        pre_strip_c2pa,
        c2pa,
        original_duration_ms,
        resulting_duration_ms,
        preserved_chunks,
        normalize_info,
        parsed_source_metadata: None,
    })
}

fn write_buffered_wav<W: std::io::Write>(
    output: &Path,
    target: W,
    emit: impl FnOnce(&mut BufWriter<W>) -> AppResult<()>,
) -> AppResult<W> {
    let mut writer = BufWriter::with_capacity(64 * 1024, target);
    emit(&mut writer).map_err(|error| error.at_path("write", output))?;
    writer.flush().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: output.to_path_buf(),
        source,
    })?;
    writer.into_inner().map_err(|err| AppError::Filesystem {
        stage: "write",
        path: output.to_path_buf(),
        source: err.into_error(),
    })
}

fn execute_convert_prepared(
    prepared: &mut PreparedSource,
    job: &ConvertJob,
) -> AppResult<ConvertAudioReport> {
    let input = &job.input;
    let output = &job.output;
    let fmt = prepared.fmt;
    let data_index = prepared.data_index;
    let c2pa = prepared.c2pa;
    let mut preserved_chunks = prepared.preserved_chunks.clone();

    // Stage 4 (metadata resolution) & Stage 5 (atomic write_noclobber).
    let mut output_size_bytes = 0;
    let mut ogg = None;
    let mut metadata_copied = false;
    let mut metadata_written = false;
    let mut artwork_embedded = false;
    let c2pa_removed;
    let mut metadata_warnings = Vec::new();
    let (output_format_str, mp3_summary) = match job.format {
        OutputFormat::Wav => {
            if let Some(patch) = job.metadata_patch.as_ref() {
                // Stage 4 Condition B (WAV with TagPatch): update only `id3 ` / `LIST/INFO`
                // on a non-`data` skeleton so we never clone the PCM payload.
                let mut wav_riff = prepared.clone_metadata_skeleton();
                let (base_meta, source_had_metadata) = if job.copy_metadata {
                    let (meta, had) = prepared.source_metadata(input)?;
                    (meta.clone(), had)
                } else {
                    wav_codec::strip_tag_chunks(&mut wav_riff.chunks);
                    (TrackMetadata::default(), false)
                };
                let (resolved, patch_c2pa) = apply_tag_patch(&base_meta, patch, !job.keep_c2pa)?;
                let write_opts = job.metadata_options.to_write_options(job.keep_c2pa);
                let wav_outcome = wav_codec::apply_to_riff(&mut wav_riff, &resolved, &write_opts)
                    .map_err(|error| error.at_path("convert", input))?;

                preserved_chunks = wav_riff.chunks.iter().map(Chunk::id_str).collect();
                let has_tag_chunk = wav_codec::find_id3_chunk(&wav_riff.chunks).is_some()
                    || wav_codec::find_list_info_chunk(&wav_riff.chunks).is_some();
                metadata_written = has_tag_chunk;
                metadata_copied = job.copy_metadata && source_had_metadata && metadata_written;
                artwork_embedded = job.metadata_options.wav_tag_policy
                    != WavTagPolicy::ListInfoOnly
                    && resolved.pictures.iter().any(|pic| pic.raw_bytes.is_some());
                c2pa_removed =
                    c2pa.any() || !patch_c2pa.is_empty() || !wav_outcome.c2pa_removed.is_empty();
                metadata_warnings = wav_outcome.warnings;

                let data_payload = &prepared.riff.chunks[data_index].payload;
                write_noclobber(output, |file| {
                    let file = write_buffered_wav(output, file, |writer| {
                        wav_riff.emit_with_data(data_payload, writer)
                    })?;
                    output_size_bytes = file
                        .metadata()
                        .map_err(|source| AppError::Filesystem {
                            stage: "write",
                            path: output.to_path_buf(),
                            source,
                        })?
                        .len();
                    Ok(())
                })?;
            } else {
                // Stage 4 Condition A: bypass completely so WAV remains 100% byte-exact.
                c2pa_removed = c2pa.any();
                write_noclobber(output, |file| {
                    let file =
                        write_buffered_wav(output, file, |writer| prepared.riff.emit(writer))?;
                    output_size_bytes = file
                        .metadata()
                        .map_err(|source| AppError::Filesystem {
                            stage: "write",
                            path: output.to_path_buf(),
                            source,
                        })?
                        .len();
                    Ok(())
                })?;
            }
            (String::from("wav"), None)
        }
        OutputFormat::Mp3(bitrate_mode) => {
            let cfg = Mp3Config { bitrate_mode };
            let (id3_bytes, source_had_metadata, resolved_has_artwork, patch_c2pa, id3_outcome) =
                if job.copy_metadata || job.metadata_patch.is_some() {
                    let (base_meta_opt, source_had_metadata) = if job.copy_metadata {
                        let (meta, had) = prepared.source_metadata(input)?;
                        (Some(meta.clone()), had)
                    } else {
                        (None, false)
                    };
                    let existing_id3 = if job.copy_metadata {
                        extract_riff_id3_payload(&prepared.riff.chunks)
                    } else {
                        None
                    };
                    let base_meta = base_meta_opt.unwrap_or_default();
                    let (resolved, patch_c2pa) = match job.metadata_patch.as_ref() {
                        Some(patch) => apply_tag_patch(&base_meta, patch, !job.keep_c2pa)?,
                        None => (base_meta, Vec::new()),
                    };
                    let write_opts = job.metadata_options.to_write_options(job.keep_c2pa);
                    let (bytes, outcome) =
                        encode_id3v2_for_mp3(existing_id3, &resolved, &write_opts)
                            .map_err(|error| error.at_path("encode", input))?;
                    let has_art = !bytes.is_empty()
                        && resolved.pictures.iter().any(|pic| pic.raw_bytes.is_some());
                    (
                        Some(bytes),
                        source_had_metadata,
                        has_art,
                        patch_c2pa,
                        outcome,
                    )
                } else {
                    (
                        None,
                        false,
                        false,
                        Vec::new(),
                        WriteMetadataOutcome::default(),
                    )
                };

            let result = encode_pcm_chunk_to_mp3_with_id3_bytes(
                &prepared.riff.chunks[data_index].payload,
                &fmt,
                &cfg,
                id3_bytes.as_deref(),
            )
            // The MP3 output file has not been created yet at this point
            // (it is only written by `write_noclobber` below), so the
            // failing path in the reported error must be the input, not
            // the not-yet-existent output.
            .map_err(|error| error.at_path("encode", input))?;
            output_size_bytes = result.bytes.len() as u64;
            write_noclobber(output, |file| {
                file.write_all(&result.bytes)?;
                Ok(())
            })?;

            metadata_written = result.metadata_copied;
            metadata_copied = job.copy_metadata && source_had_metadata && metadata_written;
            artwork_embedded = resolved_has_artwork;
            // Only embedded ID3 / newly patched artwork can carry C2PA into an MP3.
            c2pa_removed = (job.copy_metadata && c2pa.id3)
                || !patch_c2pa.is_empty()
                || !id3_outcome.c2pa_removed.is_empty();
            metadata_warnings = id3_outcome.warnings;

            let (kbps, quality) = match cfg.bitrate_mode {
                Mp3BitrateMode::Cbr(k) => (Some(k.as_kbps()), None),
                Mp3BitrateMode::Vbr(q) => (None, Some(q.value())),
            };
            (
                String::from("mp3"),
                Some(Mp3Summary {
                    bitrate_kbps: kbps,
                    vbr_quality: quality,
                    resampled_to_48khz: result.resampled_to_48khz,
                }),
            )
        }
        OutputFormat::Ogg { quality, mono } => {
            let quality = quality.value();
            let mode = job.metadata_options.ogg_metadata_mode;
            let (resolved_opt, source_had_metadata, inherited_apic_c2pa, patch_c2pa) = match mode {
                OggMetadataMode::None => (None, false, false, Vec::new()),
                OggMetadataMode::TextOnly => {
                    if !job.copy_metadata && job.metadata_patch.is_none() {
                        (None, false, false, Vec::new())
                    } else {
                        let mut base_meta = if job.copy_metadata {
                            prepared.source_metadata(input)?.0.clone()
                        } else {
                            TrackMetadata::default()
                        };
                        base_meta.pictures.clear();
                        let had = !base_meta.is_empty();
                        if let Some(patch) = job.metadata_patch.as_ref() {
                            base_meta.apply_field_patches(patch);
                        }
                        (Some(base_meta), had, false, Vec::new())
                    }
                }
                OggMetadataMode::Full => {
                    if !job.copy_metadata && job.metadata_patch.is_none() {
                        (None, false, false, Vec::new())
                    } else {
                        let base_meta = if job.copy_metadata {
                            prepared.source_metadata(input)?.0.clone()
                        } else {
                            TrackMetadata::default()
                        };
                        let had = !base_meta.is_empty();
                        let inherited = job.copy_metadata
                            && !job.keep_c2pa
                            && source_apic_c2pa_survives_patch(
                                &prepared.pre_strip_c2pa.id3.apic_c2pa,
                                &base_meta.pictures,
                                job.metadata_patch.as_ref().map(|p| &p.pictures),
                            );
                        let (resolved, patch_c2pa) = match job.metadata_patch.as_ref() {
                            Some(patch) => apply_tag_patch(&base_meta, patch, !job.keep_c2pa)?,
                            None => (base_meta, Vec::new()),
                        };
                        (Some(resolved), had, inherited, patch_c2pa)
                    }
                }
            };

            let result = encode_pcm_chunk_to_ogg_with_metadata(
                &prepared.riff.chunks[data_index].payload,
                &fmt,
                quality,
                mono,
                resolved_opt.as_ref(),
                mode,
                !job.keep_c2pa,
            )
            .map_err(|error| error.at_path("encode", input))?;
            output_size_bytes = result.bytes.len() as u64;
            write_noclobber(output, |file| {
                file.write_all(&result.bytes)?;
                Ok(())
            })?;

            metadata_written = result.metadata_written;
            metadata_copied = job.copy_metadata && source_had_metadata && metadata_written;
            artwork_embedded = result.artwork_embedded;
            c2pa_removed =
                inherited_apic_c2pa || !patch_c2pa.is_empty() || !result.c2pa_removed.is_empty();
            metadata_warnings = result.warnings;
            ogg = Some(OggSummary {
                quality,
                sample_rate: result.sample_rate,
                channels: result.channels,
            });
            (String::from("ogg"), None)
        }
        OutputFormat::Flac => {
            let (resolved_opt, source_had_metadata, inherited_apic_c2pa, patch_c2pa) =
                if !job.copy_metadata && job.metadata_patch.is_none() {
                    (None, false, false, Vec::new())
                } else {
                    let base_meta = if job.copy_metadata {
                        prepared.source_metadata(input)?.0.clone()
                    } else {
                        TrackMetadata::default()
                    };
                    let had = !base_meta.is_empty();
                    let inherited = job.copy_metadata
                        && !job.keep_c2pa
                        && source_apic_c2pa_survives_patch(
                            &prepared.pre_strip_c2pa.id3.apic_c2pa,
                            &base_meta.pictures,
                            job.metadata_patch.as_ref().map(|p| &p.pictures),
                        );
                    let (resolved, patch_c2pa) = match job.metadata_patch.as_ref() {
                        Some(patch) => apply_tag_patch(&base_meta, patch, !job.keep_c2pa)?,
                        None => (base_meta, Vec::new()),
                    };
                    (Some(resolved), had, inherited, patch_c2pa)
                };

            let write_opts = job.metadata_options.to_write_options(job.keep_c2pa);
            let result = encode_pcm_chunk_to_flac_with_metadata(
                &prepared.riff.chunks[data_index].payload,
                &fmt,
                resolved_opt.as_ref(),
                &write_opts,
            )
            // The FLAC output file is not created until `write_noclobber` below,
            // so encode/format errors report the input path.
            .map_err(|error| error.at_path("encode", input))?;
            output_size_bytes = result.bytes.len() as u64;
            write_noclobber(output, |file| {
                file.write_all(&result.bytes)?;
                Ok(())
            })?;

            metadata_written = result.metadata_written;
            metadata_copied = job.copy_metadata && source_had_metadata && metadata_written;
            artwork_embedded = result.artwork_embedded;
            c2pa_removed =
                inherited_apic_c2pa || !patch_c2pa.is_empty() || !result.c2pa_removed.is_empty();
            metadata_warnings = result.warnings;
            (String::from("flac"), None)
        }
    };

    Ok(ConvertAudioReport {
        output_size_bytes,
        ogg,
        input_path: input.display().to_string(),
        output_path: output.display().to_string(),
        original_duration_ms: prepared.original_duration_ms,
        resulting_duration_ms: prepared.resulting_duration_ms,
        sample_rate: fmt.sample_rate,
        channels: fmt.channels,
        bits_per_sample: fmt.bits_per_sample,
        preserved_chunks: if output_format_str == "ogg" || output_format_str == "flac" {
            Vec::new()
        } else {
            preserved_chunks
        },
        output_format: output_format_str,
        mp3_bitrate_kbps: mp3_summary.as_ref().and_then(|s| s.bitrate_kbps),
        mp3_vbr_quality: mp3_summary.as_ref().and_then(|s| s.vbr_quality),
        mp3_resampled_to_48khz: mp3_summary.as_ref().map(|s| s.resampled_to_48khz),
        metadata_copied,
        metadata_written,
        artwork_embedded,
        c2pa_removed,
        metadata_warnings,
        normalize_applied: prepared.normalize_info.is_some(),
        detected_head_silence_ms: prepared
            .normalize_info
            .as_ref()
            .map(|m| m.detected_head_silence_ms),
        detected_tail_silence_ms: prepared
            .normalize_info
            .as_ref()
            .map(|m| m.detected_tail_silence_ms),
        fade_out_applied: prepared.normalize_info.as_ref().map(|m| m.fade_out_applied),
        fade_out_detect_rms_dbfs: prepared
            .normalize_info
            .as_ref()
            .and_then(|m| m.fade_out_detect_rms_dbfs),
    })
}

fn preview_output_metadata(
    snapshot: &FileMetadataSnapshot,
    format: OutputFormatKind,
    copy_metadata: bool,
    keep_c2pa: bool,
    effective_patch: Option<&TagPatch>,
    options: &OutputMetadataOptions,
) -> AppResult<(TrackMetadata, Vec<String>, Vec<String>)> {
    let strip_c2pa = !keep_c2pa;
    let mut c2pa_removals = Vec::new();
    let mut warnings = Vec::new();

    match format {
        OutputFormatKind::Wav => {
            if effective_patch.is_none() {
                let mut resolved = snapshot.metadata.clone();
                if strip_c2pa {
                    c2pa_removals.extend(snapshot.diagnostics.c2pa_locations.iter().cloned());
                    clean_picture_slots_in_place(&mut resolved.pictures);
                }
                return Ok((resolved, c2pa_removals, warnings));
            }
            let base = if copy_metadata {
                snapshot.metadata.clone()
            } else {
                TrackMetadata::default()
            };
            let (resolved, patch_c2pa) = match effective_patch {
                Some(patch) => apply_tag_patch(&base, patch, strip_c2pa)?,
                None => (base, Vec::new()),
            };
            if strip_c2pa {
                for loc in &snapshot.diagnostics.c2pa_locations {
                    if loc == "riff:C2PA" || loc == "id3:GEOB" {
                        c2pa_removals.push(loc.clone());
                    }
                }
            }
            c2pa_removals.extend(patch_c2pa);
            if options.wav_tag_policy == WavTagPolicy::ListInfoOnly {
                if !resolved.pictures.is_empty() {
                    warnings.push(
                        "RIFF LIST/INFO does not support embedded artwork; pictures will not be written"
                            .to_owned(),
                    );
                }
                let unsupported = wav_codec::unsupported_list_info_fields(&resolved);
                if !unsupported.is_empty() {
                    warnings.push(format!(
                        "RIFF LIST/INFO unsupported fields: {}",
                        unsupported.join(", ")
                    ));
                }
            }
            Ok((resolved, c2pa_removals, warnings))
        }
        OutputFormatKind::Mp3 => {
            if !copy_metadata && effective_patch.is_none() {
                return Ok((TrackMetadata::default(), c2pa_removals, warnings));
            }
            let base = if copy_metadata {
                snapshot.metadata.clone()
            } else {
                TrackMetadata::default()
            };
            let (mut resolved, patch_c2pa) = match effective_patch {
                Some(patch) => apply_tag_patch(&base, patch, strip_c2pa)?,
                None => {
                    let mut out = base;
                    let mut removals = Vec::new();
                    if strip_c2pa {
                        removals = clean_picture_slots_in_place(&mut out.pictures);
                    }
                    (out, removals)
                }
            };
            if strip_c2pa && copy_metadata {
                for loc in &snapshot.diagnostics.c2pa_locations {
                    if loc == "id3:GEOB" {
                        c2pa_removals.push(loc.clone());
                    }
                }
            }
            c2pa_removals.extend(patch_c2pa);
            if resolved.pictures.iter().any(|p| p.raw_bytes.is_none()) {
                resolved.pictures.retain(|p| p.raw_bytes.is_some());
            }
            Ok((resolved, c2pa_removals, warnings))
        }
        OutputFormatKind::Ogg => match options.ogg_metadata_mode {
            OggMetadataMode::None => {
                if (copy_metadata && !snapshot.metadata.is_empty()) || effective_patch.is_some() {
                    warnings.push("OGG はタグなし設定のためタグを書き込みません".to_owned());
                }
                Ok((TrackMetadata::default(), c2pa_removals, warnings))
            }
            OggMetadataMode::TextOnly => {
                if !copy_metadata && effective_patch.is_none() {
                    return Ok((TrackMetadata::default(), c2pa_removals, warnings));
                }
                let had_or_added_pictures = (copy_metadata
                    && !snapshot.metadata.pictures.is_empty())
                    || effective_patch.is_some_and(|p| {
                        matches!(
                            p.pictures,
                            PicturePatch::ReplaceFront { .. }
                                | PicturePatch::ReplaceAll { .. }
                                | PicturePatch::Add { .. }
                        )
                    });
                let cleared_pictures =
                    effective_patch.is_some_and(|p| matches!(p.pictures, PicturePatch::ClearAll));
                if had_or_added_pictures && !cleared_pictures {
                    warnings
                        .push("OGG はテキストのみ設定のためジャケットを書き込みません".to_owned());
                }
                let mut resolved = if copy_metadata {
                    snapshot.metadata.clone()
                } else {
                    TrackMetadata::default()
                };
                resolved.pictures.clear();
                if let Some(patch) = effective_patch {
                    resolved.apply_field_patches(patch);
                }
                Ok((resolved, c2pa_removals, warnings))
            }
            OggMetadataMode::Full => {
                if !copy_metadata && effective_patch.is_none() {
                    return Ok((TrackMetadata::default(), c2pa_removals, warnings));
                }
                let base = if copy_metadata {
                    snapshot.metadata.clone()
                } else {
                    TrackMetadata::default()
                };
                let (resolved, patch_c2pa) = match effective_patch {
                    Some(patch) => apply_tag_patch(&base, patch, strip_c2pa)?,
                    None => {
                        let mut out = base;
                        let mut removals = Vec::new();
                        if strip_c2pa {
                            removals = clean_picture_slots_in_place(&mut out.pictures);
                        }
                        (out, removals)
                    }
                };
                c2pa_removals.extend(patch_c2pa);
                Ok((resolved, c2pa_removals, warnings))
            }
        },
        OutputFormatKind::Flac => {
            if !copy_metadata && effective_patch.is_none() {
                return Ok((TrackMetadata::default(), c2pa_removals, warnings));
            }
            let base = if copy_metadata {
                snapshot.metadata.clone()
            } else {
                TrackMetadata::default()
            };
            let (mut resolved, patch_c2pa) = match effective_patch {
                Some(patch) => apply_tag_patch(&base, patch, strip_c2pa)?,
                None => {
                    let mut out = base;
                    let mut removals = Vec::new();
                    if strip_c2pa {
                        removals = clean_picture_slots_in_place(&mut out.pictures);
                    }
                    (out, removals)
                }
            };
            c2pa_removals.extend(patch_c2pa);
            if resolved.pictures.iter().any(|p| p.raw_bytes.is_none()) {
                resolved.pictures.retain(|p| p.raw_bytes.is_some());
            }
            Ok((resolved, c2pa_removals, warnings))
        }
    }
}

fn clean_picture_slots_in_place(pictures: &mut [PictureSlot]) -> Vec<String> {
    let mut removals = Vec::new();
    for (idx, pic) in pictures.iter_mut().enumerate() {
        if let Some(raw) = pic.raw_bytes.as_deref() {
            if let Some((clean, tag)) = strip_image_c2pa(raw) {
                removals.push(format!("picture[{idx}]:{tag}"));
                pic.byte_len = clean.len();
                pic.sha256 = sha256_hex(&clean);
                pic.has_c2pa = false;
                pic.raw_bytes = Some(clean);
            }
        }
    }
    removals
}

fn raw_id3_has_frames(raw: &[u8]) -> bool {
    parse_id3v2_bytes(raw).is_ok_and(|tag| !tag.is_empty())
}

fn source_apic_c2pa_survives_patch(
    apic_c2pa: &[(usize, ImageC2paKind)],
    source_pictures: &[PictureSlot],
    picture_patch: Option<&PicturePatch>,
) -> bool {
    if apic_c2pa.is_empty() {
        return false;
    }
    match picture_patch {
        None
        | Some(
            PicturePatch::Keep | PicturePatch::Add { .. } | PicturePatch::OptimizeExisting { .. },
        ) => true,
        Some(PicturePatch::ClearAll | PicturePatch::ReplaceAll { .. }) => false,
        Some(PicturePatch::ReplaceFront { .. }) => {
            let replaced_idx = source_pictures
                .iter()
                .position(|pic| pic.picture_type == PictureKind::CoverFront);
            apic_c2pa.iter().any(|(idx, _)| Some(*idx) != replaced_idx)
        }
        Some(PicturePatch::RemoveIndices { indices }) => {
            apic_c2pa.iter().any(|(idx, _)| !indices.contains(idx))
        }
        Some(PicturePatch::RemoveTypes { picture_types }) => apic_c2pa.iter().any(|(idx, _)| {
            source_pictures
                .get(*idx)
                .is_some_and(|pic| !picture_types.contains(&pic.picture_type))
        }),
    }
}

struct NormalizeMetrics {
    detected_head_silence_ms: u64,
    detected_tail_silence_ms: u64,
    fade_out_applied: bool,
    fade_out_detect_rms_dbfs: Option<f32>,
    resulting_duration_ms: u64,
    preserved_chunks: Vec<String>,
}

struct Mp3Summary {
    bitrate_kbps: Option<u16>,
    vbr_quality: Option<u8>,
    resampled_to_48khz: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OggSummary {
    pub quality: u8,
    pub sample_rate: u32,
    pub channels: u16,
}

fn ms_for_frames(frames: u64, sample_rate: u64) -> u64 {
    (frames * 1000).checked_div(sample_rate).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::audio::mp3::Mp3CbrKbps;
    use crate::audio::riff::FmtInfo;

    fn run_convert(
        input: &Path,
        output: &Path,
        normalize: Option<NormalizeConfig>,
        format: OutputFormat,
        copy_metadata: bool,
        keep_c2pa: bool,
    ) -> AppResult<ConvertAudioReport> {
        execute_convert(&ConvertJob {
            input: input.to_path_buf(),
            output: output.to_path_buf(),
            normalize,
            format,
            copy_metadata,
            keep_c2pa,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        })
    }

    #[test]
    fn ogg_export_decodes_with_expected_duration_channels_and_no_clobber() {
        for (rate, mono, normalize) in [
            (44_100_u32, false, false),
            (96_000, true, false),
            (48_000, true, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("音声.wav");
            let output = dir.path().join("音声.ogg");
            let mut fmt = Vec::new();
            fmt.extend_from_slice(&1_u16.to_le_bytes());
            fmt.extend_from_slice(&2_u16.to_le_bytes());
            fmt.extend_from_slice(&rate.to_le_bytes());
            fmt.extend_from_slice(&(rate * 4).to_le_bytes());
            fmt.extend_from_slice(&4_u16.to_le_bytes());
            fmt.extend_from_slice(&16_u16.to_le_bytes());
            let mut data = Vec::new();
            for frame in 0..rate * 2 {
                let sample = if frame < rate / 10 || frame >= rate * 19 / 10 {
                    0
                } else {
                    ((frame as f32 * 440.0 * std::f32::consts::TAU / rate as f32).cos() * 12_000.0)
                        as i16
                };
                data.extend_from_slice(&sample.to_le_bytes());
                data.extend_from_slice(&sample.to_le_bytes());
            }
            let source = build_riff_bytes(&[
                Chunk {
                    id: *b"fmt ",
                    payload: fmt,
                },
                Chunk {
                    id: *b"data",
                    payload: data,
                },
            ]);
            std::fs::write(&input, &source).unwrap();
            let cfg = normalize.then_some(NormalizeConfig {
                head_ms: 0,
                tail_ms: 0,
                silence_threshold_dbfs: -60.0,
                fade_out: None,
            });
            let report = run_convert(
                &input,
                &output,
                cfg,
                OutputFormat::Ogg {
                    quality: OggQuality::new(3).unwrap(),
                    mono,
                },
                false,
                false,
            )
            .unwrap();
            let bytes = std::fs::read(&output).unwrap();
            assert_eq!(&bytes[..4], b"OggS");
            assert_eq!(report.output_size_bytes, bytes.len() as u64);
            assert!(bytes.len() < source.len() / 4);
            assert_eq!(std::fs::read(&input).unwrap(), source);
            let mut decoder = vorbis_rs::VorbisDecoder::new(std::io::Cursor::new(&bytes)).unwrap();
            let output_rate = rate.min(48_000);
            assert_eq!(decoder.sampling_frequency().get(), output_rate);
            assert_eq!(decoder.channels().get(), if mono { 1 } else { 2 });
            let mut frames = 0;
            let mut peak = 0.0_f32;
            while let Some(block) = decoder.decode_audio_block().unwrap() {
                frames += block.samples()[0].len();
                for sample in block.samples()[0] {
                    assert!(sample.is_finite());
                    peak = peak.max(sample.abs());
                }
            }
            let expected = if normalize {
                output_rate * 18 / 10
            } else {
                output_rate * 2
            };
            assert!(
                (frames as i64 - i64::from(expected)).abs() <= 2,
                "decoded {frames}, expected {expected}"
            );
            assert!(peak > 0.2 && peak < 0.6);
            assert_eq!(report.normalize_applied, normalize);
            assert!(run_convert(
                &input,
                &output,
                None,
                OutputFormat::Ogg {
                    quality: OggQuality::new(3).unwrap(),
                    mono,
                },
                false,
                false,
            )
            .is_err());
            assert_eq!(std::fs::read(&output).unwrap(), bytes);
            assert!(OggQuality::new(11).is_err());
        }
    }

    #[test]
    fn execute_convert_standalone_mp3_skips_silence_trim() {
        // Build a minimal PCM16 mono WAV with 100 ms of silence head,
        // 200 ms of signal, 100 ms of silence tail. Running with
        // normalize = None should preserve all 400 ms in the MP3.
        let sample_rate = 44_100_u32;
        let fmt_chunk = {
            let mut p = Vec::new();
            p.extend_from_slice(&1_u16.to_le_bytes()); // PCM
            p.extend_from_slice(&1_u16.to_le_bytes()); // mono
            p.extend_from_slice(&sample_rate.to_le_bytes());
            p.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            p.extend_from_slice(&2_u16.to_le_bytes()); // block_align
            p.extend_from_slice(&16_u16.to_le_bytes()); // 16-bit
            p
        };
        let data: Vec<u8> = {
            let head = (sample_rate / 10) as usize; // 100 ms silence
            let body = (sample_rate / 5) as usize; // 200 ms body
            let tail = (sample_rate / 10) as usize; // 100 ms silence
            let mut v = vec![0_u8; head * 2];
            for i in 0..body {
                let s = (i as i16).wrapping_mul(1000) ^ 0x1234;
                v.extend_from_slice(&s.to_le_bytes());
            }
            v.extend(std::iter::repeat_n(0_u8, tail * 2));
            v
        };

        // Build a minimal RIFF on disk via the test emitter.
        let chunks = vec![
            Chunk {
                id: *b"fmt ",
                payload: fmt_chunk,
            },
            Chunk {
                id: *b"data",
                payload: data.clone(),
            },
        ];
        let riff_bytes = build_riff_bytes(&chunks);

        let input = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(input.path(), &riff_bytes).unwrap();
        let output = tempfile::NamedTempFile::new().unwrap();
        let output_path = output.path().to_path_buf();
        output.close().unwrap();

        let format = OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128));
        let report = run_convert(input.path(), &output_path, None, format, false, false).unwrap();

        assert!(!report.normalize_applied);
        assert_eq!(report.detected_head_silence_ms, None);
        assert_eq!(report.output_format, "mp3");
        assert_eq!(report.mp3_bitrate_kbps, Some(128));
        assert_eq!(report.mp3_resampled_to_48khz, Some(false));
        assert!(!report.metadata_copied);
        assert!(!report.metadata_written);
        assert!(!report.artwork_embedded);

        // Output file should exist and start with an MP3 frame sync
        // (no ID3 header because copy_metadata=false).
        let mp3_bytes = std::fs::read(&output_path).unwrap();
        assert!(mp3_bytes.len() > 512);
        let sync_found = mp3_bytes
            .windows(2)
            .any(|w| w[0] == 0xFF && (w[1] & 0xE0) == 0xE0);
        assert!(sync_found, "MP3 frame sync should be present");
        assert_ne!(&mp3_bytes[..3], b"ID3");
    }

    #[test]
    fn execute_convert_wav_to_wav_standalone_is_byte_copy() {
        // No normalize, WAV output. The bext chunk MUST survive
        // verbatim — this test is the byte-exact contract regression
        // guard for the convert_audio path.
        let sample_rate = 48_000_u32;
        let fmt_chunk = {
            let mut p = Vec::new();
            p.extend_from_slice(&1_u16.to_le_bytes());
            p.extend_from_slice(&1_u16.to_le_bytes());
            p.extend_from_slice(&sample_rate.to_le_bytes());
            p.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            p.extend_from_slice(&2_u16.to_le_bytes());
            p.extend_from_slice(&16_u16.to_le_bytes());
            p
        };
        let bext_payload = b"bext-test-payload-byte-exact".as_ref();
        let data = vec![0_u8; (sample_rate as usize) * 2]; // 1 s silence, safe for the silence-trim invariants
        let chunks = vec![
            Chunk {
                id: *b"fmt ",
                payload: fmt_chunk,
            },
            Chunk {
                id: *b"bext",
                payload: bext_payload.to_vec(),
            },
            Chunk {
                id: *b"data",
                payload: data.clone(),
            },
        ];
        let riff_bytes = build_riff_bytes(&chunks);

        let input = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(input.path(), &riff_bytes).unwrap();
        let output = tempfile::NamedTempFile::new().unwrap();
        let output_path = output.path().to_path_buf();
        output.close().unwrap();

        let report = run_convert(
            input.path(),
            &output_path,
            None,
            OutputFormat::Wav,
            false,
            false,
        )
        .unwrap();
        assert_eq!(report.output_format, "wav");
        assert!(report.preserved_chunks.iter().any(|c| c == "bext"));

        let out_bytes = std::fs::read(&output_path).unwrap();
        let found = out_bytes
            .windows(bext_payload.len())
            .any(|w| w == bext_payload);
        assert!(found, "bext payload lost during WAV round-trip");
    }

    /// fmt + data + a `C2PA` chunk + LIST/INFO + an `id3 ` chunk whose
    /// cover PNG carries `caBX` and which holds a C2PA GEOB frame.
    fn chunks_with_c2pa() -> Vec<Chunk> {
        use crate::audio::c2pa::tests::{id3_tag_with_c2pa, jumbf_store};
        let sample_rate = 44_100_u32;
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&sample_rate.to_le_bytes());
        fmt.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        fmt.extend_from_slice(&2_u16.to_le_bytes());
        fmt.extend_from_slice(&16_u16.to_le_bytes());
        let data: Vec<u8> = (0..sample_rate / 5)
            .flat_map(|i| ((i as i16).wrapping_mul(700) ^ 0x1234).to_le_bytes())
            .collect();
        let chunk = |id: &[u8; 4], payload: Vec<u8>| Chunk { id: *id, payload };
        vec![
            chunk(b"fmt ", fmt),
            chunk(b"data", data),
            chunk(b"C2PA", jumbf_store()),
            chunk(b"LIST", b"INFOINAM\x06\0\0\0Fleur\0".to_vec()),
            chunk(b"id3 ", id3_tag_with_c2pa(id3::Version::Id3v23)),
        ]
    }

    fn cbr_128() -> OutputFormat {
        OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128))
    }

    #[test]
    fn c2pa_is_removed_from_wav_and_mp3_while_other_chunks_stay_byte_exact() {
        use crate::audio::c2pa::tests::clean_png;
        use crate::audio::c2pa::{strip_chunks, Stripped};
        let input_chunks = chunks_with_c2pa();
        let input_bytes = build_riff_bytes(&input_chunks);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("fleur.wav");
        std::fs::write(&input, &input_bytes).unwrap();

        let wav = dir.path().join("fleur.nomayeah.wav");
        let report = run_convert(&input, &wav, None, OutputFormat::Wav, false, false).unwrap();
        assert!(report.c2pa_removed);
        assert_eq!(report.preserved_chunks, ["fmt", "data", "LIST", "id3"]);
        let mut output = RiffFile::read(&wav).unwrap();
        let ids: Vec<_> = output.chunks.iter().map(|c| c.id).collect();
        assert_eq!(ids, [*b"fmt ", *b"data", *b"LIST", *b"id3 "]);
        // fmt, data and LIST (input index 3, after the dropped C2PA chunk).
        for (out, source) in [(0, 0), (1, 1), (2, 3)] {
            assert_eq!(output.chunks[out].payload, input_chunks[source].payload);
        }
        let tag = id3::Tag::read_from2(std::io::Cursor::new(&output.chunks[3].payload)).unwrap();
        assert!(tag.pictures().all(|picture| picture.data == clean_png()));
        assert_eq!(strip_chunks(&mut output.chunks), Stripped::default());

        let mp3 = dir.path().join("fleur.mp3");
        let report = run_convert(&input, &mp3, None, cbr_128(), true, false).unwrap();
        assert!(report.c2pa_removed);
        assert!(report.metadata_copied);
        assert!(report.metadata_written);
        assert!(report.artwork_embedded);
        let tag = id3::Tag::read_from_path(&mp3).unwrap();
        assert_eq!(tag.pictures().count(), 1);
        assert!(tag.pictures().all(|picture| picture.data == clean_png()));
        assert!(tag
            .encapsulated_objects()
            .all(|object| object.mime_type != "application/c2pa"));
        assert!(tag
            .encapsulated_objects()
            .any(|object| object.mime_type == "application/octet-stream"));

        assert_eq!(std::fs::read(&input).unwrap(), input_bytes);
    }

    #[test]
    fn keep_c2pa_reproduces_the_previous_output() {
        use crate::audio::c2pa::tests::png_with_c2pa;
        use id3::TagLike as _;
        let input_chunks = chunks_with_c2pa();
        let input_bytes = build_riff_bytes(&input_chunks);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("fleur.wav");
        std::fs::write(&input, &input_bytes).unwrap();

        let wav = dir.path().join("fleur.nomayeah.wav");
        let report = run_convert(&input, &wav, None, OutputFormat::Wav, false, true).unwrap();
        assert!(!report.c2pa_removed);
        assert_eq!(std::fs::read(&wav).unwrap(), input_bytes);

        let mp3 = dir.path().join("fleur.mp3");
        let report = run_convert(&input, &mp3, None, cbr_128(), true, true).unwrap();
        assert!(!report.c2pa_removed);
        assert!(report.metadata_copied);
        assert!(report.metadata_written);
        assert!(report.artwork_embedded);

        let riff = RiffFile::read(&input).unwrap();
        let read = wav_codec::read_from_riff(&riff).unwrap();
        let write_opts = OutputMetadataOptions::default().to_write_options(true);
        let (id3_bytes, _) = encode_id3v2_for_mp3(
            extract_riff_id3_payload(&input_chunks),
            &read.metadata,
            &write_opts,
        )
        .unwrap();
        let expected = encode_pcm_chunk_to_mp3_with_id3_bytes(
            &input_chunks[1].payload,
            &riff.fmt_info().unwrap(),
            &Mp3Config {
                bitrate_mode: Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128),
            },
            Some(&id3_bytes),
        )
        .unwrap();
        assert_eq!(std::fs::read(&mp3).unwrap(), expected.bytes);

        let tag = id3::Tag::read_from_path(&mp3).unwrap();
        assert_eq!(tag.title(), Some("Fleur"));
        assert_eq!(tag.pictures().count(), 1);
        assert!(tag
            .pictures()
            .all(|picture| picture.data == png_with_c2pa()));
        assert!(tag
            .encapsulated_objects()
            .any(|object| object.mime_type == "application/c2pa"));
        assert!(tag
            .encapsulated_objects()
            .any(|object| object.mime_type == "application/octet-stream"));
    }

    #[test]
    fn wav_and_mp3_conversion_never_replace_an_existing_final() {
        let sample_rate = 48_000_u32;
        let fmt = {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&1_u16.to_le_bytes());
            bytes.extend_from_slice(&1_u16.to_le_bytes());
            bytes.extend_from_slice(&sample_rate.to_le_bytes());
            bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            bytes.extend_from_slice(&2_u16.to_le_bytes());
            bytes.extend_from_slice(&16_u16.to_le_bytes());
            bytes
        };
        let input_bytes = build_riff_bytes(&[
            Chunk {
                id: *b"fmt ",
                payload: fmt,
            },
            Chunk {
                id: *b"data",
                payload: vec![0; sample_rate as usize * 2],
            },
        ]);
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.wav");
        std::fs::write(&input, &input_bytes).unwrap();

        let wav_output = directory.path().join("protected.wav");
        std::fs::write(&wav_output, b"wav sentinel").unwrap();
        let wav_error =
            run_convert(&input, &wav_output, None, OutputFormat::Wav, false, false).unwrap_err();
        assert!(matches!(wav_error, AppError::OutputConflict(_)));

        let mp3_output = directory.path().join("protected.mp3");
        std::fs::write(&mp3_output, b"mp3 sentinel").unwrap();
        let mp3_error = run_convert(
            &input,
            &mp3_output,
            None,
            OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128)),
            false,
            false,
        )
        .unwrap_err();
        assert!(matches!(mp3_error, AppError::OutputConflict(_)));

        assert_eq!(std::fs::read(&input).unwrap(), input_bytes);
        assert_eq!(std::fs::read(&wav_output).unwrap(), b"wav sentinel");
        assert_eq!(std::fs::read(&mp3_output).unwrap(), b"mp3 sentinel");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 3);
    }

    #[test]
    fn mp3_encode_failure_reports_the_input_path_not_the_unwritten_output() {
        // The MP3 output file is only created by `write_noclobber` *after*
        // `encode_pcm_chunk_to_mp3_with_id3_bytes` succeeds. If encoding fails
        // first (here: an unsupported 3-channel stream), the reported error path
        // must point at the input that failed to encode, not at an output file
        // that was never created.
        let sample_rate = 44_100_u32;
        let fmt_chunk = {
            let mut p = Vec::new();
            p.extend_from_slice(&1_u16.to_le_bytes()); // PCM
            p.extend_from_slice(&3_u16.to_le_bytes()); // 3 channels: unsupported by the MP3 encoder
            p.extend_from_slice(&sample_rate.to_le_bytes());
            p.extend_from_slice(&(sample_rate * 6).to_le_bytes());
            p.extend_from_slice(&6_u16.to_le_bytes()); // block_align
            p.extend_from_slice(&16_u16.to_le_bytes()); // 16-bit
            p
        };
        let data = vec![0_u8; (sample_rate as usize) * 6];
        let chunks = vec![
            Chunk {
                id: *b"fmt ",
                payload: fmt_chunk,
            },
            Chunk {
                id: *b"data",
                payload: data,
            },
        ];
        let riff_bytes = build_riff_bytes(&chunks);

        let directory = tempfile::tempdir().unwrap();
        let input_path = directory.path().join("three-channel.wav");
        std::fs::write(&input_path, &riff_bytes).unwrap();
        let output_path = directory.path().join("three-channel.mp3");

        let format = OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128));
        let error = run_convert(&input_path, &output_path, None, format, false, false).unwrap_err();

        assert_eq!(error.stage(), "encode");
        assert_eq!(
            error.path(),
            Some(input_path.as_path()),
            "error path should be the input that failed to encode"
        );
        assert!(
            !output_path.exists(),
            "output must not be created on encode failure"
        );
    }

    #[test]
    fn ogg_quality_accepts_zero_through_ten_only() {
        for value in 0_u8..=10 {
            assert_eq!(OggQuality::new(value).unwrap().value(), value);
        }
        for value in [11_u8, 50, 255] {
            assert!(OggQuality::new(value).is_err(), "{value} should reject");
        }
    }

    #[test]
    fn convert_runs_a_validated_job_and_leaves_the_input_untouched() {
        const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/metadata.wav");
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("metadata.wav");
        let output = dir.path().join("metadata.nomayeah.ogg");
        std::fs::write(&input, FIXTURE).unwrap();

        let report = convert(&ConvertJob {
            input: input.clone(),
            output: output.clone(),
            normalize: Some(NormalizeConfig::default()),
            format: OutputFormat::Ogg {
                quality: OggQuality::new(3).unwrap(),
                mono: false,
            },
            copy_metadata: true,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        })
        .unwrap();

        assert_eq!(report.output_format, "ogg");
        assert!(report.normalize_applied);
        assert!(!report.metadata_written);
        assert!(!report.artwork_embedded);
        assert_eq!(report.output_path, output.display().to_string());
        assert_eq!(&std::fs::read(&output).unwrap()[..4], b"OggS");
        assert_eq!(std::fs::read(&input).unwrap(), FIXTURE);
    }

    #[test]
    fn convert_rejects_paths_that_fail_validation_without_writing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        std::fs::write(&input, b"not read before validation").unwrap();
        let job = |input: &Path, output: &Path, format| ConvertJob {
            input: input.to_path_buf(),
            output: output.to_path_buf(),
            normalize: None,
            format,
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        };

        for rejected in [
            job(
                Path::new("in.wav"),
                &dir.path().join("a.wav"),
                OutputFormat::Wav,
            ),
            job(
                &dir.path().join("in.txt"),
                &dir.path().join("b.wav"),
                OutputFormat::Wav,
            ),
            job(&input, &dir.path().join("c.mp3"), OutputFormat::Wav),
        ] {
            assert!(matches!(
                convert(&rejected),
                Err(AppError::InvalidPath { .. })
            ));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn flac_export_is_lossless_supports_normalize_c2pa_and_no_clobber() {
        use crate::audio::c2pa::tests::{clean_png, png_with_c2pa};
        use crate::metadata::codec::flac as flac_codec;

        // 1. C2PA-bearing WAV -> FLAC strips C2PA by default, preserves tags/cover, and keeps samples bit-exact.
        let input_chunks = chunks_with_c2pa();
        let input_bytes = build_riff_bytes(&input_chunks);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("fleur.wav");
        std::fs::write(&input, &input_bytes).unwrap();

        let flac_clean = dir.path().join("fleur.nomayeah.flac");
        let report = run_convert(&input, &flac_clean, None, OutputFormat::Flac, true, false)
            .expect("convert WAV -> FLAC");
        assert_eq!(report.output_format, "flac");
        assert!(report.metadata_copied);
        assert!(report.metadata_written);
        assert!(report.artwork_embedded);
        assert!(report.c2pa_removed);
        assert!(report.preserved_chunks.is_empty());
        assert_eq!(report.sample_rate, 44_100);
        assert_eq!(report.channels, 1);
        assert_eq!(report.bits_per_sample, 16);

        let flac_bytes = std::fs::read(&flac_clean).unwrap();
        assert_eq!(&flac_bytes[..4], b"fLaC");
        assert_eq!(report.output_size_bytes, flac_bytes.len() as u64);

        // Verify bit-exact PCM sample round-trip through claxon.
        let mut reader = claxon::FlacReader::new(std::io::Cursor::new(&flac_bytes)).unwrap();
        let decoded: Vec<i32> = reader.samples().map(Result::unwrap).collect();
        let expected: Vec<i32> = input_chunks[1]
            .payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| i32::from(i16::from_le_bytes(b)))
            .collect();
        assert_eq!(decoded, expected);

        let snap = flac_codec::read_path(&flac_clean).unwrap();
        assert_eq!(snap.metadata.title.as_deref(), Some("Fleur"));
        assert_eq!(snap.metadata.pictures.len(), 1);
        assert_eq!(
            snap.metadata.pictures[0].raw_bytes.as_deref(),
            Some(clean_png().as_slice())
        );
        assert!(!snap.metadata.pictures[0].has_c2pa);
        assert!(snap.diagnostics.c2pa_locations.is_empty());

        // 2. keep_c2pa = true preserves C2PA in the FLAC PICTURE block.
        let flac_kept = dir.path().join("fleur_kept.flac");
        let kept_report = run_convert(&input, &flac_kept, None, OutputFormat::Flac, true, true)
            .expect("convert WAV -> FLAC keep_c2pa");
        assert!(!kept_report.c2pa_removed);
        let kept_snap = flac_codec::read_path(&flac_kept).unwrap();
        assert_eq!(
            kept_snap.metadata.pictures[0].raw_bytes.as_deref(),
            Some(png_with_c2pa().as_slice())
        );
        assert!(kept_snap.metadata.pictures[0].has_c2pa);

        // 3. no-clobber refuses to overwrite an existing .flac file.
        let conflict =
            run_convert(&input, &flac_clean, None, OutputFormat::Flac, false, false).unwrap_err();
        assert!(matches!(conflict, AppError::OutputConflict(_)));
        assert_eq!(std::fs::read(&flac_clean).unwrap(), flac_bytes);

        // 4. Normalize + 24-bit stereo WAV -> FLAC matches normalized WAV data chunk sample-for-sample.
        let rate = 48_000_u32;
        let mut fmt24 = Vec::new();
        fmt24.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        fmt24.extend_from_slice(&2_u16.to_le_bytes()); // stereo
        fmt24.extend_from_slice(&rate.to_le_bytes());
        fmt24.extend_from_slice(&(rate * 6).to_le_bytes());
        fmt24.extend_from_slice(&6_u16.to_le_bytes()); // block_align
        fmt24.extend_from_slice(&24_u16.to_le_bytes()); // 24-bit
        let mut pcm24 = Vec::new();
        for frame in 0..rate {
            let s: i32 = if frame < rate / 5 || frame >= rate * 4 / 5 {
                0
            } else {
                ((frame as f64 * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin()
                    * 4_000_000.0) as i32
            };
            pcm24.extend_from_slice(&s.to_le_bytes()[..3]);
            pcm24.extend_from_slice(&(-s).to_le_bytes()[..3]);
        }
        let wav24_in = dir.path().join("master24.wav");
        std::fs::write(
            &wav24_in,
            build_riff_bytes(&[
                Chunk {
                    id: *b"fmt ",
                    payload: fmt24,
                },
                Chunk {
                    id: *b"data",
                    payload: pcm24,
                },
            ]),
        )
        .unwrap();

        let norm_cfg = NormalizeConfig {
            head_ms: 100,
            tail_ms: 150,
            silence_threshold_dbfs: -60.0,
            fade_out: None,
        };
        let norm_wav = dir.path().join("master24.nomayeah.wav");
        let norm_flac = dir.path().join("master24.nomayeah.flac");
        let wav_rep = run_convert(
            &wav24_in,
            &norm_wav,
            Some(norm_cfg),
            OutputFormat::Wav,
            false,
            false,
        )
        .unwrap();
        let flac_rep = run_convert(
            &wav24_in,
            &norm_flac,
            Some(norm_cfg),
            OutputFormat::Flac,
            false,
            false,
        )
        .unwrap();
        assert!(flac_rep.normalize_applied);
        assert_eq!(
            flac_rep.resulting_duration_ms,
            wav_rep.resulting_duration_ms
        );
        assert_eq!(
            flac_rep.detected_head_silence_ms,
            wav_rep.detected_head_silence_ms
        );
        assert_eq!(
            flac_rep.detected_tail_silence_ms,
            wav_rep.detected_tail_silence_ms
        );

        let wav_riff = RiffFile::read(&norm_wav).unwrap();
        let wav_data = &wav_riff.chunks[wav_riff.data_chunk_index().unwrap()].payload;
        let expected_24: Vec<i32> = wav_data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&[b0, b1, b2]| i32::from_le_bytes([0, b0, b1, b2]) >> 8)
            .collect();
        let mut flac_reader = claxon::FlacReader::open(&norm_flac).unwrap();
        assert_eq!(flac_reader.streaminfo().bits_per_sample, 24);
        assert_eq!(flac_reader.streaminfo().sample_rate, 48_000);
        let actual_24: Vec<i32> = flac_reader.samples().map(Result::unwrap).collect();
        assert_eq!(actual_24, expected_24);

        // Original input untouched.
        assert_eq!(std::fs::read(&input).unwrap(), input_bytes);
    }

    #[test]
    fn flac_encode_failure_reports_the_input_path_not_the_unwritten_output() {
        let sample_rate = 48_000_u32;
        let mut fmt_chunk = Vec::new();
        fmt_chunk.extend_from_slice(&FmtInfo::TAG_IEEE_FLOAT.to_le_bytes());
        fmt_chunk.extend_from_slice(&2_u16.to_le_bytes());
        fmt_chunk.extend_from_slice(&sample_rate.to_le_bytes());
        fmt_chunk.extend_from_slice(&(sample_rate * 8).to_le_bytes());
        fmt_chunk.extend_from_slice(&8_u16.to_le_bytes());
        fmt_chunk.extend_from_slice(&32_u16.to_le_bytes());

        let riff_bytes = build_riff_bytes(&[
            Chunk {
                id: *b"fmt ",
                payload: fmt_chunk,
            },
            Chunk {
                id: *b"data",
                payload: vec![0_u8; 4800 * 8],
            },
        ]);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("float32.wav");
        let output = dir.path().join("float32.nomayeah.flac");
        std::fs::write(&input, &riff_bytes).unwrap();

        let err = run_convert(&input, &output, None, OutputFormat::Flac, false, false).unwrap_err();
        assert_eq!(err.code(), "unsupported_format");
        assert_eq!(err.stage(), "encode");
        assert!(!err.retryable());
        assert_eq!(err.path(), Some(input.as_path()));
        assert!(
            !output.exists(),
            "output must not be created on encode error"
        );
    }

    #[test]
    fn source_cache_matches_standalone_convert_byte_exact_across_formats() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.wav");
        let frames = 48_000 / 2;
        let mut pcm = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let s = if i < 4800 || i >= frames - 4800 {
                0_i16
            } else {
                ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 16_000.0) as i16
            };
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&(-s).to_le_bytes());
        }
        let mut fmt_payload = Vec::with_capacity(16);
        fmt_payload.extend_from_slice(&1_u16.to_le_bytes());
        fmt_payload.extend_from_slice(&2_u16.to_le_bytes());
        fmt_payload.extend_from_slice(&48_000_u32.to_le_bytes());
        fmt_payload.extend_from_slice(&(48_000_u32 * 4).to_le_bytes());
        fmt_payload.extend_from_slice(&4_u16.to_le_bytes());
        fmt_payload.extend_from_slice(&16_u16.to_le_bytes());
        let riff = build_riff_bytes(&[
            Chunk {
                id: *b"fmt ",
                payload: fmt_payload,
            },
            Chunk {
                id: *b"bext",
                payload: b"CACHE-PARITY-BEXT".to_vec(),
            },
            Chunk {
                id: *b"data",
                payload: pcm,
            },
        ]);
        std::fs::write(&input, &riff).unwrap();

        let patch = TagPatch {
            title: crate::metadata::model::FieldPatch::Set("Cached Title".to_owned()),
            ..TagPatch::default()
        };
        let formats = [
            ("wav_plain", OutputFormat::Wav, None),
            ("wav_patch", OutputFormat::Wav, Some(patch.clone())),
            (
                "mp3",
                OutputFormat::Mp3(Mp3BitrateMode::Cbr(crate::audio::mp3::Mp3CbrKbps::Kbps192)),
                Some(patch.clone()),
            ),
            ("flac", OutputFormat::Flac, Some(patch)),
        ];

        let mut cache = SourceCache::default();
        for (label, format, metadata_patch) in formats {
            let ext = format.kind().extension();
            let direct_out = dir.path().join(format!("direct_{label}.{ext}"));
            let cached_out = dir.path().join(format!("cached_{label}.{ext}"));
            let make_job = |output: PathBuf| ConvertJob {
                input: input.clone(),
                output,
                normalize: Some(NormalizeConfig::default()),
                format,
                copy_metadata: true,
                keep_c2pa: false,
                metadata_patch: metadata_patch.clone(),
                metadata_options: OutputMetadataOptions::default(),
            };
            let direct_rep = convert(&make_job(direct_out.clone())).unwrap();
            let cached_rep = cache.convert(&make_job(cached_out.clone())).unwrap();
            assert_eq!(
                std::fs::read(&cached_out).unwrap(),
                std::fs::read(&direct_out).unwrap(),
                "SourceCache output differed from standalone convert for {label}"
            );
            assert_eq!(cached_rep.output_size_bytes, direct_rep.output_size_bytes);
            assert_eq!(
                cached_rep.resulting_duration_ms,
                direct_rep.resulting_duration_ms
            );
            assert_eq!(cached_rep.preserved_chunks, direct_rep.preserved_chunks);
            assert_eq!(cached_rep.metadata_written, direct_rep.metadata_written);
        }
    }

    #[test]
    fn wav_tag_patch_preserves_second_data_chunk_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let mut fmt_payload = Vec::with_capacity(16);
        fmt_payload.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        fmt_payload.extend_from_slice(&1_u16.to_le_bytes()); // mono
        fmt_payload.extend_from_slice(&44_100_u32.to_le_bytes());
        fmt_payload.extend_from_slice(&(44_100_u32 * 2).to_le_bytes());
        fmt_payload.extend_from_slice(&2_u16.to_le_bytes());
        fmt_payload.extend_from_slice(&16_u16.to_le_bytes());

        let first_pcm: Vec<u8> = [1_i16, 2_i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let second_pcm: Vec<u8> = [3_i16, 4_i16, 5_i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let junk_payload = b"KEEP-ME".to_vec();

        // Case 1: Multiple data chunks separated by JUNK — fmt, data[1,2], JUNK, data[3,4,5].
        let input = dir.path().join("two_data.wav");
        let raw = build_riff_bytes(&[
            Chunk {
                id: *b"fmt ",
                payload: fmt_payload.clone(),
            },
            Chunk {
                id: *b"data",
                payload: first_pcm.clone(),
            },
            Chunk {
                id: *b"JUNK",
                payload: junk_payload.clone(),
            },
            Chunk {
                id: *b"data",
                payload: second_pcm.clone(),
            },
        ]);
        std::fs::write(&input, &raw).unwrap();

        let out_plain = dir.path().join("two_data_plain.wav");
        let plain_job = ConvertJob {
            input: input.clone(),
            output: out_plain.clone(),
            normalize: None,
            format: OutputFormat::Wav,
            copy_metadata: true,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        };
        convert(&plain_job).expect("plain wav convert succeeds");

        let out_patched = dir.path().join("two_data_patched.wav");
        let patched_job = ConvertJob {
            input: input.clone(),
            output: out_patched.clone(),
            normalize: None,
            format: OutputFormat::Wav,
            copy_metadata: true,
            keep_c2pa: false,
            metadata_patch: Some(TagPatch {
                title: crate::metadata::model::FieldPatch::Set("Patched Title".to_owned()),
                ..TagPatch::default()
            }),
            metadata_options: OutputMetadataOptions::default(),
        };
        convert(&patched_job).expect("patched wav convert succeeds");

        for (label, path) in [("plain", &out_plain), ("patched", &out_patched)] {
            let parsed = RiffFile::read(path).expect("read converted wav");
            let data_chunks: Vec<&[u8]> = parsed
                .chunks
                .iter()
                .filter(|c| &c.id == b"data")
                .map(|c| c.payload.as_slice())
                .collect();
            assert_eq!(data_chunks.len(), 2, "{label}: expected 2 data chunks");
            assert_eq!(
                data_chunks[0],
                first_pcm.as_slice(),
                "{label}: first data chunk mismatch"
            );
            assert_eq!(
                data_chunks[1],
                second_pcm.as_slice(),
                "{label}: second data chunk must remain verbatim"
            );
            let junk = parsed
                .chunks
                .iter()
                .find(|c| &c.id == b"JUNK")
                .expect("JUNK chunk preserved");
            assert_eq!(junk.payload, junk_payload);
        }
        let snap = wav_codec::read_path(&out_patched).unwrap();
        assert_eq!(snap.metadata.title.as_deref(), Some("Patched Title"));

        // Case 2: Preceding `id3 ` chunk removed when `copy_metadata == false` shifts
        // `data` chunk index inside the skeleton before `emit_with_data`.
        let input_leading_id3 = dir.path().join("leading_id3_two_data.wav");
        let mut id3_tag = id3::Tag::new();
        id3::TagLike::set_title(&mut id3_tag, "Old Title");
        let mut id3_bytes = Vec::new();
        id3_tag
            .write_to(&mut id3_bytes, id3::Version::Id3v24)
            .unwrap();
        let raw_leading = build_riff_bytes(&[
            Chunk {
                id: *b"fmt ",
                payload: fmt_payload,
            },
            Chunk {
                id: *b"id3 ",
                payload: id3_bytes,
            },
            Chunk {
                id: *b"data",
                payload: first_pcm.clone(),
            },
            Chunk {
                id: *b"JUNK",
                payload: junk_payload.clone(),
            },
            Chunk {
                id: *b"data",
                payload: second_pcm.clone(),
            },
        ]);
        std::fs::write(&input_leading_id3, &raw_leading).unwrap();

        let out_shifted = dir.path().join("leading_id3_shifted.wav");
        let shifted_job = ConvertJob {
            input: input_leading_id3,
            output: out_shifted.clone(),
            normalize: None,
            format: OutputFormat::Wav,
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: Some(TagPatch {
                title: crate::metadata::model::FieldPatch::Set("Fresh Title".to_owned()),
                ..TagPatch::default()
            }),
            metadata_options: OutputMetadataOptions::default(),
        };
        convert(&shifted_job).expect("shifted-index wav convert succeeds");
        let parsed_shifted = RiffFile::read(&out_shifted).unwrap();
        let shifted_data: Vec<&[u8]> = parsed_shifted
            .chunks
            .iter()
            .filter(|c| &c.id == b"data")
            .map(|c| c.payload.as_slice())
            .collect();
        assert_eq!(
            shifted_data,
            vec![first_pcm.as_slice(), second_pcm.as_slice()]
        );
        let shifted_snap = wav_codec::read_path(&out_shifted).unwrap();
        assert_eq!(shifted_snap.metadata.title.as_deref(), Some("Fresh Title"));
    }

    #[test]
    fn source_cache_reloads_when_file_content_changes_with_same_len_and_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.wav");
        let replacement = dir.path().join("replacement.wav");

        let make_mono_pcm16_wav = |sample: i16, frames: usize| {
            let mut fmt_payload = Vec::with_capacity(16);
            fmt_payload.extend_from_slice(&1_u16.to_le_bytes());
            fmt_payload.extend_from_slice(&1_u16.to_le_bytes());
            fmt_payload.extend_from_slice(&48_000_u32.to_le_bytes());
            fmt_payload.extend_from_slice(&(48_000_u32 * 2).to_le_bytes());
            fmt_payload.extend_from_slice(&2_u16.to_le_bytes());
            fmt_payload.extend_from_slice(&16_u16.to_le_bytes());
            let mut pcm = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                pcm.extend_from_slice(&sample.to_le_bytes());
            }
            build_riff_bytes(&[
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_payload,
                },
                Chunk {
                    id: *b"data",
                    payload: pcm,
                },
            ])
        };

        // 100,000 frames = 200,000 bytes (> 128 KiB) so we also verify middle-of-file edits.
        let frames = 100_000_usize;
        let wav_a = make_mono_pcm16_wav(1234, frames);
        let wav_b = make_mono_pcm16_wav(4321, frames);
        assert_eq!(wav_a.len(), wav_b.len());

        std::fs::write(&input, &wav_a).unwrap();
        let orig_mtime = std::fs::metadata(&input).unwrap().modified().unwrap();

        let mut cache = SourceCache::default();
        let out_wav = dir.path().join("out_1.wav");
        cache
            .convert(&ConvertJob {
                input: input.clone(),
                output: out_wav.clone(),
                normalize: None,
                format: OutputFormat::Wav,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: None,
                metadata_options: OutputMetadataOptions::default(),
            })
            .unwrap();

        // Case 1: Replace input by moving a different file with identical size and mtime.
        std::fs::write(&replacement, &wav_b).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        std::fs::rename(&replacement, &input).unwrap();
        assert_eq!(std::fs::metadata(&input).unwrap().len(), wav_a.len() as u64);
        assert_eq!(
            std::fs::metadata(&input).unwrap().modified().unwrap(),
            orig_mtime
        );

        let out_flac_1 = dir.path().join("out_2.flac");
        cache
            .convert(&ConvertJob {
                input: input.clone(),
                output: out_flac_1.clone(),
                normalize: None,
                format: OutputFormat::Flac,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: None,
                metadata_options: OutputMetadataOptions::default(),
            })
            .unwrap();
        let mut reader = claxon::FlacReader::open(&out_flac_1).unwrap();
        let first_sample = reader.samples().next().unwrap().unwrap();
        assert_eq!(
            first_sample, 4321,
            "SourceCache must reload replaced file even when size and mtime match"
        );

        // Case 2: Overwrite ONLY bytes in the middle (offset > 64 KiB and < len - 64 KiB)
        // in-place while preserving both file length and mtime.
        let mid_sample_idx = frames / 2;
        let data_offset = wav_b.len() - frames * 2;
        let mid_byte_offset = data_offset + mid_sample_idx * 2;
        {
            use std::io::{Seek as _, SeekFrom};
            let mut f = std::fs::File::options().write(true).open(&input).unwrap();
            f.seek(SeekFrom::Start(mid_byte_offset as u64)).unwrap();
            f.write_all(&7777_i16.to_le_bytes()).unwrap();
            f.flush().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        assert_eq!(std::fs::metadata(&input).unwrap().len(), wav_b.len() as u64);
        assert_eq!(
            std::fs::metadata(&input).unwrap().modified().unwrap(),
            orig_mtime
        );

        let out_flac_2 = dir.path().join("out_3.flac");
        cache
            .convert(&ConvertJob {
                input: input.clone(),
                output: out_flac_2.clone(),
                normalize: None,
                format: OutputFormat::Flac,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: None,
                metadata_options: OutputMetadataOptions::default(),
            })
            .unwrap();
        let mut reader2 = claxon::FlacReader::open(&out_flac_2).unwrap();
        let mid_sample = reader2.samples().nth(mid_sample_idx).unwrap().unwrap();
        assert_eq!(
            mid_sample, 7777,
            "SourceCache must detect mid-file in-place modifications when size and mtime match"
        );
    }

    #[test]
    fn source_cache_bypasses_and_releases_when_not_retained() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("single.wav");
        let replacement = dir.path().join("replacement.wav");
        let frames = 1_600_usize;
        let fmt_payload = vec![
            0x01, 0x00, 0x01, 0x00, 0x80, 0xBB, 0x00, 0x00, 0x00, 0x77, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
        ];
        let make_wav = |sample: i16| {
            let mut pcm = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                pcm.extend_from_slice(&sample.to_le_bytes());
            }
            build_riff_bytes(&[
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_payload.clone(),
                },
                Chunk {
                    id: *b"data",
                    payload: pcm,
                },
            ])
        };

        let wav_a = make_wav(1111);
        let wav_b = make_wav(2222);
        std::fs::write(&input, &wav_a).unwrap();
        let orig_mtime = std::fs::metadata(&input).unwrap().modified().unwrap();

        let make_job = |out: PathBuf, format: OutputFormat| ConvertJob {
            input: input.clone(),
            output: out,
            normalize: None,
            format,
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        };

        let mut cache = SourceCache::default();

        // 1. Standalone job (`retain_for_next = false`): bypasses cache retention
        //    and produces byte-exact WAV output.
        let out_single = dir.path().join("out_single.wav");
        cache
            .convert_with_hint(&make_job(out_single.clone(), OutputFormat::Wav), false)
            .unwrap();
        assert!(
            cache.cached.is_none(),
            "single-shot job must not retain a SourceCache entry"
        );
        assert_eq!(std::fs::read(&out_single).unwrap(), wav_a);

        // 2. Two consecutive jobs sharing a source: job 1 retains, job 2 hits and
        //    releases the cached entry on completion.
        let out_shared_1 = dir.path().join("out_shared_1.wav");
        let out_shared_2 = dir.path().join("out_shared_2.flac");
        cache
            .convert_with_hint(&make_job(out_shared_1, OutputFormat::Wav), true)
            .unwrap();
        assert!(
            cache.cached.is_some(),
            "job with matching successor must populate SourceCache"
        );
        cache
            .convert_with_hint(&make_job(out_shared_2.clone(), OutputFormat::Flac), false)
            .unwrap();
        assert!(
            cache.cached.is_none(),
            "final job of a shared-source run must drop the cached entry"
        );
        let mut reader = claxon::FlacReader::open(&out_shared_2).unwrap();
        assert_eq!(reader.samples().next().unwrap().unwrap(), 1111);

        // 3. Final job of a shared-source run still detects same-len/same-mtime
        //    replacement via SHA-256 and reloads without re-caching.
        let out_rep_1 = dir.path().join("out_rep_1.wav");
        let out_rep_2 = dir.path().join("out_rep_2.flac");
        cache
            .convert_with_hint(&make_job(out_rep_1, OutputFormat::Wav), true)
            .unwrap();
        assert!(cache.cached.is_some());

        std::fs::write(&replacement, &wav_b).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        std::fs::rename(&replacement, &input).unwrap();

        cache
            .convert_with_hint(&make_job(out_rep_2.clone(), OutputFormat::Flac), false)
            .unwrap();
        assert!(
            cache.cached.is_none(),
            "cache miss on final shared job must not repopulate SourceCache"
        );
        let mut reader2 = claxon::FlacReader::open(&out_rep_2).unwrap();
        assert_eq!(
            reader2.samples().next().unwrap().unwrap(),
            2222,
            "final shared job must reload replaced input even when size and mtime match"
        );
    }

    #[test]
    fn source_cache_jobs_share_source_checks_identity_fields() {
        let base = ConvertJob {
            input: PathBuf::from("C:/audio/a.wav"),
            output: PathBuf::from("C:/audio/a.nomayeah.wav"),
            normalize: Some(NormalizeConfig::default()),
            format: OutputFormat::Wav,
            copy_metadata: true,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        };

        let same_source_diff_format = ConvertJob {
            output: PathBuf::from("C:/audio/a.nomayeah.flac"),
            format: OutputFormat::Flac,
            ..base.clone()
        };
        assert!(SourceCache::jobs_share_source(
            &base,
            &same_source_diff_format
        ));

        let diff_input = ConvertJob {
            input: PathBuf::from("C:/audio/b.wav"),
            ..same_source_diff_format.clone()
        };
        assert!(!SourceCache::jobs_share_source(&base, &diff_input));

        let diff_normalize = ConvertJob {
            normalize: None,
            ..same_source_diff_format.clone()
        };
        assert!(!SourceCache::jobs_share_source(&base, &diff_normalize));

        let diff_c2pa = ConvertJob {
            keep_c2pa: true,
            ..same_source_diff_format
        };
        assert!(!SourceCache::jobs_share_source(&base, &diff_c2pa));
    }

    #[test]
    fn write_buffered_wav_attaches_write_stage_and_output_path_on_flush_error() {
        #[derive(Debug)]
        struct FailOnWrite;
        impl std::io::Write for FailOnWrite {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated disk full during flush"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = PathBuf::from("C:/out/small.wav");
        // Small WAV (< 64 KiB) fits completely in BufWriter so emit() succeeds
        // and the first underlying write happens only on flush().
        let riff = RiffFile {
            chunks: vec![
                Chunk {
                    id: *b"fmt ",
                    payload: vec![1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0],
                },
                Chunk {
                    id: *b"data",
                    payload: vec![0_u8; 64],
                },
            ],
        };

        let err = write_buffered_wav(&output, FailOnWrite, |writer| riff.emit(writer)).unwrap_err();
        assert_eq!(err.code(), "io_error");
        assert_eq!(err.stage(), "write");
        assert_eq!(err.path(), Some(output.as_path()));
        assert!(err.to_string().contains("simulated disk full during flush"));
    }

    fn build_riff_bytes(chunks: &[Chunk]) -> Vec<u8> {
        use byteorder::{ByteOrder, LittleEndian};
        let total_payload: u64 = chunks.iter().map(Chunk::on_disk_size).sum();
        let riff_size = 4 + total_payload;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let mut size_le = [0_u8; 4];
        LittleEndian::write_u32(&mut size_le, riff_size as u32);
        out.extend_from_slice(&size_le);
        out.extend_from_slice(b"WAVE");
        for c in chunks {
            out.extend_from_slice(&c.id);
            let mut len_le = [0_u8; 4];
            LittleEndian::write_u32(&mut len_le, c.payload.len() as u32);
            out.extend_from_slice(&len_le);
            out.extend_from_slice(&c.payload);
            if c.has_pad_byte() {
                out.push(0);
            }
        }
        out
    }
}
