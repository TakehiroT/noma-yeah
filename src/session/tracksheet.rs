//! Conversion track-sheet state and pure 4-layer metadata resolution (§4.1, §8.2).
//!
//! All data structures here are pure value types operated on by [`super::Session`]:
//! - [`InputMetadata`] tracks asynchronous background tag reads per input WAV.
//! - [`TrackSelection`] manages click / Ctrl+click / Shift+click / Ctrl+A selection.
//! - [`TrackRow`] groups per-format [`super::FileEntry`] rows back into 1 row = 1 track (G8).
//! - [`ResolvedTrackMetadata`] computes the effective tags written to output from
//!   `input < rule < batch < override` along with per-field provenance and A17 no-op pruning.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::{EntryId, FileEntry, FormatSet, Settings, Status};
use crate::error::ProcessingError;
use crate::metadata::actions::{sanitize_filename_stem, TagAction};
use crate::metadata::model::{
    FieldPatch, FileMetadataSnapshot, PicturePatch, PictureSlot, TagPatch, TrackMetadata,
};
use crate::metadata::template::{MismatchKind, Template, TemplateContext};
use crate::pipeline::{ConvertAudioReport, OutputFormatKind};

/// Result of reading input tags and audio stream info for a queued WAV (§8.2 #1).
#[derive(Debug, Clone, Default)]
pub enum InputMetadata {
    /// Background scan has not finished yet (or was not started).
    #[default]
    Pending,
    /// Tag and stream snapshot read successfully via `riff.rs` (skipping PCM `data`).
    Loaded(Box<FileMetadataSnapshot>),
    /// Reading tags failed; the file can still be converted, with a notice shown on the row.
    Failed(String),
}

impl InputMetadata {
    #[must_use]
    pub fn snapshot(&self) -> Option<&FileMetadataSnapshot> {
        match self {
            Self::Loaded(snap) => Some(snap),
            Self::Pending | Self::Failed(_) => None,
        }
    }

    #[must_use]
    pub fn metadata(&self) -> Option<&TrackMetadata> {
        self.snapshot().map(|snap| &snap.metadata)
    }

    #[must_use]
    pub fn duration_ms(&self) -> Option<u64> {
        self.snapshot().and_then(|snap| snap.audio_info.duration_ms)
    }

    #[must_use]
    pub fn has_c2pa(&self) -> bool {
        self.snapshot().is_some_and(|snap| {
            !snap.diagnostics.c2pa_locations.is_empty()
                || snap.metadata.pictures.iter().any(|pic| pic.has_c2pa)
        })
    }

    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        match self {
            Self::Failed(msg) => Some(msg),
            Self::Pending | Self::Loaded(_) => None,
        }
    }
}

/// Multi-selection state for the conversion track sheet, keyed by track `source_id` (§4.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackSelection {
    selected: BTreeSet<EntryId>,
    anchor: Option<EntryId>,
}

impl TrackSelection {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.selected.len()
    }

    #[must_use]
    pub fn contains(&self, id: EntryId) -> bool {
        self.selected.contains(&id)
    }

    pub fn iter(&self) -> impl Iterator<Item = EntryId> + '_ {
        self.selected.iter().copied()
    }

    pub fn select_only(&mut self, id: EntryId) {
        self.selected.clear();
        self.selected.insert(id);
        self.anchor = Some(id);
    }

    pub fn toggle(&mut self, id: EntryId) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
            self.anchor = Some(id);
        } else if self.anchor == Some(id) {
            self.anchor = self.selected.iter().next().copied();
        }
    }

    pub fn select_range(&mut self, ordered_ids: &[EntryId], target: EntryId) {
        let Some(target_pos) = ordered_ids.iter().position(|&id| id == target) else {
            self.select_only(target);
            return;
        };
        let anchor_pos = self
            .anchor
            .and_then(|a| ordered_ids.iter().position(|&id| id == a))
            .unwrap_or(target_pos);
        let (start, end) = if anchor_pos <= target_pos {
            (anchor_pos, target_pos)
        } else {
            (target_pos, anchor_pos)
        };
        self.selected.clear();
        for &id in &ordered_ids[start..=end] {
            self.selected.insert(id);
        }
        if self.anchor.is_none() {
            self.anchor = Some(target);
        }
    }

    pub fn select_all(&mut self, ordered_ids: &[EntryId]) {
        self.selected.clear();
        for &id in ordered_ids {
            self.selected.insert(id);
        }
        if self.anchor.is_none() {
            self.anchor = ordered_ids.first().copied();
        }
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    pub fn retain_existing(&mut self, valid_ids: &BTreeSet<EntryId>) {
        self.selected.retain(|id| valid_ids.contains(id));
        if let Some(a) = self.anchor {
            if !valid_ids.contains(&a) {
                self.anchor = self.selected.iter().next().copied();
            }
        }
    }
}

/// Per-format execution status inside a single [`TrackRow`].
#[derive(Debug, Clone, Copy)]
pub enum SlotState<'a> {
    Queued,
    Processing,
    Done(&'a ConvertAudioReport),
    Failed(&'a ProcessingError),
}

/// One output format stamp belonging to a track row.
#[derive(Debug, Clone)]
pub struct TrackFormatSlot<'a> {
    pub entry_id: Option<EntryId>,
    pub format: OutputFormatKind,
    pub state: SlotState<'a>,
    pub planned_output: Option<&'a PathBuf>,
}

/// One failure attached to a track row (either selection-stage or format conversion).
#[derive(Debug, Clone)]
pub struct TrackFailure<'a> {
    pub format: Option<OutputFormatKind>,
    pub error: &'a ProcessingError,
}

/// Target head/tail silence lengths (ms) snapshotted when a track ran (§2.7, §7 #2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceTarget {
    pub head_ms: u32,
    pub tail_ms: u32,
}

/// Direction of a silence normalization change on one edge (head or tail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceChangeKind {
    /// Input silence exceeded the target and was trimmed.
    Trimmed,
    /// Input silence was shorter than the target and was padded.
    Padded,
    /// Input silence already matched the target length.
    Unchanged,
}

/// Before/after silence measurement on one edge (head or tail) of a normalized track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceEdgeResult {
    pub detected_ms: u64,
    pub target_ms: u32,
}

impl SilenceEdgeResult {
    #[must_use]
    pub fn kind(self) -> SilenceChangeKind {
        match self.detected_ms.cmp(&u64::from(self.target_ms)) {
            std::cmp::Ordering::Greater => SilenceChangeKind::Trimmed,
            std::cmp::Ordering::Less => SilenceChangeKind::Padded,
            std::cmp::Ordering::Equal => SilenceChangeKind::Unchanged,
        }
    }
}

/// Silence normalization outcome of a completed track row (v2 §2.7, §7 #2, AC11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceOutcome {
    /// Silence normalization ran on this track.
    Normalized {
        head: SilenceEdgeResult,
        tail: SilenceEdgeResult,
        fade_out_applied: bool,
    },
    /// Silence normalization was off (`normalize_applied == false`; format conversion only).
    Skipped,
}

/// Before/after duration and silence normalization feedback for a finished track row (§2.7, §7 #2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackSilenceResult {
    pub original_duration_ms: u64,
    pub resulting_duration_ms: u64,
    pub outcome: SilenceOutcome,
}

/// Logical 1-row-per-track view of [`super::Session::files`] (§4.1, §8.2 #3, G8).
#[derive(Debug, Clone)]
pub struct TrackRow<'a> {
    /// Stable track ID (`source_id`, identical to the initial `EntryId` before expansion).
    pub id: EntryId,
    /// Primary backing [`FileEntry`] carrying source name, path, size, and `input_metadata`.
    pub primary: &'a FileEntry,
    /// All underlying entries (1 before planning, N after per-format expansion).
    pub entries: Vec<&'a FileEntry>,
    /// Output format slots for this track (live selected formats when unexpanded, or planned formats).
    pub formats: Vec<TrackFormatSlot<'a>>,
    /// `true` once every expanded output for this track finished with `Status::Done`.
    pub is_completed: bool,
    /// `true` when this track has a valid source WAV and is still waiting to be converted
    /// (completed and selection-error rows are never editable; A15).
    pub editable: bool,
    /// Selection or per-format failures to display in the sub-row (U9).
    pub failures: Vec<TrackFailure<'a>>,
    /// First completed output path (for "保存フォルダーを開く").
    pub first_output_path: Option<PathBuf>,
    /// All completed output paths (for "出力のタグを直す").
    pub done_output_paths: Vec<PathBuf>,
}

impl<'a> TrackRow<'a> {
    /// Returns the track's display duration in ms (finished result if done, else scanned input).
    #[must_use]
    pub fn display_duration_ms(&self) -> Option<u64> {
        for slot in &self.formats {
            if let SlotState::Done(report) = slot.state {
                return Some(report.resulting_duration_ms);
            }
        }
        self.primary.input_metadata.duration_ms()
    }

    /// Returns `true` when any format on this track is currently being converted.
    #[must_use]
    pub fn is_processing(&self) -> bool {
        self.formats
            .iter()
            .any(|slot| matches!(slot.state, SlotState::Processing))
    }

    /// Returns `true` when this track carries a selection-stage error (duplicate / non-WAV).
    #[must_use]
    pub fn is_selection_error(&self) -> bool {
        self.primary.output_format.is_none()
            && matches!(&self.primary.status, Status::Failed(err) if err.stage == "selection")
    }

    /// Returns `true` when this finished or failed-conversion track can be returned to the
    /// queued state for re-conversion with different settings (v2 §2.7 #3).
    #[must_use]
    pub fn can_requeue(&self) -> bool {
        self.primary.source.path.is_some()
            && !self.editable
            && !self.is_selection_error()
            && !self.is_processing()
    }

    /// Number of queued output format slots still waiting to be converted on this track.
    #[must_use]
    pub fn queued_format_count(&self) -> usize {
        if self.primary.source.path.is_none() {
            return 0;
        }
        self.formats
            .iter()
            .filter(|slot| matches!(slot.state, SlotState::Queued))
            .count()
    }

    /// Returns before/after duration and silence normalization feedback from the track's
    /// finished [`ConvertAudioReport`] and the target silence snapshot of its run (§2.7, §7 #2).
    #[must_use]
    pub fn silence_result(
        &self,
        last_run_settings: Option<&Settings>,
    ) -> Option<TrackSilenceResult> {
        let (entry, report) = self.entries.iter().find_map(|entry| match &entry.status {
            Status::Done(report) => Some((*entry, report)),
            _ => None,
        })?;
        let outcome = if report.normalize_applied {
            let target = entry
                .applied_silence_target
                .or_else(|| {
                    last_run_settings.map(|s| SilenceTarget {
                        head_ms: s.head_ms.get(),
                        tail_ms: s.tail_ms.get(),
                    })
                })
                .unwrap_or_else(|| {
                    let defaults = Settings::default();
                    SilenceTarget {
                        head_ms: defaults.head_ms.get(),
                        tail_ms: defaults.tail_ms.get(),
                    }
                });
            SilenceOutcome::Normalized {
                head: SilenceEdgeResult {
                    detected_ms: report.detected_head_silence_ms.unwrap_or(0),
                    target_ms: target.head_ms,
                },
                tail: SilenceEdgeResult {
                    detected_ms: report.detected_tail_silence_ms.unwrap_or(0),
                    target_ms: target.tail_ms,
                },
                fade_out_applied: report.fade_out_applied == Some(true),
            }
        } else {
            SilenceOutcome::Skipped
        };
        Some(TrackSilenceResult {
            original_duration_ms: report.original_duration_ms,
            resulting_duration_ms: report.resulting_duration_ms,
            outcome,
        })
    }
}

/// Builds the canonical 1-row-per-track grouping from `files` and live `formats`.
pub(super) fn group_track_rows<'a>(
    files: &'a [FileEntry],
    live_formats: FormatSet,
) -> Vec<TrackRow<'a>> {
    // Pre-build the template of queued format slots once for unexpanded rows.
    let live_slots: Vec<TrackFormatSlot<'a>> = live_formats
        .iter()
        .map(|format| TrackFormatSlot {
            entry_id: None,
            format,
            state: SlotState::Queued,
            planned_output: None,
        })
        .collect();

    let mut groups: Vec<(EntryId, Vec<&'a FileEntry>)> = Vec::with_capacity(files.len());
    let mut index_by_id: HashMap<EntryId, usize> = HashMap::with_capacity(files.len());
    for entry in files {
        let key = entry.source_id;
        if let Some((last_id, last_entries)) = groups.last_mut() {
            if *last_id == key {
                last_entries.push(entry);
                continue;
            }
        }
        if let Some(&idx) = index_by_id.get(&key) {
            groups[idx].1.push(entry);
        } else {
            let idx = groups.len();
            index_by_id.insert(key, idx);
            groups.push((key, vec![entry]));
        }
    }

    groups
        .into_iter()
        .map(|(id, entries)| {
            let primary = entries[0];
            let unexpanded = entries.len() == 1 && primary.output_format.is_none();

            if unexpanded {
                if let Status::Failed(error) = &primary.status {
                    return TrackRow {
                        id,
                        primary,
                        entries,
                        formats: Vec::new(),
                        is_completed: false,
                        editable: false,
                        failures: vec![TrackFailure {
                            format: None,
                            error,
                        }],
                        first_output_path: None,
                        done_output_paths: Vec::new(),
                    };
                }
                let editable =
                    primary.source.path.is_some() && matches!(primary.status, Status::Queued);
                return TrackRow {
                    id,
                    primary,
                    entries,
                    formats: live_slots.clone(),
                    is_completed: false,
                    editable,
                    failures: Vec::new(),
                    first_output_path: None,
                    done_output_paths: Vec::new(),
                };
            }

            let mut formats = Vec::with_capacity(entries.len());
            let mut failures = Vec::new();
            let mut done_output_paths = Vec::new();
            for entry in &entries {
                let format = entry.output_format.unwrap_or(OutputFormatKind::Wav);
                let state = match &entry.status {
                    Status::Queued => SlotState::Queued,
                    Status::Processing => SlotState::Processing,
                    Status::Done(report) => {
                        done_output_paths.push(PathBuf::from(&report.output_path));
                        SlotState::Done(report)
                    }
                    Status::Failed(error) => {
                        failures.push(TrackFailure {
                            format: Some(format),
                            error,
                        });
                        SlotState::Failed(error)
                    }
                };
                formats.push(TrackFormatSlot {
                    entry_id: Some(entry.id),
                    format,
                    state,
                    planned_output: entry.planned_output.as_ref(),
                });
            }
            let is_completed =
                !entries.is_empty() && entries.iter().all(|e| matches!(e.status, Status::Done(_)));
            let editable = primary.source.path.is_some()
                && entries.iter().all(|e| matches!(e.status, Status::Queued));
            let first_output_path = done_output_paths.first().cloned();

            TrackRow {
                id,
                primary,
                entries,
                formats,
                is_completed,
                editable,
                failures,
                first_output_path,
                done_output_paths,
            }
        })
        .collect()
}

/// Which layer produced a resolved output tag value (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagLayer {
    /// Inherited unchanged from the input WAV.
    Input,
    /// Derived by a conversion rule (applies to tracks added later too).
    Rule,
    /// Common batch layer ("すべての曲").
    Batch,
    /// Individual track override ("この曲だけ").
    Override,
}

impl TagLayer {
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Input => "",
            Self::Rule => "ルール",
            Self::Batch => "共通",
            Self::Override => "個別",
        }
    }

    #[must_use]
    pub const fn accessible_label(self) -> &'static str {
        match self {
            Self::Input => "入力タグ",
            Self::Rule => "ルール",
            Self::Batch => "すべての曲の共通設定",
            Self::Override => "この曲の個別設定",
        }
    }
}

/// Resolved value and provenance for a single tag field on one track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedField<T> {
    pub input: Option<T>,
    pub value: Option<T>,
    pub layer: TagLayer,
    pub cleared: bool,
}

impl<T> ResolvedField<T> {
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.layer != TagLayer::Input
    }
}

/// Resolved artwork state for one conversion track.
#[derive(Debug, Clone)]
pub struct ResolvedArtwork<'a> {
    pub input_picture: Option<&'a PictureSlot>,
    pub patch: &'a PicturePatch,
    pub layer: TagLayer,
    pub cleared: bool,
}

impl ResolvedArtwork<'_> {
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.layer != TagLayer::Input
    }
}

/// Full 4-layer resolved metadata for one track (pure computation, zero disk I/O; §8.2 #4).
#[derive(Debug, Clone)]
pub struct ResolvedTrackMetadata<'a> {
    pub title: ResolvedField<String>,
    pub artist: ResolvedField<String>,
    pub album: ResolvedField<String>,
    pub album_artist: ResolvedField<String>,
    pub track_number: ResolvedField<u32>,
    pub track_total: ResolvedField<u32>,
    pub disc_number: ResolvedField<u32>,
    pub disc_total: ResolvedField<u32>,
    pub date: ResolvedField<String>,
    pub genre: ResolvedField<String>,
    pub composer: ResolvedField<String>,
    pub comment: ResolvedField<String>,
    pub lyrics: ResolvedField<String>,
    pub bpm: ResolvedField<u32>,
    pub initial_key: ResolvedField<String>,
    pub copyright: ResolvedField<String>,
    pub publisher: ResolvedField<String>,
    pub isrc: ResolvedField<String>,
    pub encoder: ResolvedField<String>,
    pub custom: BTreeMap<String, ResolvedField<Vec<String>>>,
    pub artwork: ResolvedArtwork<'a>,
}

impl ResolvedTrackMetadata<'_> {
    /// Counts fields (excluding artwork) whose output differs from the input WAV.
    #[must_use]
    pub fn changed_text_field_count(&self) -> usize {
        let std_flags = [
            self.title.is_changed(),
            self.artist.is_changed(),
            self.album.is_changed(),
            self.album_artist.is_changed(),
            self.track_number.is_changed(),
            self.track_total.is_changed(),
            self.disc_number.is_changed(),
            self.disc_total.is_changed(),
            self.date.is_changed(),
            self.genre.is_changed(),
            self.composer.is_changed(),
            self.comment.is_changed(),
            self.lyrics.is_changed(),
            self.bpm.is_changed(),
            self.initial_key.is_changed(),
            self.copyright.is_changed(),
            self.publisher.is_changed(),
            self.isrc.is_changed(),
            self.encoder.is_changed(),
        ];
        std_flags.into_iter().filter(|&b| b).count()
            + self.custom.values().filter(|f| f.is_changed()).count()
    }
}

fn resolve_one<T: Clone + PartialEq>(
    input: Option<&T>,
    rule: Option<&FieldPatch<T>>,
    batch: &FieldPatch<T>,
    file_override: Option<&FieldPatch<T>>,
) -> ResolvedField<T> {
    let mut value = input.cloned();
    let mut layer = TagLayer::Input;
    // Layers apply bottom-up (input < rule < batch < override); the last one that writes wins.
    for (patch, patch_layer) in [
        (rule, TagLayer::Rule),
        (Some(batch), TagLayer::Batch),
        (file_override, TagLayer::Override),
    ] {
        match patch {
            None | Some(FieldPatch::Keep) => {}
            Some(FieldPatch::Set(v)) => {
                value = Some(v.clone());
                layer = patch_layer;
            }
            Some(FieldPatch::Clear) => {
                value = None;
                layer = patch_layer;
            }
        }
    }
    // A value equal to the input is unchanged, whichever layer wrote it (A17).
    if value.as_ref() == input {
        layer = TagLayer::Input;
    }
    ResolvedField {
        cleared: value.is_none() && input.is_some(),
        input: input.cloned(),
        value,
        layer,
    }
}

/// Pure function computing a track's resolved output metadata from
/// input < rule < batch < override (§4.1, §8.2 #4).
#[must_use]
pub fn resolve_track_metadata<'a>(
    input: Option<&'a TrackMetadata>,
    copy_metadata: bool,
    formats: FormatSet,
    rule: Option<&'a TagPatch>,
    batch: &'a TagPatch,
    file_override: Option<&'a TagPatch>,
) -> ResolvedTrackMetadata<'a> {
    // WAV always preserves its source tags on Stage 4 bypass; MP3/FLAC/OGG inherit only when copy_metadata is on.
    let base = if inherits_input_tags(copy_metadata, formats) {
        input
    } else {
        None
    };

    let mut custom_keys: BTreeSet<String> = BTreeSet::new();
    if let Some(m) = base {
        custom_keys.extend(m.custom.keys().cloned());
    }
    for patch in [rule, Some(batch), file_override].into_iter().flatten() {
        custom_keys.extend(
            patch
                .custom
                .keys()
                .map(|k| TrackMetadata::normalize_custom_key(k)),
        );
    }
    let mut custom = BTreeMap::new();
    for key in custom_keys {
        if key.is_empty() {
            continue;
        }
        let resolved = resolve_one(
            base.and_then(|m| m.custom.get(&key)),
            rule.and_then(|r| r.custom.get(&key)),
            batch.custom.get(&key).unwrap_or(&FieldPatch::Keep),
            file_override.and_then(|ov| ov.custom.get(&key)),
        );
        if resolved.value.is_some() || resolved.is_changed() {
            custom.insert(key, resolved);
        }
    }

    let input_picture = base.and_then(|m| m.pictures.first());
    let (pic_patch, pic_layer) = match file_override.filter(|ov| !ov.pictures.is_keep()) {
        Some(ov) => (&ov.pictures, TagLayer::Override),
        None if !batch.pictures.is_keep() => (&batch.pictures, TagLayer::Batch),
        None => (&batch.pictures, TagLayer::Input),
    };
    let pic_cleared = matches!(pic_patch, PicturePatch::ClearAll);
    let pic_layer = if pic_cleared && input_picture.is_none() {
        TagLayer::Input
    } else {
        pic_layer
    };

    macro_rules! field {
        ($name:ident) => {
            resolve_one(
                base.and_then(|m| m.$name.as_ref()),
                rule.map(|r| &r.$name),
                &batch.$name,
                file_override.map(|o| &o.$name),
            )
        };
    }
    ResolvedTrackMetadata {
        title: field!(title),
        artist: field!(artist),
        album: field!(album),
        album_artist: field!(album_artist),
        track_number: field!(track_number),
        track_total: field!(track_total),
        disc_number: field!(disc_number),
        disc_total: field!(disc_total),
        date: field!(date),
        genre: field!(genre),
        composer: field!(composer),
        comment: field!(comment),
        lyrics: field!(lyrics),
        bpm: field!(bpm),
        initial_key: field!(initial_key),
        copyright: field!(copyright),
        publisher: field!(publisher),
        isrc: field!(isrc),
        encoder: field!(encoder),
        custom,
        artwork: ResolvedArtwork {
            input_picture,
            patch: pic_patch,
            layer: pic_layer,
            cleared: pic_cleared,
        },
    }
}

/// Whether output files start from the input WAV's tags (§3.2): WAV always keeps
/// its chunks, other formats only when "copy metadata" is on. Rules read the same base.
#[must_use]
pub fn inherits_input_tags(copy_metadata: bool, formats: FormatSet) -> bool {
    copy_metadata || formats.contains(OutputFormatKind::Wav)
}

/// Clones the text tags of `meta` without picture bytes (tools and rules never read them).
#[must_use]
pub fn text_metadata(meta: &TrackMetadata) -> TrackMetadata {
    TrackMetadata {
        title: meta.title.clone(),
        artist: meta.artist.clone(),
        album: meta.album.clone(),
        album_artist: meta.album_artist.clone(),
        track_number: meta.track_number,
        track_total: meta.track_total,
        disc_number: meta.disc_number,
        disc_total: meta.disc_total,
        date: meta.date.clone(),
        genre: meta.genre.clone(),
        composer: meta.composer.clone(),
        comment: meta.comment.clone(),
        lyrics: meta.lyrics.clone(),
        bpm: meta.bpm,
        initial_key: meta.initial_key.clone(),
        copyright: meta.copyright.clone(),
        publisher: meta.publisher.clone(),
        isrc: meta.isrc.clone(),
        encoder: meta.encoder.clone(),
        custom: meta.custom.clone(),
        pictures: Vec::new(),
    }
}

impl ResolvedTrackMetadata<'_> {
    /// The resolved text tags as one record (no pictures), e.g. to run a tool or render a name.
    #[must_use]
    pub fn values(&self) -> TrackMetadata {
        TrackMetadata {
            title: self.title.value.clone(),
            artist: self.artist.value.clone(),
            album: self.album.value.clone(),
            album_artist: self.album_artist.value.clone(),
            track_number: self.track_number.value,
            track_total: self.track_total.value,
            disc_number: self.disc_number.value,
            disc_total: self.disc_total.value,
            date: self.date.value.clone(),
            genre: self.genre.value.clone(),
            composer: self.composer.value.clone(),
            comment: self.comment.value.clone(),
            lyrics: self.lyrics.value.clone(),
            bpm: self.bpm.value,
            initial_key: self.initial_key.value.clone(),
            copyright: self.copyright.value.clone(),
            publisher: self.publisher.value.clone(),
            isrc: self.isrc.value.clone(),
            encoder: self.encoder.value.clone(),
            custom: self
                .custom
                .iter()
                .filter_map(|(k, f)| f.value.clone().map(|v| (k.clone(), v)))
                .collect(),
            pictures: Vec::new(),
        }
    }
}

/// Why an output file name cannot be made from the name format (§4.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputNameError {
    /// The format itself cannot be evaluated.
    Format,
    /// The name is empty once forbidden characters and trailing dots are removed.
    Empty,
    /// The name is a reserved Windows device name such as `CON`.
    Reserved,
}

impl OutputNameError {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Format => "出力ファイル名の書式を使えません",
            Self::Empty => "出力ファイル名が空になります",
            Self::Reserved => "出力ファイル名が Windows の予約名になります",
        }
    }
}

/// Replacement for characters Windows forbids in file names (MCP's default too).
pub const OUTPUT_NAME_REPLACEMENT: &str = "_";

/// Plain-Japanese reason a tool or rule could not be applied to one file (A11, U13).
#[must_use]
pub const fn mismatch_reason_ja(kind: MismatchKind) -> &'static str {
    match kind {
        MismatchKind::FileName => "ファイル名が書式に合いません",
        MismatchKind::Directory => "フォルダー名が書式に合いません",
        MismatchKind::MissingDirectory => "フォルダーの階層が書式より少なくなっています",
        MismatchKind::Encoding => "ファイル名に読み取れない文字があります",
        MismatchKind::NotANumber => "番号の部分が数字ではありません",
        MismatchKind::MissingLine => "曲名リストの行が足りません",
        MismatchKind::Line => "曲名リストの行が書式に合いません",
        MismatchKind::EmptyKey => "拡張タグの名前が空です",
        MismatchKind::Other => "この曲には使えません",
    }
}

/// Short Japanese name of a rule, as shown on its chip ("ルール: …", §4.6).
#[must_use]
pub const fn rule_label_ja(action: &TagAction) -> &'static str {
    match action {
        TagAction::FilenameToTag { .. } => "ファイル名 → タグ",
        TagAction::TagToTag { .. } => "タグ → タグ",
        TagAction::TextListToTags { .. } => "曲名リスト",
        TagAction::AutoNumber { .. } => "連番",
        TagAction::Replace { .. } => "置換",
        TagAction::CaseConvert { .. } => "大文字と小文字",
        TagAction::TrimWhitespace { .. } => "空白の整理",
        TagAction::WidthNormalize { .. } => "全角と半角",
        TagAction::SyncWavTags => "WAV タグの同期",
        TagAction::StripC2pa => "C2PA の除去",
        TagAction::StripId3v1 => "ID3v1 の除去",
    }
}

/// Renders one output file stem from `template` and the track's resolved tags,
/// sanitized exactly as the planner sanitizes it (pure; no disk I/O).
pub fn render_output_stem(
    template: &Template,
    meta: &TrackMetadata,
    input: &Path,
) -> Result<String, OutputNameError> {
    let rendered = template
        .render(&TemplateContext::new(meta, Some(input)))
        .map_err(|_| OutputNameError::Format)?;
    sanitize_filename_stem(&rendered, OUTPUT_NAME_REPLACEMENT, input)
        .map(|sanitized| sanitized.stem)
        .map_err(|_| {
            if rendered.trim_end_matches([' ', '.']).trim().is_empty() {
                OutputNameError::Empty
            } else {
                OutputNameError::Reserved
            }
        })
}

/// Identifies a standard metadata field for targeted revert operations (§4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataFieldKey {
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
    Pictures,
}

/// Scope of an inspector or inline edit in Convert mode (§4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditScope {
    /// No rows selected: edits the common batch layer ("すべての曲").
    Batch,
    /// One or more rows selected: edits each selected editable track's individual override.
    Tracks(Vec<EntryId>),
}

fn apply_field_opt<T: Clone>(base: Option<T>, patch: &FieldPatch<T>) -> Option<T> {
    match patch {
        FieldPatch::Keep => base,
        FieldPatch::Set(v) => Some(v.clone()),
        FieldPatch::Clear => None,
    }
}

/// Applies `incoming` onto a per-track `override_patch`, normalizing back to `Keep`
/// whenever the resulting value matches the underlying layer (`input` + `batch`) (A17).
fn merge_override_field<T: Clone + PartialEq>(
    override_field: &mut FieldPatch<T>,
    incoming: &FieldPatch<T>,
    input: Option<&T>,
    batch: &FieldPatch<T>,
) {
    if incoming.is_keep() {
        return;
    }
    let underneath = apply_field_opt(input.cloned(), batch);
    let desired = apply_field_opt(underneath.clone(), incoming);
    if desired == underneath {
        *override_field = FieldPatch::Keep;
    } else {
        *override_field = incoming.clone();
    }
}

/// Applies `incoming` onto `batch_field`, normalizing to `Keep` if every loaded
/// editable track already carries the exact same input value (A17).
fn merge_batch_field<T: Clone + PartialEq>(
    batch_field: &mut FieldPatch<T>,
    incoming: &FieldPatch<T>,
    editable_inputs: &[Option<&TrackMetadata>],
    getter: impl Fn(&TrackMetadata) -> Option<&T>,
) {
    if incoming.is_keep() {
        return;
    }
    if !editable_inputs.is_empty() && editable_inputs.iter().all(Option::is_some) {
        let all_match_input = editable_inputs.iter().all(|meta_opt| {
            let inp = meta_opt.and_then(&getter).cloned();
            let desired = apply_field_opt(inp.clone(), incoming);
            desired == inp
        });
        if all_match_input {
            *batch_field = FieldPatch::Keep;
            return;
        }
    }
    *batch_field = incoming.clone();
}

/// Merges `incoming` into `override_patch` with A17 normalization against `input` + `batch`.
pub(super) fn apply_override_edit(
    override_patch: &mut TagPatch,
    incoming: &TagPatch,
    input: Option<&TrackMetadata>,
    batch: &TagPatch,
) {
    macro_rules! field {
        ($name:ident) => {
            merge_override_field(
                &mut override_patch.$name,
                &incoming.$name,
                input.and_then(|m| m.$name.as_ref()),
                &batch.$name,
            );
        };
    }
    field!(title);
    field!(artist);
    field!(album);
    field!(album_artist);
    field!(track_number);
    field!(track_total);
    field!(disc_number);
    field!(disc_total);
    field!(date);
    field!(genre);
    field!(composer);
    field!(comment);
    field!(lyrics);
    field!(bpm);
    field!(initial_key);
    field!(copyright);
    field!(publisher);
    field!(isrc);
    field!(encoder);

    for (raw_key, fp) in &incoming.custom {
        if fp.is_keep() {
            continue;
        }
        let key = TrackMetadata::normalize_custom_key(raw_key);
        if key.is_empty() {
            continue;
        }
        let batch_fp = batch.custom.get(&key).unwrap_or(&FieldPatch::Keep);
        let inp = input.and_then(|m| m.custom.get(&key));
        let mut slot = override_patch
            .custom
            .get(&key)
            .cloned()
            .unwrap_or(FieldPatch::Keep);
        merge_override_field(&mut slot, fp, inp, batch_fp);
        if slot.is_keep() {
            override_patch.custom.remove(&key);
        } else {
            override_patch.custom.insert(key, slot);
        }
    }
    if !incoming.pictures.is_keep() {
        override_patch.pictures = incoming.pictures.clone();
    }
}

/// Merges `incoming` into `batch_patch` with A17 normalization when all loaded tracks already match.
pub(super) fn apply_batch_edit(
    batch_patch: &mut TagPatch,
    incoming: &TagPatch,
    editable_inputs: &[Option<&TrackMetadata>],
) {
    macro_rules! field {
        ($name:ident) => {
            merge_batch_field(
                &mut batch_patch.$name,
                &incoming.$name,
                editable_inputs,
                |m| m.$name.as_ref(),
            );
        };
    }
    field!(title);
    field!(artist);
    field!(album);
    field!(album_artist);
    field!(track_number);
    field!(track_total);
    field!(disc_number);
    field!(disc_total);
    field!(date);
    field!(genre);
    field!(composer);
    field!(comment);
    field!(lyrics);
    field!(bpm);
    field!(initial_key);
    field!(copyright);
    field!(publisher);
    field!(isrc);
    field!(encoder);

    for (raw_key, fp) in &incoming.custom {
        if fp.is_keep() {
            continue;
        }
        let key = TrackMetadata::normalize_custom_key(raw_key);
        if key.is_empty() {
            continue;
        }
        let mut slot = batch_patch
            .custom
            .get(&key)
            .cloned()
            .unwrap_or(FieldPatch::Keep);
        merge_batch_field(&mut slot, fp, editable_inputs, |m| m.custom.get(&key));
        if slot.is_keep() {
            batch_patch.custom.remove(&key);
        } else {
            batch_patch.custom.insert(key, slot);
        }
    }
    if !incoming.pictures.is_keep() {
        batch_patch.pictures = incoming.pictures.clone();
    }
}

/// Reverts a single field on `override_patch` back to the input WAV's value (even if `batch` sets it).
pub(super) fn revert_override_field(
    override_patch: &mut TagPatch,
    field: MetadataFieldKey,
    input: Option<&TrackMetadata>,
    batch: &TagPatch,
) {
    fn revert_one<T: Clone>(ov: &mut FieldPatch<T>, inp: Option<&T>, batch_fp: &FieldPatch<T>) {
        if batch_fp.is_keep() {
            *ov = FieldPatch::Keep;
        } else {
            *ov = match inp {
                Some(v) => FieldPatch::Set(v.clone()),
                None => FieldPatch::Clear,
            };
        }
    }

    match field {
        MetadataFieldKey::Title => revert_one(
            &mut override_patch.title,
            input.and_then(|m| m.title.as_ref()),
            &batch.title,
        ),
        MetadataFieldKey::Artist => revert_one(
            &mut override_patch.artist,
            input.and_then(|m| m.artist.as_ref()),
            &batch.artist,
        ),
        MetadataFieldKey::Album => revert_one(
            &mut override_patch.album,
            input.and_then(|m| m.album.as_ref()),
            &batch.album,
        ),
        MetadataFieldKey::AlbumArtist => revert_one(
            &mut override_patch.album_artist,
            input.and_then(|m| m.album_artist.as_ref()),
            &batch.album_artist,
        ),
        MetadataFieldKey::TrackNumber => revert_one(
            &mut override_patch.track_number,
            input.and_then(|m| m.track_number.as_ref()),
            &batch.track_number,
        ),
        MetadataFieldKey::TrackTotal => revert_one(
            &mut override_patch.track_total,
            input.and_then(|m| m.track_total.as_ref()),
            &batch.track_total,
        ),
        MetadataFieldKey::DiscNumber => revert_one(
            &mut override_patch.disc_number,
            input.and_then(|m| m.disc_number.as_ref()),
            &batch.disc_number,
        ),
        MetadataFieldKey::DiscTotal => revert_one(
            &mut override_patch.disc_total,
            input.and_then(|m| m.disc_total.as_ref()),
            &batch.disc_total,
        ),
        MetadataFieldKey::Date => revert_one(
            &mut override_patch.date,
            input.and_then(|m| m.date.as_ref()),
            &batch.date,
        ),
        MetadataFieldKey::Genre => revert_one(
            &mut override_patch.genre,
            input.and_then(|m| m.genre.as_ref()),
            &batch.genre,
        ),
        MetadataFieldKey::Composer => revert_one(
            &mut override_patch.composer,
            input.and_then(|m| m.composer.as_ref()),
            &batch.composer,
        ),
        MetadataFieldKey::Comment => revert_one(
            &mut override_patch.comment,
            input.and_then(|m| m.comment.as_ref()),
            &batch.comment,
        ),
        MetadataFieldKey::Lyrics => revert_one(
            &mut override_patch.lyrics,
            input.and_then(|m| m.lyrics.as_ref()),
            &batch.lyrics,
        ),
        MetadataFieldKey::Bpm => revert_one(
            &mut override_patch.bpm,
            input.and_then(|m| m.bpm.as_ref()),
            &batch.bpm,
        ),
        MetadataFieldKey::InitialKey => revert_one(
            &mut override_patch.initial_key,
            input.and_then(|m| m.initial_key.as_ref()),
            &batch.initial_key,
        ),
        MetadataFieldKey::Copyright => revert_one(
            &mut override_patch.copyright,
            input.and_then(|m| m.copyright.as_ref()),
            &batch.copyright,
        ),
        MetadataFieldKey::Publisher => revert_one(
            &mut override_patch.publisher,
            input.and_then(|m| m.publisher.as_ref()),
            &batch.publisher,
        ),
        MetadataFieldKey::Isrc => revert_one(
            &mut override_patch.isrc,
            input.and_then(|m| m.isrc.as_ref()),
            &batch.isrc,
        ),
        MetadataFieldKey::Encoder => revert_one(
            &mut override_patch.encoder,
            input.and_then(|m| m.encoder.as_ref()),
            &batch.encoder,
        ),
        MetadataFieldKey::Pictures => {
            override_patch.pictures = PicturePatch::Keep;
        }
    }
}

/// Resets a single field on `batch_patch` back to `Keep`.
pub(super) fn revert_batch_field(batch_patch: &mut TagPatch, field: MetadataFieldKey) {
    match field {
        MetadataFieldKey::Title => batch_patch.title = FieldPatch::Keep,
        MetadataFieldKey::Artist => batch_patch.artist = FieldPatch::Keep,
        MetadataFieldKey::Album => batch_patch.album = FieldPatch::Keep,
        MetadataFieldKey::AlbumArtist => batch_patch.album_artist = FieldPatch::Keep,
        MetadataFieldKey::TrackNumber => batch_patch.track_number = FieldPatch::Keep,
        MetadataFieldKey::TrackTotal => batch_patch.track_total = FieldPatch::Keep,
        MetadataFieldKey::DiscNumber => batch_patch.disc_number = FieldPatch::Keep,
        MetadataFieldKey::DiscTotal => batch_patch.disc_total = FieldPatch::Keep,
        MetadataFieldKey::Date => batch_patch.date = FieldPatch::Keep,
        MetadataFieldKey::Genre => batch_patch.genre = FieldPatch::Keep,
        MetadataFieldKey::Composer => batch_patch.composer = FieldPatch::Keep,
        MetadataFieldKey::Comment => batch_patch.comment = FieldPatch::Keep,
        MetadataFieldKey::Lyrics => batch_patch.lyrics = FieldPatch::Keep,
        MetadataFieldKey::Bpm => batch_patch.bpm = FieldPatch::Keep,
        MetadataFieldKey::InitialKey => batch_patch.initial_key = FieldPatch::Keep,
        MetadataFieldKey::Copyright => batch_patch.copyright = FieldPatch::Keep,
        MetadataFieldKey::Publisher => batch_patch.publisher = FieldPatch::Keep,
        MetadataFieldKey::Isrc => batch_patch.isrc = FieldPatch::Keep,
        MetadataFieldKey::Encoder => batch_patch.encoder = FieldPatch::Keep,
        MetadataFieldKey::Pictures => batch_patch.pictures = PicturePatch::Keep,
    }
}

/// Drops fields from a composed `TagPatch` that already equal the input WAV's metadata,
/// returning `None` when no real mutation remains so WAV stays on Stage 4 bypass (A14, A17).
#[must_use]
pub fn prune_noop_patch(mut patch: TagPatch, input: &TrackMetadata) -> Option<TagPatch> {
    fn prune_one<T: PartialEq>(fp: &mut FieldPatch<T>, inp: Option<&T>) {
        match fp {
            FieldPatch::Keep => {}
            FieldPatch::Set(v) if Some(&*v) == inp => *fp = FieldPatch::Keep,
            FieldPatch::Clear if inp.is_none() => *fp = FieldPatch::Keep,
            _ => {}
        }
    }

    prune_one(&mut patch.title, input.title.as_ref());
    prune_one(&mut patch.artist, input.artist.as_ref());
    prune_one(&mut patch.album, input.album.as_ref());
    prune_one(&mut patch.album_artist, input.album_artist.as_ref());
    prune_one(&mut patch.track_number, input.track_number.as_ref());
    prune_one(&mut patch.track_total, input.track_total.as_ref());
    prune_one(&mut patch.disc_number, input.disc_number.as_ref());
    prune_one(&mut patch.disc_total, input.disc_total.as_ref());
    prune_one(&mut patch.date, input.date.as_ref());
    prune_one(&mut patch.genre, input.genre.as_ref());
    prune_one(&mut patch.composer, input.composer.as_ref());
    prune_one(&mut patch.comment, input.comment.as_ref());
    prune_one(&mut patch.lyrics, input.lyrics.as_ref());
    prune_one(&mut patch.bpm, input.bpm.as_ref());
    prune_one(&mut patch.initial_key, input.initial_key.as_ref());
    prune_one(&mut patch.copyright, input.copyright.as_ref());
    prune_one(&mut patch.publisher, input.publisher.as_ref());
    prune_one(&mut patch.isrc, input.isrc.as_ref());
    prune_one(&mut patch.encoder, input.encoder.as_ref());

    patch.custom.retain(|k, fp| {
        let key = TrackMetadata::normalize_custom_key(k);
        let inp = input.custom.get(&key);
        prune_one(fp, inp);
        !fp.is_keep()
    });

    if matches!(patch.pictures, PicturePatch::ClearAll) && input.pictures.is_empty() {
        patch.pictures = PicturePatch::Keep;
    }

    (!patch.is_empty()).then_some(patch)
}
