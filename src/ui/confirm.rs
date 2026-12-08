//! Shared in-place Confirmation View for both Convert (`Phase::Ready`) and
//! Tag Edit (`MetadataPhase::PreviewingSave`) (`docs/ARCHITECTURE.md` §11 & §19).
//!
//! Replaces both the Stage 1 Ready preview sub-rows and the old floating Save Diff
//! modal overlay (U14) with one unified table component:
//! - Common destination folder header (or trailing 2-level parent dir per row when mixed)
//! - Common changes hoisted once above the table ("field + post-value identical across all tracks")
//! - 1 row = 1 track/file with pixel-aware middle ellipsis (G7, B8), per-track unique changes,
//!   and format-limitation / empty-title notices
//! - Expandable vertical before -> after diff per row (keyboard accessible, >= 32x32 target, A7)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};

use egui::accesskit::{Action as AccessAction, Role};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    pos2, vec2, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, Response, Sense,
    Shape, Stroke, Ui, UiBuilder, WidgetInfo,
};

use super::grid;
use super::metadata_inspector::{id3v2_policy_label, short_mime, wav_tag_policy_label};
use super::metadata_tools::field_name_jp;
use super::playback_bar::{row_play_button, RowPlayState};
use super::queue::{
    auto_pill, button, button_width, describe, icon_text_button_width, icon_text_toggle_button,
    paint_auto_pill, paint_chevron, paint_gear, paint_warning, plain_c2pa_location_ja, Tone,
    AUTO_PILL_SIZE,
};
use super::settings::checkbox;
use super::theme;
use super::Action;
use crate::format::format_bytes;
use crate::metadata::edit::{BatchEditPlan, FullBackupPolicy};
use crate::metadata::journal::default_backup_dir;
use crate::metadata::model::{
    FieldDiff, FileDiff, Id3v1Policy, Id3v2VersionPolicy, OggMetadataMode, PicturePatch,
    PictureSummary, TrackMetadata, WavTagPolicy,
};
use crate::pipeline::plan::windows_path_key;
use crate::pipeline::OutputFormatKind;
use crate::selection::filename_from_path;
use crate::session::metadata::{MetadataCommand, MetadataSession};
use crate::session::playback::{
    PlaybackCommand, PlaybackSession, PlaybackTrackKey, PlaybackTrackRequest,
};
use crate::session::{EntryId, InputMetadata, Plan, PlannedEntry, Session, TrackRow};

/// Which workspace is showing the shared confirmation view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfirmKind {
    Convert,
    Metadata,
}

/// A change shared identically across every track/file in a multi-item confirmation (§4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CommonChange {
    Field {
        field: String,
        label_jp: String,
        after: Option<String>,
    },
    Picture {
        summary: String,
    },
    C2pa {
        locations: Vec<String>,
    },
}

/// Frozen source info carried by a Convert confirmation row (`SC-11`) so previewing
/// from the confirmation table always uses `Plan.settings` (`locked_settings: true`).
#[derive(Debug, Clone)]
pub(super) struct ConfirmConvertPreview {
    pub source_id: EntryId,
    pub input_path: PathBuf,
    pub file_name: String,
}

/// One logical confirmation row (1 row = 1 track in Convert, 1 row = 1 file in Tag Edit).
#[derive(Debug, Clone)]
pub(super) struct ConfirmRow {
    pub id: String,
    pub index: usize,
    /// Present for Convert (`SC-11`) rows with a real input WAV path.
    pub convert_preview: Option<ConfirmConvertPreview>,
    /// Prefix + filename stem before the protected extension suffix.
    pub stem_display: String,
    /// Extension suffix kept intact during middle ellipsis (e.g. `.nomayeah.wav / .mp3`).
    pub suffix_display: String,
    /// Full destination path(s) shown in hover tooltips and expanded row detail.
    pub full_paths: Vec<PathBuf>,
    /// Optional filename rename (`before -> after`, Tag Edit only).
    pub rename: Option<(String, String)>,
    /// Complete field diff list for this track/file.
    pub all_field_changes: Vec<FieldDiff>,
    /// Field changes not hoisted to `common_changes` ("この曲だけの変更").
    pub unique_field_changes: Vec<FieldDiff>,
    pub pictures_changed: bool,
    pub picture_is_common: bool,
    pub pictures_before: Vec<PictureSummary>,
    pub pictures_after: Vec<PictureSummary>,
    pub c2pa_removals: Vec<String>,
    pub c2pa_is_common: bool,
    /// Localized Japanese notices (format limitations, empty title, read errors).
    pub notices: Vec<String>,
}

impl ConfirmRow {
    /// Complete unellipsized filename label (`stem_display + suffix_display`).
    pub(super) fn full_display_name(&self) -> String {
        format!("{}{}", self.stem_display, self.suffix_display)
    }

    /// Returns `true` when this row has at least one non-common user-authored edit.
    pub(super) fn has_unique_user_changes(&self) -> bool {
        self.rename.is_some()
            || !self.unique_field_changes.is_empty()
            || (self.pictures_changed && !self.picture_is_common)
    }

    /// Returns `true` when this row has non-common automatic C2PA removal.
    pub(super) fn has_unique_c2pa_removal(&self) -> bool {
        !self.c2pa_removals.is_empty() && !self.c2pa_is_common
    }

    /// Returns `true` when this row has at least one user-authored edit (common or unique).
    pub(super) fn has_user_changes(&self) -> bool {
        self.rename.is_some() || !self.all_field_changes.is_empty() || self.pictures_changed
    }

    /// Returns `true` when this row has at least one non-common change (user or automatic) to summarize inline.
    pub(super) fn has_unique_changes(&self) -> bool {
        self.has_unique_user_changes() || self.has_unique_c2pa_removal()
    }

    /// Returns `true` when this row has any metadata, artwork, rename, or C2PA mutation at all.
    pub(super) fn has_any_change(&self) -> bool {
        self.has_user_changes() || !self.c2pa_removals.is_empty()
    }
}

/// Pure confirmation view model shared by Convert (`Ready`) and Tag Edit (`PreviewingSave`).
#[derive(Debug, Clone)]
pub(super) struct ConfirmModel {
    pub kind: ConfirmKind,
    /// Common parent directory across all items (`None` when items span multiple folders).
    pub common_dir: Option<String>,
    /// Changes identical across every item (only populated when `rows.len() >= 2`).
    pub common_changes: Vec<CommonChange>,
    /// Whether the tag/change column is rendered (false for unedited Convert confirmations; A22).
    pub show_tag_changes: bool,
    pub rows: Vec<ConfirmRow>,
}

impl ConfirmModel {
    fn plan_signature(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.kind as u8).hash(&mut h);
        self.common_dir.hash(&mut h);
        self.show_tag_changes.hash(&mut h);
        self.rows.len().hash(&mut h);
        for row in &self.rows {
            row.id.hash(&mut h);
        }
        h.finish()
    }
}

/// Ephemeral UI expand/collapse state for confirmation rows (never stored in domain reducers).
#[derive(Default)]
pub(super) struct ConfirmViewState {
    expanded: HashSet<String>,
    last_signature: Option<u64>,
    /// The model built from the plan and the session revision it was built at, so
    /// 1000 rows are not rebuilt every frame (B9).
    model: Option<(ConfirmKind, u64, ConfirmModel)>,
    /// Measured row heights by row index, for the rows laid out only in view.
    row_heights: HashMap<usize, f32>,
    heights_width: u32,
    /// How far down the rows start, measured last frame: the summary above them grows
    /// with its bands (C2PA, the save options), so a short window may leave them no room.
    rows_top: f32,
}

impl ConfirmViewState {
    fn sync_for_model(&mut self, model: &ConfirmModel) {
        let sig = model.plan_signature();
        if self.last_signature != Some(sig) {
            self.expanded.clear();
            self.row_heights.clear();
            // Auto-expand single-item confirmations so full vertical diff & C2PA are immediately visible.
            if model.rows.len() == 1 {
                self.expanded.insert(model.rows[0].id.clone());
            }
            self.last_signature = Some(sig);
        }
    }

    /// The model kept from an earlier frame, when nothing has changed since.
    fn take_model(&mut self, kind: ConfirmKind, revision: u64) -> Option<ConfirmModel> {
        self.model
            .take()
            .filter(|(cached_kind, cached_revision, _)| {
                *cached_kind == kind && *cached_revision == revision
            })
            .map(|(_, _, model)| model)
    }

    fn keep_model(&mut self, kind: ConfirmKind, revision: u64, model: ConfirmModel) {
        self.model = Some((kind, revision, model));
    }

    pub(super) fn is_expanded(&self, id: &str) -> bool {
        self.expanded.contains(id)
    }

    fn toggle(&mut self, id: &str) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.to_owned());
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Model Builders (Convert & Tag Edit)
// ---------------------------------------------------------------------------

/// Builds the §4.7 confirmation model for Convert (`Phase::Ready`).
pub(super) fn build_convert_confirm_model(
    session: &Session,
    rows: &[TrackRow<'_>],
    plan: &Plan,
) -> ConfirmModel {
    let entries_by_id: HashMap<EntryId, &PlannedEntry> =
        plan.entries.iter().map(|e| (e.id, e)).collect();

    // Collect planned rows in track-sheet order.
    struct TrackBundle<'a> {
        row: &'a TrackRow<'a>,
        entries: Vec<&'a PlannedEntry>,
    }
    let mut bundles = Vec::new();
    for row in rows {
        let entries: Vec<&PlannedEntry> = row
            .formats
            .iter()
            .filter_map(|slot| slot.entry_id.and_then(|id| entries_by_id.get(&id).copied()))
            .collect();
        if !entries.is_empty() {
            bundles.push(TrackBundle { row, entries });
        }
    }

    let all_output_paths: Vec<&Path> = bundles
        .iter()
        .flat_map(|b| b.entries.iter().map(|e| e.output.as_path()))
        .collect();
    let common_dir = detect_common_directory(&all_output_paths);
    let single_dir = common_dir.is_some();

    let ogg_mode = plan.settings.metadata_options.ogg_metadata_mode;
    let wav_policy = plan.settings.metadata_options.wav_tag_policy;
    let has_user_tag_edits = !session.batch_metadata_patch.is_empty()
        || !session.metadata_overrides.is_empty()
        || !session.rules().is_empty()
        || plan.entries.iter().any(|e| e.metadata_patch.is_some());

    let mut confirm_rows = Vec::with_capacity(bundles.len());
    for (idx, bundle) in bundles.into_iter().enumerate() {
        let outputs: Vec<PathBuf> = bundle.entries.iter().map(|e| e.output.clone()).collect();
        let (stem_display, suffix_display) = split_multi_output_display(&outputs, single_dir);

        // Distinguish tag-writing formats from OGG tag-less formats so OGG=None does not
        // masquerade as deleting the track's tags (§4.7).
        let tag_writing_entries: Vec<&PlannedEntry> = bundle
            .entries
            .iter()
            .copied()
            .filter(|e| !(e.format == OutputFormatKind::Ogg && ogg_mode == OggMetadataMode::None))
            .collect();

        let mut all_field_changes: Vec<FieldDiff> = Vec::new();
        let mut seen_fields: HashSet<String> = HashSet::new();
        let mut pictures_changed = false;
        let mut pictures_before: Vec<PictureSummary> = Vec::new();
        let mut pictures_after: Vec<PictureSummary> = Vec::new();
        let mut c2pa_removals: Vec<String> = Vec::new();
        let mut notices: Vec<String> = Vec::new();
        let mut format_notices: Vec<String> = Vec::new();
        let mut resolved_title: Option<Option<String>> = None;

        for entry in &bundle.entries {
            if let Some(meta) = &entry.planned_metadata {
                for loc in &meta.diff.c2pa_removals {
                    push_unique(&mut c2pa_removals, loc.clone());
                }
                for warn in &meta.warnings {
                    push_unique(&mut format_notices, localize_warning_jp(warn));
                }
                for warn in &meta.diff.warnings {
                    push_unique(&mut format_notices, localize_warning_jp(warn));
                }
            }
        }

        if let InputMetadata::Failed(_) = &bundle.row.primary.input_metadata {
            push_unique(
                &mut notices,
                "入力タグを読めませんでした（変換はそのまま行えます）".to_owned(),
            );
        }

        if !tag_writing_entries.is_empty() {
            let mut any_planned_meta = false;
            for entry in &tag_writing_entries {
                if let Some(meta) = &entry.planned_metadata {
                    any_planned_meta = true;
                    if resolved_title.is_none() {
                        resolved_title = Some(meta.resolved_metadata.title.clone());
                    }
                    for ch in &meta.diff.field_changes {
                        if seen_fields.insert(ch.field.clone()) {
                            all_field_changes.push(ch.clone());
                        }
                    }
                    let writes_pictures = match entry.format {
                        OutputFormatKind::Ogg => ogg_mode == OggMetadataMode::Full,
                        OutputFormatKind::Wav => wav_policy != WavTagPolicy::ListInfoOnly,
                        OutputFormatKind::Mp3 | OutputFormatKind::Flac => true,
                    };
                    if writes_pictures && meta.diff.pictures_changed && !pictures_changed {
                        pictures_changed = true;
                        pictures_before = meta.diff.pictures_before.clone();
                        pictures_after = meta.diff.pictures_after.clone();
                    }
                }
            }

            // Pure fallback for synthetic unit tests that pass empty `PlannedBatch.metadata`.
            if !any_planned_meta {
                let fallback = synthesize_fallback_diff(session, bundle.row, plan);
                resolved_title = Some(fallback.0);
                all_field_changes = fallback.1.field_changes;
                pictures_changed = fallback.1.pictures_changed;
                pictures_before = fallback.1.pictures_before;
                pictures_after = fallback.1.pictures_after;
                for loc in fallback.1.c2pa_removals {
                    push_unique(&mut c2pa_removals, loc);
                }
            }

            // Gate A22 (v2 §2.7, §8.2): only warn about empty titles when the user actively
            // edited tags in this conversion session; never warn on plain untagged WAV conversion.
            let read_failed = matches!(bundle.row.primary.input_metadata, InputMetadata::Failed(_));
            if has_user_tag_edits && !read_failed && matches!(resolved_title, Some(None)) {
                push_unique(&mut notices, "タイトルが空です".to_owned());
            }
        } else if bundle
            .entries
            .iter()
            .all(|e| e.format == OutputFormatKind::Ogg && ogg_mode == OggMetadataMode::None)
        {
            push_unique(
                &mut format_notices,
                "OGG はタグなし設定のためタグを書き込みません".to_owned(),
            );
        }

        for warn in format_notices {
            push_unique(&mut notices, warn);
        }

        let convert_preview =
            bundle
                .row
                .primary
                .source
                .path
                .as_ref()
                .map(|p| ConfirmConvertPreview {
                    source_id: bundle.row.id,
                    input_path: p.clone(),
                    file_name: bundle.row.primary.source.name.clone(),
                });

        confirm_rows.push(ConfirmRow {
            id: format!("convert-{}", bundle.row.id.0),
            index: idx + 1,
            convert_preview,
            stem_display,
            suffix_display,
            full_paths: outputs,
            rename: None,
            unique_field_changes: all_field_changes.clone(),
            all_field_changes,
            pictures_changed,
            picture_is_common: false,
            pictures_before,
            pictures_after,
            c2pa_removals,
            c2pa_is_common: false,
            notices,
        });
    }

    let common_changes = extract_common_changes(&mut confirm_rows);
    let show_tag_changes =
        has_user_tag_edits || confirm_rows.iter().any(ConfirmRow::has_unique_changes);

    ConfirmModel {
        kind: ConfirmKind::Convert,
        common_dir,
        common_changes,
        show_tag_changes,
        rows: confirm_rows,
    }
}

/// Pure in-memory fallback when `PlannedEntry.planned_metadata` was omitted by a synthetic test.
fn synthesize_fallback_diff(
    session: &Session,
    row: &TrackRow<'_>,
    plan: &Plan,
) -> (Option<String>, FileDiff) {
    let resolved = session.resolve_track(row, &plan.settings);
    let before = row
        .primary
        .input_metadata
        .metadata()
        .cloned()
        .unwrap_or_default();
    let after = TrackMetadata {
        title: resolved.title.value.clone(),
        artist: resolved.artist.value.clone(),
        album: resolved.album.value.clone(),
        album_artist: resolved.album_artist.value.clone(),
        track_number: resolved.track_number.value,
        track_total: resolved.track_total.value,
        disc_number: resolved.disc_number.value,
        disc_total: resolved.disc_total.value,
        date: resolved.date.value.clone(),
        genre: resolved.genre.value.clone(),
        composer: resolved.composer.value.clone(),
        comment: resolved.comment.value.clone(),
        lyrics: resolved.lyrics.value.clone(),
        bpm: resolved.bpm.value,
        initial_key: resolved.initial_key.value.clone(),
        copyright: resolved.copyright.value.clone(),
        publisher: resolved.publisher.value.clone(),
        isrc: resolved.isrc.value.clone(),
        encoder: resolved.encoder.value.clone(),
        custom: resolved
            .custom
            .iter()
            .filter_map(|(k, rf)| rf.value.as_ref().map(|v| (k.clone(), v.clone())))
            .collect(),
        pictures: before.pictures.clone(),
    };
    let c2pa_removals = if !plan.settings.keep_c2pa {
        row.primary
            .input_metadata
            .snapshot()
            .map(|s| s.diagnostics.c2pa_locations.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut diff = FileDiff::compute(
        row.primary.source.path.clone().unwrap_or_default(),
        &before,
        &after,
        c2pa_removals,
        Vec::new(),
    );
    if !matches!(resolved.artwork.patch, PicturePatch::Keep) {
        diff.pictures_changed = true;
    }
    (after.title, diff)
}

/// Builds the §4.7 confirmation model for Tag Edit (`MetadataPhase::PreviewingSave`).
pub(super) fn build_metadata_confirm_model(plan: &BatchEditPlan) -> ConfirmModel {
    let changed_items: Vec<_> = plan.items.iter().filter(|i| i.has_changes()).collect();
    let all_paths: Vec<&Path> = changed_items.iter().map(|i| i.path.as_path()).collect();
    let common_dir = detect_common_directory(&all_paths);
    let single_dir = common_dir.is_some();

    let mut confirm_rows = Vec::with_capacity(changed_items.len());
    for (idx, item) in changed_items.into_iter().enumerate() {
        let target_path = item.rename_to.as_ref().unwrap_or(&item.path);
        let (stem_display, suffix_display) = split_single_path_display(target_path, single_dir);
        let rename = item
            .rename_to
            .as_ref()
            .map(|dest| (filename_from_path(&item.path), filename_from_path(dest)));

        let mut notices = Vec::new();
        for w in item.warnings.iter().chain(&item.diff.warnings) {
            push_unique(&mut notices, localize_warning_jp(w));
        }
        if item.after_metadata.title.is_none() {
            push_unique(&mut notices, "タイトルが空です".to_owned());
        }

        let mut full_paths = vec![item.path.clone()];
        if let Some(dest) = &item.rename_to {
            full_paths.push(dest.clone());
        }

        confirm_rows.push(ConfirmRow {
            id: format!("meta-{}", item.path.display()),
            index: idx + 1,
            convert_preview: None,
            stem_display,
            suffix_display,
            full_paths,
            rename,
            unique_field_changes: item.diff.field_changes.clone(),
            all_field_changes: item.diff.field_changes.clone(),
            pictures_changed: item.diff.pictures_changed,
            picture_is_common: false,
            pictures_before: item.diff.pictures_before.clone(),
            pictures_after: item.diff.pictures_after.clone(),
            c2pa_removals: item.diff.c2pa_removals.clone(),
            c2pa_is_common: false,
            notices,
        });
    }

    let common_changes = extract_common_changes(&mut confirm_rows);

    ConfirmModel {
        kind: ConfirmKind::Metadata,
        common_dir,
        common_changes,
        show_tag_changes: true,
        rows: confirm_rows,
    }
}

/// Promotes changes whose field and resulting post-edit value are identical across
/// every row (when there are 2+ rows) into `CommonChange` items (§4.7).
pub(super) fn extract_common_changes(rows: &mut [ConfirmRow]) -> Vec<CommonChange> {
    if rows.len() < 2 {
        return Vec::new();
    }

    let mut common = Vec::new();

    // 1. Field changes: same `field` and same `after` across every row.
    let mut common_field_keys: BTreeSet<String> = BTreeSet::new();
    for cand in &rows[0].all_field_changes {
        let matches_all = rows[1..].iter().all(|row| {
            row.all_field_changes
                .iter()
                .any(|c| c.field == cand.field && c.after == cand.after)
        });
        if matches_all && common_field_keys.insert(cand.field.clone()) {
            common.push(CommonChange::Field {
                field: cand.field.clone(),
                label_jp: field_name_jp(&cand.field),
                after: cand.after.clone(),
            });
        }
    }
    if !common_field_keys.is_empty() {
        for row in rows.iter_mut() {
            row.unique_field_changes = row
                .all_field_changes
                .iter()
                .filter(|c| !common_field_keys.contains(&c.field))
                .cloned()
                .collect();
        }
    }

    // 2. Picture changes: every row changed pictures to the same resulting picture set.
    let first_pic_sig = picture_set_signature(&rows[0].pictures_after);
    if rows[0].pictures_changed
        && rows[1..].iter().all(|r| {
            r.pictures_changed && picture_set_signature(&r.pictures_after) == first_pic_sig
        })
    {
        let summary = format_common_picture_summary(&rows[0].pictures_after);
        common.push(CommonChange::Picture { summary });
        for row in rows.iter_mut() {
            row.picture_is_common = true;
        }
    }

    // 3. C2PA removal across every row.
    if rows.iter().all(|r| !r.c2pa_removals.is_empty()) {
        let mut locations = Vec::new();
        for row in rows.iter() {
            for loc in &row.c2pa_removals {
                push_unique(&mut locations, loc.clone());
            }
        }
        common.push(CommonChange::C2pa { locations });
        for row in rows.iter_mut() {
            row.c2pa_is_common = true;
        }
    }

    common
}

#[derive(PartialEq, Eq)]
struct PictureSignature {
    mime_type: String,
    width: Option<u32>,
    height: Option<u32>,
    byte_len: usize,
    sha256: String,
}

fn picture_set_signature(pics: &[PictureSummary]) -> Vec<PictureSignature> {
    pics.iter()
        .map(|p| PictureSignature {
            mime_type: p.mime_type.clone(),
            width: p.width,
            height: p.height,
            byte_len: p.byte_len,
            sha256: p.sha256.clone(),
        })
        .collect()
}

fn format_common_picture_summary(pics: &[PictureSummary]) -> String {
    if pics.is_empty() {
        return "ジャケットを削除".to_owned();
    }
    if pics.len() == 1 {
        let p = &pics[0];
        let dims = match (p.width, p.height) {
            (Some(w), Some(h)) => format!("{w}×{h} "),
            _ => String::new(),
        };
        return format!("ジャケットを差し替え（{dims}{}）", short_mime(&p.mime_type));
    }
    format!("ジャケットを変更（{} 枚）", pics.len())
}

/// Returns `Some(dir_string)` if every path shares the same parent directory (case-insensitive on Windows).
pub(super) fn detect_common_directory(paths: &[&Path]) -> Option<String> {
    let first_parent = paths.first()?.parent()?;
    let first_key = windows_path_key(first_parent);
    if first_key.is_empty() {
        return None;
    }
    for path in &paths[1..] {
        let parent = path.parent()?;
        if windows_path_key(parent) != first_key {
            return None;
        }
    }
    let mut rendered = first_parent.display().to_string();
    if !rendered.ends_with('\\') && !rendered.ends_with('/') {
        rendered.push(std::path::MAIN_SEPARATOR);
    }
    Some(rendered)
}

/// Returns the trailing 2 normal directory segments of `path`'s parent (e.g. `Music\WinterEP\` on Windows).
pub(super) fn trailing_two_dirs(path: &Path) -> String {
    let Some(parent) = path.parent() else {
        return String::new();
    };
    let parts: Vec<String> = parent
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return String::new();
    }
    let start = parts.len().saturating_sub(2);
    let sep = std::path::MAIN_SEPARATOR_STR;
    format!("{}{sep}", parts[start..].join(sep))
}

/// Splits a single file path into `(dir_prefix + stem, protected_suffix)`.
fn split_single_path_display(path: &Path, single_dir: bool) -> (String, String) {
    let dir_prefix = if single_dir {
        String::new()
    } else {
        trailing_two_dirs(path)
    };
    let fname = filename_from_path(path);
    let (stem, suffix) = split_filename_protected_suffix(&fname);
    (format!("{dir_prefix}{stem}"), suffix)
}

/// Formats one track's 1..N output paths into `(stem_display, suffix_display)` per §4.7:
/// `01_opening.nomayeah.wav / .mp3` when stems match, or `a.wav / b.mp3` when collision-renamed.
pub(super) fn split_multi_output_display(
    outputs: &[PathBuf],
    single_dir: bool,
) -> (String, String) {
    if outputs.is_empty() {
        return (String::new(), String::new());
    }
    if outputs.len() == 1 {
        return split_single_path_display(&outputs[0], single_dir);
    }

    let dir_prefix = if single_dir {
        String::new()
    } else {
        trailing_two_dirs(&outputs[0])
    };
    let names: Vec<String> = outputs.iter().map(|p| filename_from_path(p)).collect();
    let split: Vec<(&str, &str)> = names
        .iter()
        .map(|n| match n.rsplit_once('.') {
            Some((s, ext)) => (s, ext),
            None => (n.as_str(), ""),
        })
        .collect();

    let first_stem = split[0].0;
    let same_stem = split.iter().all(|(s, _)| *s == first_stem);
    if same_stem && !first_stem.is_empty() {
        let ext_chain: Vec<String> = split
            .iter()
            .filter(|(_, ext)| !ext.is_empty())
            .map(|(_, ext)| format!(".{ext}"))
            .collect();
        let exts_joined = ext_chain.join(" / ");
        if let Some(base) = first_stem.strip_suffix(".nomayeah") {
            return (
                format!("{dir_prefix}{base}"),
                format!(".nomayeah{exts_joined}"),
            );
        }
        return (format!("{dir_prefix}{first_stem}"), exts_joined);
    }

    // Distinct stems (e.g. no-clobber `(2)` on one format)
    let joined = names.join(" / ");
    let (stem, suffix) = split_filename_protected_suffix(&joined);
    (format!("{dir_prefix}{stem}"), suffix)
}

fn split_filename_protected_suffix(filename: &str) -> (&str, String) {
    if let Some((before_ext, ext)) = filename.rsplit_once('.') {
        if let Some(base) = before_ext.strip_suffix(".nomayeah") {
            return (base, format!(".nomayeah.{ext}"));
        }
        return (before_ext, format!(".{ext}"));
    }
    (filename, String::new())
}

/// Translates known internal English warnings from codecs/pipeline into clear Japanese (§4.10, U13).
pub(super) fn localize_warning_jp(raw: &str) -> String {
    if raw.contains("RIFF LIST/INFO does not support embedded artwork") {
        return "WAV (LIST/INFO) はジャケットを書き込めません".to_owned();
    }
    if let Some(rest) = raw.strip_prefix("RIFF LIST/INFO unsupported fields: ") {
        let fields: Vec<String> = rest
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(field_name_jp)
            .collect();
        if !fields.is_empty() {
            return format!(
                "WAV (LIST/INFO) に入らない項目があります（{}）",
                fields.join("、")
            );
        }
    }
    if raw.contains("ID3v2.2 tag detected") {
        return "ID3v2.2 タグを検出しました。書き込み時に ID3v2.4 / v2.3 へ変換されます".to_owned();
    }
    if let Some(target) = raw.strip_prefix("Upgraded ID3v2.2 tag to ") {
        return format!("ID3v2.2 タグを {target} に変換しました");
    }
    if raw.contains("METADATA_BLOCK_PICTURE inside FLAC") {
        return "FLAC のジャケットが標準と違う形で入っています。書き込むと標準の形に直します"
            .to_owned();
    }
    if raw.contains("leading ID3v2 tag detected in FLAC") {
        return "FLAC の先頭に標準外の ID3 タグがあります".to_owned();
    }
    if raw.contains("malformed RIFF id3 chunk") {
        return "壊れていた WAV の ID3 タグを作り直しました".to_owned();
    }
    if let Some(rest) = raw.strip_prefix("Skipped custom Vorbis comment key `") {
        let key = rest.split('`').next().unwrap_or_default();
        return format!("使えない文字を含む拡張タグ（{key}）は書き込みません");
    }
    if raw.starts_with("text_list_to_tags:") {
        return "曲名リストの行が曲より多いため、余った行は使いません".to_owned();
    }
    if raw.contains(" skipped: ") {
        return "ツールを適用できなかった項目があります".to_owned();
    }
    // A warning added later must not reach the screen in English (U13).
    if raw.is_ascii() && raw.chars().any(|c| c.is_ascii_alphabetic()) {
        return "タグの書き込みについて注意があります".to_owned();
    }
    raw.to_owned()
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !item.is_empty() && !list.contains(&item) {
        list.push(item);
    }
}

// ---------------------------------------------------------------------------
// Shared UI Renderer (§4.7, C1, C8, B8, A7, A10)
// ---------------------------------------------------------------------------

/// Renders the Convert workspace in-place Confirmation View (`Phase::Ready`).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_convert_confirm_view(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    plan: &Plan,
    playback: &PlaybackSession,
    advanced_open: &mut bool,
    state: &mut ConfirmViewState,
    actions: &mut Vec<Action>,
) {
    let revision = session.revision();
    let model = state
        .take_model(ConfirmKind::Convert, revision)
        .unwrap_or_else(|| build_convert_confirm_model(session, rows, plan));
    state.sync_for_model(&model);
    render_confirm_surface(
        ui,
        &model,
        state,
        ConfirmHeader::Convert {
            settings: &plan.settings,
            playback,
            advanced_open,
            actions,
        },
    );
    state.keep_model(ConfirmKind::Convert, revision, model);
}

/// Renders the Tag Edit workspace in-place Confirmation View (`MetadataPhase::PreviewingSave`).
pub(super) fn show_metadata_confirm_view(
    ui: &mut Ui,
    session: &MetadataSession,
    plan: &BatchEditPlan,
    save_options_open: &mut bool,
    state: &mut ConfirmViewState,
    actions: &mut Vec<Action>,
) {
    let revision = session.revision();
    let model = state
        .take_model(ConfirmKind::Metadata, revision)
        .unwrap_or_else(|| build_metadata_confirm_model(plan));
    state.sync_for_model(&model);
    render_confirm_surface(
        ui,
        &model,
        state,
        ConfirmHeader::Metadata(MetadataConfirmHeader {
            session,
            plan,
            save_options_open,
            actions,
        }),
    );
    state.keep_model(ConfirmKind::Metadata, revision, model);
}

enum ConfirmHeader<'a> {
    Convert {
        settings: &'a crate::session::Settings,
        playback: &'a PlaybackSession,
        advanced_open: &'a mut bool,
        actions: &'a mut Vec<Action>,
    },
    Metadata(MetadataConfirmHeader<'a>),
}

struct MetadataConfirmHeader<'a> {
    session: &'a MetadataSession,
    plan: &'a BatchEditPlan,
    save_options_open: &'a mut bool,
    actions: &'a mut Vec<Action>,
}

fn render_confirm_surface(
    ui: &mut Ui,
    model: &ConfirmModel,
    state: &mut ConfirmViewState,
    header: ConfirmHeader<'_>,
) {
    // Named as a dialog for assistive tech (§6.4). It replaces the table in place, and
    // its 戻って直す and start buttons are in the execution bar, so Tab is not held here.
    let name = match model.kind {
        ConfirmKind::Convert => "出力先の確認",
        ConfirmKind::Metadata => "変更を確認して上書き保存",
    };
    let dialog = UiBuilder::new()
        .accessibility_role(Role::Dialog)
        .accessibility_label(name);
    ui.scope_builder(dialog, |ui| {
        render_confirm_surface_content(ui, model, state, header);
    });
}

/// Below this height the summary, the header and a few rows do not fit, so the whole
/// confirmation scrolls as one (720 × 560 at 150%; B1).
const CONFIRM_MIN_HEIGHT: f32 = 240.0;

/// The room the rows need under the summary, two rows; with less the whole confirmation
/// scrolls as one, or the rows' list would sit under the execution bar (B1).
const CONFIRM_MIN_ROWS_HEIGHT: f32 = 2.0 * theme::TABLE_ROW_HEIGHT;

fn render_confirm_surface_content(
    ui: &mut Ui,
    model: &ConfirmModel,
    state: &mut ConfirmViewState,
    header: ConfirmHeader<'_>,
) {
    let total_h = ui.available_height();
    let options_expanded = matches!(
        &header,
        ConfirmHeader::Metadata(m) if *m.save_options_open
    );
    // On ultra-short viewports (e.g. 720x560 @ 150% zoom) with save options expanded,
    // scroll the whole confirmation area inside `total_h` so the pinned bottom bar stays visible (B1, B8).
    if (total_h < 390.0 && options_expanded)
        || total_h < CONFIRM_MIN_HEIGHT
        || total_h - state.rows_top < CONFIRM_MIN_ROWS_HEIGHT
    {
        let whole_h = theme::round_down_grid(total_h);
        let area = egui::ScrollArea::vertical()
            .id_salt(("confirm-whole-scroll", model.kind as u8))
            .min_scrolled_height(whole_h.clamp(0.0, 64.0))
            .max_height(whole_h.max(40.0))
            .auto_shrink([false, false]);
        theme::show_following_focus(area, ui, |ui| {
            render_confirm_surface_inner(ui, model, state, header, None);
        });
    } else {
        let bottom_limit = ui.max_rect().bottom();
        render_confirm_surface_inner(ui, model, state, header, Some(bottom_limit));
    }
}

fn render_confirm_surface_inner(
    ui: &mut Ui,
    model: &ConfirmModel,
    state: &mut ConfirmViewState,
    mut header: ConfirmHeader<'_>,
    bottom_limit: Option<f32>,
) {
    let p = theme::palette(ui.ctx());
    let top = ui.max_rect().top();
    ui.spacing_mut().item_spacing.y = 0.0;

    // 1. Top summary band (destination folder + common changes + Tag Edit save options; flat bg.surface, C1)
    let compact_convert_summary =
        matches!(model.kind, ConfirmKind::Convert) && ui.ctx().content_rect().height() <= 400.0;
    let summary_v_margin = if compact_convert_summary {
        theme::SPACE_1 as i8
    } else {
        theme::SPACE_3 as i8
    };
    let summary_rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin::symmetric(theme::SPACE_4 as i8, summary_v_margin))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = if compact_convert_summary {
                theme::SPACE_1
            } else {
                theme::SPACE_2
            };

            // Heading & read-only settings summary card for Convert optional preview (`SC-11`, v2 §2.5, AC9)
            // or overwrite warning heading for Tag Edit save confirmation (`SM-12`, §4.1, §4.7).
            match &mut header {
                ConfirmHeader::Convert {
                    settings,
                    advanced_open,
                    actions,
                    ..
                } => {
                    render_convert_confirm_settings_summary(
                        ui,
                        settings,
                        compact_convert_summary,
                        advanced_open,
                        actions,
                    );
                    render_destination_line(
                        ui,
                        model,
                        Some((settings.output_dir.is_some(), actions)),
                    );
                }
                ConfirmHeader::Metadata(_) => {
                    const OVERWRITE_NOTE: &str = "選んだファイルを直接書き換えます（一時ファイル置換と上書き保存の履歴で保護）";
                    let avail_w = ui.available_width();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_3;
                        ui.label(theme::text_heading("変更を確認して上書き保存", p.text_primary));
                        ui.label(theme::text_body_fitted(
                            ui,
                            OVERWRITE_NOTE,
                            avail_w,
                            p.warning_text,
                        ));
                    });
                    render_destination_line(ui, model, None);
                }
            }

            // Common changes line (only when 2+ items share at least one change; §4.7)
            if !model.common_changes.is_empty() {
                render_common_changes_line(ui, model);
            }

            // Tag Edit specific C2PA disclosure + live save options (§4.7, §8 #5)
            if let ConfirmHeader::Metadata(meta) = &mut header {
                render_metadata_save_options(
                    ui,
                    meta.session,
                    meta.plan,
                    meta.save_options_open,
                    meta.actions,
                );
            }
        })
        .response
        .rect;
    theme::hline_hair(
        ui,
        summary_rect.x_range(),
        summary_rect.bottom(),
        p.line_hair,
    );

    let mut confirm_playback = match header {
        ConfirmHeader::Convert {
            settings,
            playback,
            actions,
            ..
        } => Some(ConfirmPlaybackCtx {
            plan_settings: settings,
            playback,
            actions,
        }),
        ConfirmHeader::Metadata(_) => None,
    };

    // 2. Column widths (responsive across 720, 1120, 1920 px and 150% zoom; B1, B8, A22)
    let table_w = ui.available_width();
    let toggle_w = 56.0; // `[› 詳細]` / `[⌄ 詳細]` disclosure button with visible label (v3 §5.2, M4)
    let num_w = 36.0;
    let play_w = if confirm_playback.is_some() {
        theme::CONTROL_HEIGHT
    } else {
        0.0
    };
    let h_pad = theme::SPACE_4 * 2.0; // 32
    let gap = if table_w < 560.0 {
        theme::SPACE_1
    } else {
        theme::SPACE_2
    };
    let show_changes = model.show_tag_changes;
    let extra_play_gap = if play_w > 0.0 { 1.0 } else { 0.0 };
    let gap_count = if show_changes { 4.0 } else { 3.0 } + extra_play_gap;
    let fixed_w = toggle_w + num_w + play_w + h_pad + gap * gap_count;
    let flex = (table_w - fixed_w).max(160.0);
    let cols = if show_changes {
        let (name_ratio, changes_ratio, notice_ratio) = if table_w < 560.0 {
            (0.46, 0.32, 0.22)
        } else {
            (0.40, 0.36, 0.24)
        };
        ConfirmColumns {
            toggle_w,
            num_w,
            play_w,
            name_w: flex * name_ratio,
            changes_w: flex * changes_ratio,
            notice_w: flex * notice_ratio,
            show_changes: true,
            gap,
        }
    } else {
        ConfirmColumns {
            toggle_w,
            num_w,
            play_w,
            name_w: flex * 0.68,
            changes_w: 0.0,
            notice_w: flex * 0.32,
            show_changes: false,
            gap,
        }
    };

    // 3. Table header (32 px tall, bg.base + bottom hairline)
    let name_header = match model.kind {
        ConfirmKind::Convert => "出力ファイル名",
        ConfirmKind::Metadata => "ファイル名",
    };
    let changes_header = if model.common_changes.is_empty() {
        "変更内容"
    } else {
        match model.kind {
            ConfirmKind::Convert => "この曲だけの変更",
            ConfirmKind::Metadata => "このファイルだけの変更",
        }
    };

    let header_rect = Frame::new()
        .fill(p.bg_base)
        .inner_margin(Margin::symmetric(theme::SPACE_4 as i8, 0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(theme::TABLE_HEADER_HEIGHT);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = cols.gap;
                confirm_header_cell(ui, "", cols.toggle_w, Align2::CENTER_CENTER);
                confirm_header_cell(ui, "#", cols.num_w, Align2::RIGHT_CENTER);
                if cols.play_w > 0.0 {
                    confirm_header_cell(ui, "", cols.play_w, Align2::CENTER_CENTER);
                }
                confirm_header_cell(ui, name_header, cols.name_w, Align2::LEFT_CENTER);
                if cols.show_changes {
                    confirm_header_cell(ui, changes_header, cols.changes_w, Align2::LEFT_CENTER);
                }
                confirm_header_cell(ui, "注意", cols.notice_w, Align2::LEFT_CENTER);
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, header_rect.x_range(), header_rect.bottom(), p.line_hair);

    // 4. Scrollable confirmation rows (1 row = 1 track/file, expandable vertical diff)
    let list_label = match model.kind {
        ConfirmKind::Convert => "変換確認一覧",
        ConfirmKind::Metadata => "上書き保存前差分一覧",
    };
    let list_builder = UiBuilder::new()
        .accessibility_role(Role::List)
        .accessibility_label(list_label);
    state.rows_top = ui.cursor().top() - top;
    ui.scope_builder(list_builder, |ui| {
        if let Some(limit_bottom) = bottom_limit {
            let rows_max_h = theme::round_down_grid(limit_bottom - ui.cursor().top()).max(48.0);
            // The columns are worked out for the full width, so the bar sits over the padding.
            ui.spacing_mut().scroll = theme::sheet_scroll_style();
            let area = egui::ScrollArea::vertical()
                .id_salt(("confirm-rows-scroll", model.kind as u8))
                .max_height(rows_max_h)
                .min_scrolled_height(48.0)
                .auto_shrink([false, false]);
            render_confirm_rows_in_view(
                ui,
                Some(area),
                model,
                cols,
                state,
                confirm_playback.as_mut(),
            );
        } else {
            render_confirm_rows_in_view(ui, None, model, cols, state, confirm_playback.as_mut());
        }
    });
}

struct ConfirmPlaybackCtx<'a> {
    plan_settings: &'a crate::session::Settings,
    playback: &'a PlaybackSession,
    actions: &'a mut Vec<Action>,
}

/// The confirmation rows, only those in view laid out (B9): in their own scroll area,
/// or with no `area` in the one the whole confirmation scrolls in.
fn render_confirm_rows_in_view(
    ui: &mut Ui,
    area: Option<egui::ScrollArea>,
    model: &ConfirmModel,
    cols: ConfirmColumns,
    state: &mut ConfirmViewState,
    mut playback_ctx: Option<&mut ConfirmPlaybackCtx<'_>>,
) {
    if model.rows.is_empty() {
        match area {
            Some(area) => area.show(ui, render_no_changes).inner,
            None => render_no_changes(ui),
        }
        return;
    }
    let width = ui.available_width().round() as u32;
    if state.heights_width != width {
        state.row_heights.clear();
        state.heights_width = width;
    }
    let keys: Vec<usize> = (0..model.rows.len()).collect();
    // An open row adds about one line per changed field below its summary line.
    let estimates: Vec<f32> = model
        .rows
        .iter()
        .map(|row| {
            let detail = if state.is_expanded(&row.id) {
                (row.all_field_changes.len() + 3) as f32 * 24.0
            } else {
                0.0
            };
            theme::TABLE_ROW_HEIGHT + detail
        })
        .collect();
    let mut heights = std::mem::take(&mut state.row_heights);
    grid::show_measured_rows(
        ui,
        area,
        &keys,
        &mut heights,
        |index| estimates[index],
        None,
        false,
        |row_ui, _, index| {
            row_ui.spacing_mut().item_spacing.y = 0.0;
            render_confirm_row(
                row_ui,
                &model.rows[index],
                model.kind,
                cols,
                state,
                playback_ctx.as_deref_mut(),
            );
            theme::follow_focus(row_ui);
        },
    );
    state.row_heights = heights;
}

fn render_no_changes(ui: &mut Ui) {
    let p = theme::palette(ui.ctx());
    ui.set_width(ui.available_width());
    Frame::new()
        .inner_margin(Margin::same(theme::SPACE_4 as i8))
        .show(ui, |ui| {
            ui.label(theme::text_body("変更はありません。", p.text_secondary));
        });
}

#[derive(Clone, Copy)]
struct ConfirmColumns {
    toggle_w: f32,
    num_w: f32,
    play_w: f32,
    name_w: f32,
    changes_w: f32,
    notice_w: f32,
    show_changes: bool,
    gap: f32,
}

fn confirm_header_cell(ui: &mut Ui, text: &str, width: f32, align: Align2) {
    let p = theme::palette(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(width, theme::TABLE_HEADER_HEIGHT), Sense::hover());
    if text.is_empty() {
        return;
    }
    let pos = match align {
        Align2::RIGHT_CENTER => pos2(rect.right() - theme::SPACE_1, rect.center().y),
        Align2::CENTER_CENTER => rect.center(),
        _ => pos2(rect.left() + theme::SPACE_1, rect.center().y),
    };
    ui.painter()
        .text(pos, align, text, theme::font_small(), p.text_secondary);
}

/// Read-only conversion settings summary card at the top of `SC-11` ("変換内容の確認"; v2 §2.5, AC9).
/// Replaces gray disabled settings panels with a clear summary, `[詳細設定…]` read-only drawer
/// toggle, and `[設定に戻って変更]`.
fn render_convert_confirm_settings_summary(
    ui: &mut Ui,
    settings: &crate::session::Settings,
    compact: bool,
    advanced_open: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let silence = super::settings::silence_summary_text(settings);
    let formats = super::settings::format_detail_summary_text(settings);
    let details = super::settings::advanced_summary_text(settings);

    let show_adv_toggle = |ui: &mut Ui, open: &mut bool| {
        let adv = icon_text_toggle_button(ui, "詳細設定…", *open, true, paint_gear);
        ui.ctx().accesskit_node_builder(adv.id, |node| {
            node.set_expanded(*open);
            node.add_action(AccessAction::Expand);
            node.add_action(AccessAction::Collapse);
        });
        describe(
            &adv,
            "この変換に適用される詳細設定を読み取り専用で確認します",
        );
        let ak_req = ui.input(|input| {
            if input.has_accesskit_action_request(adv.id, AccessAction::Expand) {
                Some(true)
            } else if input.has_accesskit_action_request(adv.id, AccessAction::Collapse) {
                Some(false)
            } else {
                None
            }
        });
        if adv.clicked() {
            *open = !*open;
        }
        if let Some(req) = ak_req {
            *open = req;
        }
    };

    if compact {
        // Ultra-short V4 viewport (`480×373 pt`): keep a single compact 32 pt header row so
        // the destination line, table header, and row 1 (`nomayeah.wav`) remain visible before scrolling.
        let avail_w = ui.available_width();
        ui.horizontal(|ui| {
            ui.set_width(avail_w);
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            let title = ui.label(theme::text_emphasis("変換内容の確認", p.text_primary));
            let back_w = button_width(ui, "設定に戻って変更", Tone::Neutral);
            let adv_w = icon_text_button_width(
                ui,
                "詳細設定…",
                if *advanced_open {
                    Tone::Primary
                } else {
                    Tone::Neutral
                },
            );
            let brief = format!(
                "{} ／ {}",
                super::settings::format_list_label(settings.formats),
                if settings.normalize_enabled {
                    format!("{}/{} ms", settings.head_ms.get(), settings.tail_ms.get())
                } else {
                    "無音そのまま".to_owned()
                }
            );
            let budget = avail_w - title.rect.width() - back_w - adv_w - 4.0 * theme::SPACE_2 - 4.0;
            if budget >= 28.0 {
                let short = middle_ellipsis_to_width(ui, &brief, theme::font_small(), budget);
                let full_tip =
                    format!("無音正規化: {silence}\n出力形式: {formats}\n詳細設定: {details}");
                theme::hover_text(
                    ui.label(theme::text_small(short, p.text_secondary)),
                    full_tip,
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let back = button(ui, "設定に戻って変更", Tone::Neutral, true);
                describe(&back, "確認画面を閉じて変換設定を変更します");
                if back.clicked() {
                    actions.push(Action::Session(crate::session::Command::CancelPlan));
                }
                show_adv_toggle(ui, advanced_open);
            });
        });
        return;
    }

    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        ui.label(theme::text_heading("変換内容の確認", p.text_primary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let back = button(ui, "設定に戻って変更", Tone::Neutral, true);
            describe(&back, "確認画面を閉じて変換設定を変更します");
            if back.clicked() {
                actions.push(Action::Session(crate::session::Command::CancelPlan));
            }
            show_adv_toggle(ui, advanced_open);
        });
    });

    // Borderless summary card with 2 px left `signal` accent rule (C1-compliant).
    // v3 §3.5: 2-tier key (12 px tertiary) / value (14 px primary) pairs spaced 24 pt (`GAP_SECTION`)
    // horizontally with 12 pt top/bottom padding; stacks cleanly into bounded rows on narrow viewports.
    let card_rect = Frame::new()
        .fill(p.bg_raised)
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(Margin {
            left: theme::SPACE_4 as i8,
            right: theme::SPACE_4 as i8,
            top: theme::SPACE_3 as i8,
            bottom: theme::SPACE_3 as i8,
        })
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(120.0);
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.y = theme::SPACE_3;

            let items = [
                ("無音正規化", silence.as_str()),
                ("出力形式", formats.as_str()),
                ("詳細設定", details.as_str()),
            ];
            let gap_x = theme::GAP_SECTION;
            let measured: Vec<(&str, &str, f32)> = items
                .iter()
                .map(|&(lbl, val)| {
                    let lw = theme::text_width(ui, theme::text_small(lbl, p.text_tertiary)).ceil();
                    let vw = theme::text_width(ui, theme::text_body(val, p.text_primary)).ceil();
                    let total = (lw.max(vw) + 2.0).min(inner_w);
                    (lbl, val, total)
                })
                .collect();

            let mut rows: Vec<Vec<usize>> = vec![Vec::new()];
            let mut cursor_x = 0.0_f32;
            for (idx, &(_, _, w)) in measured.iter().enumerate() {
                let row_empty = rows.last().is_some_and(Vec::is_empty);
                let needed = if row_empty { w } else { gap_x + w };
                if !row_empty && cursor_x + needed > inner_w {
                    rows.push(vec![idx]);
                    cursor_x = w;
                } else {
                    if let Some(last) = rows.last_mut() {
                        last.push(idx);
                    }
                    cursor_x += needed;
                }
            }

            let pair_h = theme::LINE_HEIGHT_SMALL + theme::GAP_INLINE + theme::LINE_HEIGHT_BODY;
            for row_idxs in rows {
                ui.horizontal(|ui| {
                    ui.set_min_height(pair_h);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing.x = gap_x;
                    for idx in row_idxs {
                        let (lbl, val, item_w) = measured[idx];
                        ui.allocate_ui_with_layout(
                            vec2(item_w, pair_h),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(item_w);
                                ui.set_max_width(item_w);
                                ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
                                ui.label(theme::text_small(lbl, p.text_tertiary));
                                theme::truncated_label(ui, theme::text_body(val, p.text_primary));
                            },
                        );
                    }
                });
            }
        })
        .response
        .rect;
    ui.painter().rect_filled(
        Rect::from_min_max(
            card_rect.left_top(),
            pos2(card_rect.left() + theme::STROKE_FOCUS, card_rect.bottom()),
        ),
        theme::RADIUS_NONE,
        p.signal,
    );
}

fn render_destination_line(
    ui: &mut Ui,
    model: &ConfirmModel,
    convert_controls: Option<(bool, &mut Vec<Action>)>,
) {
    let p = theme::palette(ui.ctx());
    let avail_w = ui.available_width();
    let custom_output_dir = convert_controls.as_ref().is_some_and(|(custom, _)| *custom);
    let safety_note = match model.kind {
        ConfirmKind::Convert if custom_output_dir => {
            "（指定したフォルダー。既存のファイルは上書きしません）"
        }
        ConfirmKind::Convert => "（入力と同じフォルダー。既存のファイルは上書きしません）",
        ConfirmKind::Metadata => "（同じ場所のファイルを安全に置き換えます）",
    };

    let dir_label = match model.kind {
        ConfirmKind::Convert => "出力先",
        ConfirmKind::Metadata => "対象フォルダー",
    };
    let compact_convert =
        matches!(model.kind, ConfirmKind::Convert) && ui.ctx().content_rect().height() <= 400.0;
    if compact_convert {
        if let Some((custom, actions)) = convert_controls {
            ui.horizontal(|ui| {
                ui.set_width(avail_w);
                ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                let prefix = ui.label(theme::text_small(dir_label, p.text_tertiary));
                let change_w = button_width(ui, "変更…", Tone::Neutral);
                let reset_w = if custom {
                    button_width(ui, "入力と同じに戻す", Tone::Neutral) + theme::SPACE_2
                } else {
                    0.0
                };
                let short_note = "（上書きしません）";
                let short_note_w =
                    theme::text_width(ui, theme::text_small(short_note, p.text_secondary)).ceil();
                let buttons_and_prefix =
                    prefix.rect.width() + change_w + reset_w + 3.0 * theme::SPACE_2 + 4.0;
                let show_inline_short_note = !custom
                    && (avail_w - buttons_and_prefix - short_note_w - theme::SPACE_2) >= 120.0;
                let note_reserved = if show_inline_short_note {
                    short_note_w + theme::SPACE_2
                } else {
                    0.0
                };
                let path_budget = (avail_w - buttons_and_prefix - note_reserved).max(48.0);
                let font = theme::font_emphasis();

                match &model.common_dir {
                    Some(dir) => {
                        let display = middle_ellipsis_to_width(ui, dir, font, path_budget);
                        let tip = format!("{dir} {safety_note}");
                        theme::hover_text(
                            ui.label(theme::text_emphasis(display, p.text_primary)),
                            &tip,
                        );
                    }
                    None => {
                        let display =
                            middle_ellipsis_to_width(ui, "複数のフォルダー", font, path_budget);
                        let tip =
                            format!("複数のフォルダー（各行にフォルダー末尾を表示）{safety_note}");
                        theme::hover_text(
                            ui.label(theme::text_emphasis(display, p.text_primary)),
                            &tip,
                        );
                    }
                }
                if show_inline_short_note {
                    theme::hover_text(
                        ui.label(theme::text_small(short_note, p.text_secondary)),
                        safety_note,
                    );
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let change_resp = button(ui, "変更…", Tone::Neutral, true);
                    ui.ctx().accesskit_node_builder(change_resp.id, |node| {
                        node.set_label("出力先フォルダーを変更");
                    });
                    describe(&change_resp, "出力先のフォルダーを選び直します");
                    if change_resp.clicked() {
                        actions.push(Action::PickOutputDir);
                    }
                    if custom && button(ui, "入力と同じに戻す", Tone::Neutral, true).clicked()
                    {
                        actions.push(Action::SetOutputDir(None));
                    }
                });
            });
            return;
        }
    }

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(theme::SPACE_2, theme::SPACE_1);
        ui.label(theme::text_small(dir_label, p.text_tertiary));
        if let Some(dir) = &model.common_dir {
            // Pixel-aware middle ellipsis so a 200-char folder path never overflows or wraps awkwardly (B8)
            let path_budget = (avail_w - 80.0).clamp(120.0, 560.0);
            let font = theme::font_emphasis();
            let display = middle_ellipsis_to_width(ui, dir, font, path_budget);
            theme::hover_text(ui.label(theme::text_emphasis(display, p.text_primary)), dir);
        } else {
            ui.label(theme::text_emphasis(
                "複数のフォルダー（各行にフォルダー末尾を表示）",
                p.text_primary,
            ));
        }
        ui.label(theme::text_body_fitted(
            ui,
            safety_note,
            avail_w,
            p.text_secondary,
        ));
        if let Some((custom, actions)) = convert_controls {
            let change_resp = button(ui, "変更…", Tone::Neutral, true);
            ui.ctx().accesskit_node_builder(change_resp.id, |node| {
                node.set_label("出力先フォルダーを変更");
            });
            describe(&change_resp, "出力先のフォルダーを選び直します");
            if change_resp.clicked() {
                actions.push(Action::PickOutputDir);
            }
            if custom && button(ui, "入力と同じに戻す", Tone::Neutral, true).clicked() {
                actions.push(Action::SetOutputDir(None));
            }
        }
    });
}

const AUTO_C2PA_SHORT_LABEL: &str = "AI 来歴情報（C2PA）を除去";
const AUTO_C2PA_ACCESSIBLE_LABEL: &str = "[自動] AI 来歴情報（C2PA）を除去";
const AUTO_C2PA_ROW_TOOLTIP: &str =
    "自動処理: AI 来歴情報（C2PA）を除去\n行を展開すると格納箇所を確認できます";

fn render_common_changes_line(ui: &mut Ui, model: &ConfirmModel) {
    let p = theme::palette(ui.ctx());
    let unit = match model.kind {
        ConfirmKind::Convert => "曲",
        ConfirmKind::Metadata => "ファイル",
    };
    let avail_w = ui.available_width().max(1.0);
    let gap_x = theme::SPACE_3;
    let max_item_w = avail_w.min(360.0);

    // Only apply `p.edited` purple dot `●` when at least one common change is a user-authored
    // edit; automatic C2PA removal alone uses neutral styling (C3-v2, AC7).
    let has_user_common = model
        .common_changes
        .iter()
        .any(|c| !matches!(c, CommonChange::C2pa { .. }));

    let badge_text = format!("全 {} {unit}に共通", model.rows.len());
    let badge_color = if has_user_common {
        p.edited
    } else {
        p.text_secondary
    };
    let badge_rich = theme::text_emphasis(badge_text, badge_color);
    let badge_lead = if has_user_common {
        8.0 + theme::SPACE_1
    } else {
        0.0
    };
    let badge_w =
        (badge_lead + theme::text_width(ui, badge_rich.clone()).ceil() + 1.0).min(avail_w);

    enum CommonEntry<'a> {
        Field {
            label: &'a str,
            value: &'a str,
            width: f32,
        },
        Single {
            text: String,
            color: Color32,
            width: f32,
        },
        AutoC2pa {
            width: f32,
        },
    }

    let entries: Vec<CommonEntry<'_>> = model
        .common_changes
        .iter()
        .map(|change| match change {
            CommonChange::Field {
                label_jp, after, ..
            } => {
                let value = after.as_deref().unwrap_or("（削除）");
                let lw =
                    theme::text_width(ui, theme::text_small(label_jp.as_str(), p.text_secondary));
                let vw = theme::text_width(ui, theme::text_small(value, p.text_primary));
                let width = (lw.max(vw).ceil() + 1.0).min(max_item_w);
                CommonEntry::Field {
                    label: label_jp.as_str(),
                    value,
                    width,
                }
            }
            CommonChange::Picture { summary } => {
                let tw = theme::text_width(ui, theme::text_small(summary, p.text_primary));
                let width = (tw.ceil() + 1.0).min(max_item_w);
                CommonEntry::Single {
                    text: summary.clone(),
                    color: p.text_primary,
                    width,
                }
            }
            CommonChange::C2pa { .. } => {
                let tw = theme::text_width(
                    ui,
                    theme::text_small(AUTO_C2PA_SHORT_LABEL, p.text_secondary),
                );
                let width = (AUTO_PILL_SIZE.x + theme::SPACE_2 + tw.ceil() + 2.0).min(max_item_w);
                CommonEntry::AutoC2pa { width }
            }
        })
        .collect();

    // Pack the lead badge and every common change into explicit horizontal rows bounded by
    // `avail_w`; egui's `horizontal_wrapped` does not wrap nested `ui.vertical` blocks (B1, B8).
    let mut rows: Vec<(bool, Vec<usize>)> = vec![(true, Vec::new())];
    let mut cursor_x = badge_w;
    for (idx, entry) in entries.iter().enumerate() {
        let item_w = match entry {
            CommonEntry::Field { width, .. }
            | CommonEntry::Single { width, .. }
            | CommonEntry::AutoC2pa { width } => *width,
        };
        let row_empty = rows
            .last()
            .is_some_and(|(has_badge, idxs)| !has_badge && idxs.is_empty());
        let needed = if row_empty { item_w } else { gap_x + item_w };
        if !row_empty && cursor_x + needed > avail_w {
            rows.push((false, vec![idx]));
            cursor_x = item_w;
        } else {
            if let Some((_, idxs)) = rows.last_mut() {
                idxs.push(idx);
            }
            cursor_x += needed;
        }
    }

    ui.vertical(|ui| {
        ui.set_width(avail_w);
        ui.set_max_width(avail_w);
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;

        for (has_badge, idxs) in rows {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap_x;
                if has_badge {
                    let badge_h = if has_user_common {
                        16.0
                    } else {
                        AUTO_PILL_SIZE.y
                    };
                    ui.allocate_ui_with_layout(
                        vec2(badge_w, badge_h),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(badge_w);
                            ui.set_max_width(badge_w);
                            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                            if has_user_common {
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                                ui.painter().circle_filled(
                                    dot_r.center(),
                                    theme::CHANGE_DOT_RADIUS,
                                    p.edited,
                                );
                            }
                            theme::truncated_label(ui, badge_rich.clone());
                        },
                    );
                }
                for idx in idxs {
                    match &entries[idx] {
                        CommonEntry::Field {
                            label,
                            value,
                            width,
                        } => {
                            ui.allocate_ui_with_layout(
                                vec2(*width, 0.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(*width);
                                    ui.set_max_width(*width);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    theme::truncated_label(
                                        ui,
                                        theme::text_small(*label, p.text_secondary),
                                    );
                                    theme::truncated_label(
                                        ui,
                                        theme::text_small(*value, p.text_primary),
                                    );
                                },
                            );
                        }
                        CommonEntry::Single { text, color, width } => {
                            ui.allocate_ui_with_layout(
                                vec2(*width, 0.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(*width);
                                    ui.set_max_width(*width);
                                    theme::truncated_label(ui, theme::text_small(text, *color));
                                },
                            );
                        }
                        CommonEntry::AutoC2pa { width } => {
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(*width, AUTO_PILL_SIZE.y),
                                Sense::hover(),
                            );
                            resp.widget_info(|| {
                                WidgetInfo::labeled(Role::Label, true, AUTO_C2PA_ACCESSIBLE_LABEL)
                            });
                            let pill_rect = Rect::from_min_size(
                                pos2(rect.left().round(), rect.top().round()),
                                AUTO_PILL_SIZE,
                            );
                            if pill_rect.right() <= rect.right() + 0.5 {
                                paint_auto_pill(ui, pill_rect);
                            }
                            let text_left = pill_rect.right() + theme::SPACE_2;
                            let max_text_w = (rect.right() - text_left).max(0.0);
                            if max_text_w >= 12.0 {
                                let mut job = LayoutJob::single_section(
                                    AUTO_C2PA_SHORT_LABEL.to_owned(),
                                    TextFormat::simple(theme::font_small(), p.text_secondary),
                                );
                                job.wrap.max_width = max_text_w;
                                job.wrap.max_rows = 1;
                                job.wrap.break_anywhere = true;
                                job.wrap.overflow_character = Some('…');
                                let galley = ui.painter().layout_job(job);
                                let clipped = ui.painter().with_clip_rect(rect);
                                clipped.galley(
                                    pos2(text_left, rect.center().y - galley.size().y * 0.5),
                                    galley,
                                    p.text_secondary,
                                );
                            }
                            theme::hover_text(resp, AUTO_C2PA_ROW_TOOLTIP);
                        }
                    }
                }
            });
        }
    });
}

/// Tag Edit save options and mandatory C2PA disclosure pinned at the top of the confirmation view (§4.7, §8 #5).
fn render_metadata_save_options(
    ui: &mut Ui,
    session: &MetadataSession,
    plan: &BatchEditPlan,
    save_options_open: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());

    // Mandatory explicit C2PA disclosure using neutral `[自動]` styling (v2 §2.4 #3, §3.2, AC7, C7-v2).
    // Raw container identifiers (e.g. `id3:GEOB`, `riff:C2PA`) are withheld in unexpanded summary
    // views and shown with plain-Japanese location annotations only inside expanded row details.
    if plan.c2pa_removal_count > 0 {
        let msg = format!(
            "AI 来歴情報（C2PA）を {} ファイルから自動で除去します。残す場合は下のチェックを外してください。",
            plan.c2pa_removal_count
        );
        let notice_rect = Frame::new()
            .fill(p.bg_raised)
            .corner_radius(theme::RADIUS_CONTROL)
            .inner_margin(Margin {
                left: (theme::SPACE_3 + 2.0) as i8,
                right: theme::SPACE_3 as i8,
                top: theme::SPACE_2 as i8,
                bottom: theme::SPACE_2 as i8,
            })
            .show(ui, |ui| {
                let inner_w = ui.available_width();
                ui.set_width(inner_w);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    auto_pill(ui);
                    // Align the first line's baseline visually with the centered label inside
                    // the 20 px `[自動]` pill without increasing single-line band height.
                    let text_w = (inner_w - AUTO_PILL_SIZE.x - theme::SPACE_2).max(80.0);
                    let mut job = LayoutJob::single_section(
                        msg.clone(),
                        TextFormat::simple(theme::font_small(), p.text_primary),
                    );
                    job.wrap.max_width = text_w;
                    job.wrap.break_anywhere = true;
                    ui.allocate_ui_with_layout(
                        vec2(text_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_max_width(text_w);
                            ui.add_space(2.0);
                            ui.add(egui::Label::new(job).wrap());
                        },
                    );
                });
            })
            .response
            .rect;
        let accent_bar = Rect::from_min_max(
            notice_rect.left_top(),
            pos2(
                notice_rect.left() + theme::STROKE_FOCUS,
                notice_rect.bottom(),
            ),
        );
        ui.painter()
            .rect_filled(accent_bar, theme::RADIUS_NONE, p.line_control);
    }

    // Live save options: toggling immediately re-plans via MetadataWorker
    let mut next_settings = session.edit_settings.clone();
    let mut settings_changed = false;

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(theme::SPACE_3, theme::SPACE_1);
        let c2pa_cb = checkbox(
            ui,
            &mut next_settings.write.strip_c2pa,
            Some(theme::text_small(
                "上書き保存時に C2PA を除去する（既定 ON）",
                p.text_primary,
            )),
            true,
        );
        describe(
            &c2pa_cb,
            "生成 AI ツールが付与した来歴情報（C2PA）を上書き保存時に自動で取り除きます",
        );
        if c2pa_cb.changed() {
            settings_changed = true;
        }
        compact_disclosure(
            ui,
            "詳細上書き保存オプション（バックアップ・WAV / ID3 方式）",
            save_options_open,
        );
    });

    if *save_options_open {
        // Borderless inner band (zero nested borders; C1). Use explicit responsive rows so
        // label+ComboBox pairs stay paired and never widen CentralPanel beyond the viewport (B1, B8).
        Frame::new()
            .fill(p.bg_raised)
            .corner_radius(theme::RADIUS_CONTROL)
            .inner_margin(Margin::symmetric(
                theme::SPACE_3 as i8,
                theme::SPACE_2 as i8,
            ))
            .show(ui, |ui| {
                let inner_w = ui.available_width();
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = theme::SPACE_2;

                let show_backup =
                    |ui: &mut Ui,
                     settings: &mut crate::session::metadata::MetadataEditSettings,
                     changed: &mut bool| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        let bk_lbl = ui
                            .label(theme::text_small(
                                "フルバックアップ (.bak)",
                                p.text_secondary,
                            ))
                            .id;
                        let mut bk_mode = match settings.full_backup {
                            FullBackupPolicy::Disabled => 0_u8,
                            FullBackupPolicy::SameDirectory => 1_u8,
                            FullBackupPolicy::ManagedDirectory { .. } => 2_u8,
                        };
                        let old_bk = bk_mode;
                        theme::combo_box("confirm-full-backup")
                            .width(176.0)
                            .selected_text(theme::grid_text(
                                ui,
                                match bk_mode {
                                    0 => "作成しない（上書き保存の履歴のみ）",
                                    1 => "元ファイルと同じフォルダー",
                                    _ => "アプリ管理バックアップフォルダー",
                                },
                            ))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut bk_mode,
                                    0,
                                    "作成しない（上書き保存の履歴のみ）",
                                );
                                ui.selectable_value(&mut bk_mode, 1, "元ファイルと同じフォルダー");
                                ui.selectable_value(
                                    &mut bk_mode,
                                    2,
                                    "アプリ管理バックアップフォルダー",
                                );
                                theme::snap_popup_size(ui);
                            })
                            .response
                            .labelled_by(bk_lbl);
                        if bk_mode != old_bk {
                            settings.full_backup = match bk_mode {
                                1 => FullBackupPolicy::SameDirectory,
                                2 => FullBackupPolicy::ManagedDirectory {
                                    dir: default_backup_dir(),
                                },
                                _ => FullBackupPolicy::Disabled,
                            };
                            *changed = true;
                        }
                    };

                let show_wav = |ui: &mut Ui,
                                settings: &mut crate::session::metadata::MetadataEditSettings,
                                changed: &mut bool| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let wav_lbl = ui.label(theme::text_small("WAV 方式", p.text_secondary)).id;
                    let old_wav = settings.write.wav_tag_policy;
                    theme::combo_box("confirm-wav-policy")
                        .width(172.0)
                        .selected_text(theme::grid_text(
                            ui,
                            wav_tag_policy_label(settings.write.wav_tag_policy),
                        ))
                        .show_ui(ui, |ui| {
                            for pol in [
                                WavTagPolicy::Id3AndListInfoSync,
                                WavTagPolicy::Id3Only,
                                WavTagPolicy::ListInfoOnly,
                            ] {
                                ui.selectable_value(
                                    &mut settings.write.wav_tag_policy,
                                    pol,
                                    wav_tag_policy_label(pol),
                                );
                            }
                            theme::snap_popup_size(ui);
                        })
                        .response
                        .labelled_by(wav_lbl);
                    if settings.write.wav_tag_policy != old_wav {
                        *changed = true;
                    }
                };

                let show_id3v2 = |ui: &mut Ui,
                                  settings: &mut crate::session::metadata::MetadataEditSettings,
                                  changed: &mut bool| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let id3_lbl = ui.label(theme::text_small("ID3v2", p.text_secondary)).id;
                    let old_v2 = settings.write.id3v2_version;
                    theme::combo_box("confirm-id3v2")
                        .width(164.0)
                        .selected_text(theme::grid_text(
                            ui,
                            id3v2_policy_label(settings.write.id3v2_version),
                        ))
                        .show_ui(ui, |ui| {
                            for pol in [
                                Id3v2VersionPolicy::Preserve,
                                Id3v2VersionPolicy::V24Utf8,
                                Id3v2VersionPolicy::V23Utf16,
                            ] {
                                ui.selectable_value(
                                    &mut settings.write.id3v2_version,
                                    pol,
                                    id3v2_policy_label(pol),
                                );
                            }
                            theme::snap_popup_size(ui);
                        })
                        .response
                        .labelled_by(id3_lbl);
                    if settings.write.id3v2_version != old_v2 {
                        *changed = true;
                    }
                };

                let show_id3v1 = |ui: &mut Ui,
                                  settings: &mut crate::session::metadata::MetadataEditSettings,
                                  changed: &mut bool| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let v1_lbl = ui
                        .label(theme::text_small("MP3 ID3v1", p.text_secondary))
                        .id;
                    let old_v1 = settings.write.id3v1_policy;
                    theme::combo_box("confirm-id3v1")
                        .width(120.0)
                        .selected_text(theme::grid_text(
                            ui,
                            match settings.write.id3v1_policy {
                                Id3v1Policy::KeepUntouched => "変更しない",
                                Id3v1Policy::Sync => "同期",
                                Id3v1Policy::Strip => "除去",
                            },
                        ))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut settings.write.id3v1_policy,
                                Id3v1Policy::KeepUntouched,
                                "変更しない",
                            );
                            ui.selectable_value(
                                &mut settings.write.id3v1_policy,
                                Id3v1Policy::Sync,
                                "同期",
                            );
                            ui.selectable_value(
                                &mut settings.write.id3v1_policy,
                                Id3v1Policy::Strip,
                                "除去",
                            );
                            theme::snap_popup_size(ui);
                        })
                        .response
                        .labelled_by(v1_lbl);
                    if settings.write.id3v1_policy != old_v1 {
                        *changed = true;
                    }
                };

                if inner_w >= 1220.0 {
                    ui.horizontal(|ui| {
                        show_backup(ui, &mut next_settings, &mut settings_changed);
                        ui.add_space(theme::SPACE_3);
                        show_wav(ui, &mut next_settings, &mut settings_changed);
                        ui.add_space(theme::SPACE_3);
                        show_id3v2(ui, &mut next_settings, &mut settings_changed);
                        ui.add_space(theme::SPACE_3);
                        show_id3v1(ui, &mut next_settings, &mut settings_changed);
                    });
                } else if inner_w >= 620.0 {
                    // Pair widths: backup+id3v1 (~596 px) & wav+id3v2 (~564 px) fit cleanly inside 720 px windows.
                    ui.horizontal(|ui| {
                        show_backup(ui, &mut next_settings, &mut settings_changed);
                        ui.add_space(theme::SPACE_4);
                        show_id3v1(ui, &mut next_settings, &mut settings_changed);
                    });
                    ui.horizontal(|ui| {
                        show_wav(ui, &mut next_settings, &mut settings_changed);
                        ui.add_space(theme::SPACE_4);
                        show_id3v2(ui, &mut next_settings, &mut settings_changed);
                    });
                } else {
                    ui.horizontal(|ui| show_backup(ui, &mut next_settings, &mut settings_changed));
                    ui.horizontal(|ui| show_wav(ui, &mut next_settings, &mut settings_changed));
                    ui.horizontal(|ui| show_id3v2(ui, &mut next_settings, &mut settings_changed));
                    ui.horizontal(|ui| show_id3v1(ui, &mut next_settings, &mut settings_changed));
                }
            });
    }

    if settings_changed {
        actions.push(Action::Metadata(MetadataCommand::UpdateEditSettings(
            Box::new(next_settings),
        )));
    }
}

/// 64×32 row disclosure button pairing a line-only chevron (`›` / `⌄`) with the always-visible
/// 「詳細」 text label (v3 §5.2, A7, A29, M4). Keeps full per-row AccessKit label and hover tip.
fn confirm_row_expand_button(
    ui: &mut Ui,
    width: f32,
    accessible_label: &str,
    expanded: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, accessible_label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_expanded(expanded);
    });
    let hovered = response.hovered();
    let (fill, border, icon_color, text_color) = if hovered {
        (p.bg_raised, Some(p.signal), p.text_primary, p.text_primary)
    } else if expanded {
        (p.bg_raised, Some(p.line_control), p.signal, p.text_primary)
    } else {
        (
            Color32::TRANSPARENT,
            None,
            p.text_secondary,
            p.text_secondary,
        )
    };
    let painter = ui.painter();
    if fill != Color32::TRANSPARENT || border.is_some() {
        painter.rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            border.map_or(Stroke::NONE, |c| Stroke::new(theme::hair(ui.ctx()), c)),
            egui::StrokeKind::Inside,
        );
    }
    let galley = painter.layout_no_wrap("詳細".to_owned(), theme::font_body(), text_color);
    let chevron_w = 12.0;
    let content_w = chevron_w + theme::GAP_INLINE + galley.size().x;
    let start_x = rect.center().x - content_w * 0.5;
    paint_chevron(
        ui,
        pos2(start_x + chevron_w * 0.5, rect.center().y),
        expanded,
        icon_color,
    );
    painter.galley(
        pos2(
            start_x + chevron_w + theme::GAP_INLINE,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_color,
    );
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    theme::hover_text(response, accessible_label)
}

fn render_confirm_row(
    ui: &mut Ui,
    row: &ConfirmRow,
    kind: ConfirmKind,
    cols: ConfirmColumns,
    state: &mut ConfirmViewState,
    playback_ctx: Option<&mut ConfirmPlaybackCtx<'_>>,
) {
    let p = theme::palette(ui.ctx());
    let expanded = state.is_expanded(&row.id);
    let full_name = row.full_display_name();

    let mut row_a11y = format!("{:02}、{full_name}", row.index);
    if row.has_user_changes() {
        row_a11y.push_str("、変更あり");
    }
    if !row.c2pa_removals.is_empty() {
        row_a11y.push_str(&format!("、自動処理: {AUTO_C2PA_SHORT_LABEL}"));
    }
    if !row.notices.is_empty() {
        row_a11y.push_str(&format!("、注意: {}", row.notices[0]));
    }

    let row_builder = UiBuilder::new()
        .accessibility_role(Role::ListItem)
        .accessibility_label(row_a11y);

    let mut toggle_clicked = false;
    ui.scope_builder(row_builder, |ui| {
        Frame::new()
            .fill(Color32::TRANSPARENT)
            .inner_margin(Margin::symmetric(theme::SPACE_4 as i8, 0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;

                // Main 36 px summary row
                ui.horizontal(|ui| {
                    ui.set_min_height(theme::TABLE_ROW_HEIGHT);
                    ui.spacing_mut().item_spacing.x = cols.gap;

                    // 1. Expand/collapse button with line-only chevron + always-visible 「詳細」 label (v3 §5.2, A7, M4)
                    let toggle_label = if expanded {
                        format!("{full_name} の詳細を閉じる")
                    } else {
                        format!("{full_name} の詳細を開く")
                    };
                    if confirm_row_expand_button(ui, cols.toggle_w, &toggle_label, expanded)
                        .clicked()
                    {
                        toggle_clicked = true;
                    }

                    // 2. Track/file index (`#`, right-aligned tabular numeral; B4)
                    let num_text = format!("{:02}", row.index);
                    let num_resp = single_line_cell(
                        ui,
                        cols.num_w,
                        &num_text,
                        &num_text,
                        theme::font_num_table(),
                        p.text_secondary,
                        false,
                        true,
                        "",
                    );
                    if num_resp.clicked() {
                        toggle_clicked = true;
                    }

                    // 2.5. Frozen-plan preview play button (`SC-11`, design §2.3 (2))
                    if cols.play_w > 0.0 {
                        if let Some(pctx) = playback_ctx {
                            if let Some(preview) = &row.convert_preview {
                                let play_state = RowPlayState::for_track(
                                    pctx.playback,
                                    &PlaybackTrackKey::ConvertTrack(preview.source_id),
                                );
                                let play_resp = row_play_button(
                                    ui,
                                    &preview.file_name,
                                    play_state,
                                    true,
                                    None,
                                    Sense::click(),
                                    false,
                                );
                                if play_resp.clicked() {
                                    pctx.actions.push(Action::Playback(
                                        PlaybackCommand::PlayTrack(
                                            PlaybackTrackRequest::ConvertQueued {
                                                source_id: preview.source_id,
                                                path: preview.input_path.clone(),
                                                file_name: preview.file_name.clone(),
                                                normalize: pctx.plan_settings.normalize_config(),
                                                locked_settings: true,
                                            },
                                        ),
                                    ));
                                }
                            } else {
                                row_play_button(
                                    ui,
                                    &full_name,
                                    RowPlayState::Idle,
                                    false,
                                    Some("この項目は試聴できません"),
                                    Sense::click(),
                                    false,
                                );
                            }
                        }
                    }

                    // 3. Output / target filename (pixel-aware middle ellipsis preserving suffix; G7, B8)
                    let name_text = middle_ellipsis_preserving_suffix(
                        ui,
                        &row.stem_display,
                        &row.suffix_display,
                        theme::font_body(),
                        (cols.name_w - theme::SPACE_2).max(24.0),
                    );
                    let path_tip = row
                        .full_paths
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let name_resp = single_line_cell(
                        ui,
                        cols.name_w,
                        &name_text,
                        &full_name,
                        theme::font_body(),
                        p.text_primary,
                        false,
                        false,
                        &path_tip,
                    );
                    if name_resp.clicked() {
                        toggle_clicked = true;
                    }

                    // 4. Unique per-row changes summary (§4.7; omitted when unedited per A22).
                    // Strictly separates user-authored edits (`p.edited` purple dot `●`) from
                    // automatic C2PA removal (neutral `[自動]` pill; C3-v2, C7-v2).
                    if cols.show_changes {
                        let summary = summarize_unique_changes(row);
                        let changes_resp =
                            render_unique_changes_cell(ui, cols.changes_w, kind, &summary);
                        if changes_resp.clicked() {
                            toggle_clicked = true;
                        }
                    }

                    // 5. Notice column (`注意`)
                    let notice_resp = render_notice_cell(ui, cols.notice_w, &row.notices);
                    if notice_resp.clicked() {
                        toggle_clicked = true;
                    }
                });

                // Expanded vertical before -> after detail (§4.7, B8, C1)
                if expanded {
                    render_expanded_row_detail(ui, row, kind, cols);
                    ui.add_space(theme::SPACE_2);
                }
            });
    });

    if toggle_clicked {
        state.toggle(&row.id);
    }
}

/// Structured summary of per-row unique changes in the confirmation table.
/// Keeps user-authored edits (`p.edited` purple dot `●`) strictly distinct from
/// automatic C2PA removal (neutral `[自動]` badge; C3-v2, C7-v2, AC7).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowUniqueChangesSummary {
    /// Summarized user-authored unique edits (`None` when the row has no unique user edits).
    user_summary: Option<String>,
    /// Individual user-authored unique edit descriptions for tooltips.
    user_details: Vec<String>,
    /// `true` when this row has non-common automatic C2PA removal.
    has_auto_c2pa: bool,
}

fn summarize_unique_changes(row: &ConfirmRow) -> RowUniqueChangesSummary {
    let mut user_details = Vec::new();
    if let Some((before, after)) = &row.rename {
        user_details.push(format!("ファイル名 {before} → {after}"));
    }
    for ch in &row.unique_field_changes {
        let label = field_name_jp(&ch.field);
        let before = ch.before.as_deref().unwrap_or("未入力");
        let after = ch.after.as_deref().unwrap_or("（削除）");
        user_details.push(format!("{label}  {before} → {after}"));
    }
    if row.pictures_changed && !row.picture_is_common {
        let summary = if row.pictures_after.is_empty() {
            "ジャケット 削除".to_owned()
        } else {
            format!(
                "ジャケット {} → {}",
                format_picture_list(&row.pictures_before),
                format_picture_list(&row.pictures_after)
            )
        };
        user_details.push(summary);
    }

    let user_summary = match user_details.len() {
        0 => None,
        1 => Some(user_details[0].clone()),
        n => Some(format!("{}   ほか {} 件", user_details[0], n - 1)),
    };

    RowUniqueChangesSummary {
        user_summary,
        user_details,
        has_auto_c2pa: row.has_unique_c2pa_removal(),
    }
}

fn render_unique_changes_cell(
    ui: &mut Ui,
    width: f32,
    kind: ConfirmKind,
    summary: &RowUniqueChangesSummary,
) -> Response {
    let p = theme::palette(ui.ctx());
    match (summary.user_summary.as_deref(), summary.has_auto_c2pa) {
        (None, false) => {
            let empty_a11y = match kind {
                ConfirmKind::Convert => "この曲だけの変更なし",
                ConfirmKind::Metadata => "このファイルだけの変更なし",
            };
            single_line_cell(
                ui,
                width,
                "変更なし",
                empty_a11y,
                theme::font_small(),
                p.text_tertiary,
                false,
                false,
                "",
            )
        }
        (Some(user_text), false) => {
            let a11y = format!("{user_text}、変更あり");
            let tooltip = summary.user_details.join("\n");
            single_line_cell(
                ui,
                width,
                user_text,
                &a11y,
                theme::font_small(),
                p.text_primary,
                true,
                false,
                &tooltip,
            )
        }
        (None, true) => {
            // Automatic C2PA removal ONLY: neutral `[自動]` pill + plain Japanese, zero `p.edited` dot (C3-v2, C7-v2).
            let (rect, response) =
                ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), Sense::CLICK);
            response
                .widget_info(|| WidgetInfo::labeled(Role::Label, true, AUTO_C2PA_ACCESSIBLE_LABEL));

            let pill_rect = Rect::from_min_size(
                pos2(
                    (rect.left() + theme::SPACE_1).round(),
                    (rect.center().y - AUTO_PILL_SIZE.y * 0.5).round(),
                ),
                AUTO_PILL_SIZE,
            );
            if pill_rect.right() <= rect.right() - theme::SPACE_1 + 0.5 {
                paint_auto_pill(ui, pill_rect);
            }

            let text_left = pill_rect.right() + theme::SPACE_2;
            let max_text_w = (rect.right() - text_left - theme::SPACE_1).max(0.0);
            if max_text_w >= 16.0 {
                let mut job = LayoutJob::single_section(
                    AUTO_C2PA_SHORT_LABEL.to_owned(),
                    TextFormat::simple(theme::font_small(), p.text_secondary),
                );
                job.wrap.max_width = max_text_w;
                job.wrap.max_rows = 1;
                job.wrap.break_anywhere = true;
                job.wrap.overflow_character = Some('…');
                let galley = ui.painter().layout_job(job);
                let clipped = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
                clipped.galley(
                    pos2(text_left, rect.center().y - galley.size().y * 0.5),
                    galley,
                    p.text_secondary,
                );
            }
            theme::hover_text(response, AUTO_C2PA_ROW_TOOLTIP)
        }
        (Some(user_text), true) => {
            // Both user-authored edit AND automatic C2PA removal on the same row:
            // purple dot `●` applies strictly to the user edit on the left, while the neutral
            // `[自動]` pill (+ label when space permits) sits cleanly separated on the right.
            let (rect, response) =
                ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), Sense::CLICK);
            let a11y = format!("{user_text}、変更あり、自動処理: {AUTO_C2PA_SHORT_LABEL}");
            response.widget_info(|| WidgetInfo::labeled(Role::Label, true, a11y.clone()));

            ui.painter().circle_filled(
                pos2(rect.left() + 5.0, rect.center().y),
                theme::CHANGE_DOT_RADIUS,
                p.edited,
            );

            let user_left = rect.left() + 14.0;
            let right_edge = rect.right() - theme::SPACE_1;
            let usable_w = (right_edge - user_left).max(0.0);
            let pill_w = AUTO_PILL_SIZE.x;
            let pill_h = AUTO_PILL_SIZE.y;

            let user_natural_w = measure_text_w(ui, user_text, &theme::font_small()).ceil();
            let auto_label_w =
                measure_text_w(ui, AUTO_C2PA_SHORT_LABEL, &theme::font_small()).ceil();
            let auto_full_w = pill_w + theme::SPACE_1 + auto_label_w;

            let can_show_pill = usable_w >= pill_w + theme::SPACE_2 + 24.0;
            let (user_budget, gap_to_pill) = if !can_show_pill {
                (usable_w.max(12.0), 0.0)
            } else if user_natural_w + theme::SPACE_3 + auto_full_w <= usable_w {
                (user_natural_w, theme::SPACE_3)
            } else if user_natural_w + theme::SPACE_2 + auto_full_w <= usable_w {
                (user_natural_w, theme::SPACE_2)
            } else {
                // Keep both segments readable: give user edit priority (~55% min when long),
                // while guaranteeing full room for the 40×20 `[自動]` pill and as much label as fits.
                let max_user_with_pill = (usable_w - theme::SPACE_2 - pill_w).max(24.0);
                let balanced_user = (usable_w - theme::SPACE_2 - pill_w - theme::SPACE_1 - 96.0)
                    .max(usable_w * 0.55)
                    .min(max_user_with_pill);
                (user_natural_w.min(balanced_user), theme::SPACE_2)
            };

            let mut user_job = LayoutJob::single_section(
                user_text.to_owned(),
                TextFormat::simple(theme::font_small(), p.text_primary),
            );
            user_job.wrap.max_width = user_budget.max(12.0);
            user_job.wrap.max_rows = 1;
            user_job.wrap.break_anywhere = true;
            user_job.wrap.overflow_character = Some('…');
            let user_galley = ui.painter().layout_job(user_job);
            let user_drawn_w = user_galley.size().x.min(user_budget);
            let user_clip = Rect::from_min_max(
                rect.left_top(),
                pos2(
                    (user_left + user_budget + 2.0).min(right_edge),
                    rect.bottom(),
                ),
            );
            ui.painter().with_clip_rect(user_clip).galley(
                pos2(user_left, rect.center().y - user_galley.size().y * 0.5),
                user_galley,
                p.text_primary,
            );

            if can_show_pill {
                let pill_x = (user_left + user_drawn_w + gap_to_pill)
                    .min(right_edge - pill_w)
                    .round();
                let pill_y = (rect.center().y - pill_h * 0.5).round();
                let pill_rect = Rect::from_min_size(pos2(pill_x, pill_y), AUTO_PILL_SIZE);
                paint_auto_pill(ui, pill_rect);

                let auto_text_left = pill_rect.right() + theme::SPACE_1;
                let auto_text_w = (right_edge - auto_text_left).max(0.0);
                // Only draw the trailing label when enough room exists for meaningful Japanese
                // characters; at narrow widths, the crisp `[自動]` pill + tooltip stay clean.
                if auto_text_w >= 32.0 {
                    let mut auto_job = LayoutJob::single_section(
                        AUTO_C2PA_SHORT_LABEL.to_owned(),
                        TextFormat::simple(theme::font_small(), p.text_secondary),
                    );
                    auto_job.wrap.max_width = auto_text_w;
                    auto_job.wrap.max_rows = 1;
                    auto_job.wrap.break_anywhere = true;
                    auto_job.wrap.overflow_character = Some('…');
                    let auto_galley = ui.painter().layout_job(auto_job);
                    let clipped = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
                    clipped.galley(
                        pos2(auto_text_left, rect.center().y - auto_galley.size().y * 0.5),
                        auto_galley,
                        p.text_secondary,
                    );
                }
            }

            let tooltip = format!(
                "{}\n{AUTO_C2PA_ROW_TOOLTIP}",
                summary.user_details.join("\n")
            );
            theme::hover_text(response, tooltip)
        }
    }
}

fn render_notice_cell(ui: &mut Ui, width: f32, notices: &[String]) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), Sense::CLICK);
    if notices.is_empty() {
        response.widget_info(|| WidgetInfo::labeled(Role::Label, true, "注意なし"));
        return response;
    }

    let a11y = format!("注意: {}", notices.join(" / "));
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, a11y.clone()));

    let icon_center = pos2(rect.left() + 8.0, rect.center().y);
    paint_warning(ui, icon_center, 5.5, p.warning);

    let text_left = rect.left() + 18.0;
    let max_text_w = (rect.right() - text_left - theme::SPACE_1).max(12.0);
    // Preserve the trailing `（ほか N 件）` count even when the first notice is long.
    let summary = if notices.len() == 1 {
        truncate_to_width(ui, &notices[0], theme::font_small(), max_text_w)
    } else {
        let suffix = format!("（ほか {} 件）", notices.len() - 1);
        let suffix_w = measure_text_w(ui, &suffix, &theme::font_small());
        let head_budget = (max_text_w - suffix_w).max(28.0);
        let head = truncate_to_width(ui, &notices[0], theme::font_small(), head_budget);
        format!("{head}{suffix}")
    };
    let mut job = LayoutJob::single_section(
        summary,
        TextFormat::simple(theme::font_small(), p.warning_text),
    );
    job.wrap.max_width = max_text_w;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.painter().layout_job(job);
    let clipped = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
    clipped.galley(
        pos2(text_left, rect.center().y - galley.size().y / 2.0),
        galley,
        p.warning_text,
    );
    theme::hover_text(response, notices.join("\n"))
}

/// Compact inline disclosure toggle with chevron next to label (32 px tall, 4 px grid; A7, B3).
fn compact_disclosure(ui: &mut Ui, label: &str, open: &mut bool) -> Response {
    let p = theme::palette(ui.ctx());
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), theme::font_small(), p.text_secondary);
    let width =
        theme::round_up_grid((galley.size().x + theme::SPACE_4 + 18.0).max(theme::CONTROL_HEIGHT));
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
    if response.clicked() {
        *open = !*open;
    }
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_expanded(*open);
    });
    if response.hovered() || *open {
        ui.painter()
            .rect_filled(rect, theme::RADIUS_CONTROL, p.bg_raised);
    }
    let text_color = if *open || response.hovered() {
        p.text_primary
    } else {
        p.text_secondary
    };
    let text_pos = pos2(
        rect.left() + theme::SPACE_2,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(text_pos, galley, text_color);
    let chevron_center = pos2(rect.right() - theme::SPACE_3, rect.center().y);
    let chevron = if *open {
        vec![
            chevron_center + vec2(-4.0, 2.0),
            chevron_center + vec2(0.0, -2.5),
            chevron_center + vec2(4.0, 2.0),
        ]
    } else {
        vec![
            chevron_center + vec2(-4.0, -2.0),
            chevron_center + vec2(0.0, 2.5),
            chevron_center + vec2(4.0, -2.0),
        ]
    };
    ui.painter().add(Shape::line(
        chevron,
        Stroke::new(theme::STROKE_ICON, text_color),
    ));
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    response
}

fn render_expanded_row_detail(
    ui: &mut Ui,
    row: &ConfirmRow,
    kind: ConfirmKind,
    cols: ConfirmColumns,
) {
    let p = theme::palette(ui.ctx());
    let indent = cols.toggle_w + cols.gap;

    ui.horizontal(|ui| {
        ui.add_space(indent);
        let detail_w = (ui.available_width() - theme::SPACE_2).max(160.0);
        let inner_target_w = (detail_w - theme::SPACE_6 - 2.0).max(120.0);
        let detail_rect = Frame::new()
            .fill(p.bg_raised)
            .corner_radius(theme::RADIUS_CONTROL)
            .inner_margin(Margin {
                left: (theme::SPACE_3 + 2.0) as i8,
                right: theme::SPACE_3 as i8,
                top: theme::SPACE_2 as i8,
                bottom: theme::SPACE_2 as i8,
            })
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(inner_target_w);
                    ui.set_max_width(inner_target_w);
                    ui.spacing_mut().item_spacing.y = theme::SPACE_1;
                    let inner_w = inner_target_w;

                    // Full output / target path(s), wrapped cleanly even for 200-char spaceless paths (B8)
                    let path_key = match kind {
                        ConfirmKind::Convert => "出力先",
                        ConfirmKind::Metadata => "対象ファイル",
                    };
                    for (pi, path) in row.full_paths.iter().enumerate() {
                        let key = if pi == 0 { path_key } else { "" };
                        kv_wrapped_row(
                            ui,
                            inner_w,
                            key,
                            &path.display().to_string(),
                            p.text_secondary,
                        );
                    }

                    if let Some((before, after)) = &row.rename {
                        kv_wrapped_row(
                            ui,
                            inner_w,
                            "ファイル名",
                            &format!("{before} → {after}"),
                            p.edited,
                        );
                    }

                    // Vertical list of before -> after for every changed field (§4.7)
                    for ch in &row.all_field_changes {
                        let label = field_name_jp(&ch.field);
                        let before = ch.before.as_deref().unwrap_or("未入力");
                        let after = ch.after.as_deref().unwrap_or("（削除）");
                        let val = format!("{before} → {after}");
                        kv_wrapped_row(ui, inner_w, &label, &val, p.text_primary);
                    }

                    if row.pictures_changed {
                        let val = format!(
                            "{} → {}",
                            format_picture_list(&row.pictures_before),
                            format_picture_list(&row.pictures_after)
                        );
                        kv_wrapped_row(ui, inner_w, "ジャケット", &val, p.edited);
                    }

                    if !row.c2pa_removals.is_empty() {
                        let locs_ja: Vec<String> = row
                            .c2pa_removals
                            .iter()
                            .map(|loc| plain_c2pa_location_ja(loc))
                            .collect();
                        kv_wrapped_row(
                            ui,
                            inner_w,
                            "AI 来歴情報（C2PA）",
                            &format!("自動で除去: {}", locs_ja.join("、")),
                            p.text_secondary,
                        );
                    }

                    for notice in &row.notices {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                            let (ir, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                            paint_warning(ui, ir.center(), 5.5, p.warning);
                            wrapped_text_anywhere(
                                ui,
                                &format!("注意: {notice}"),
                                theme::font_small(),
                                p.warning_text,
                                (inner_w - 24.0).max(80.0),
                            );
                        });
                    }

                    if !row.has_any_change() && row.notices.is_empty() {
                        ui.label(theme::text_small(
                            "タグの変更なし（入力タグをそのまま維持します）",
                            p.text_tertiary,
                        ));
                    }
                });
            })
            .response
            .rect;

        // Left 2 px accent rule (no nested 4-sided border; C1)
        let rule = Rect::from_min_max(
            detail_rect.left_top(),
            pos2(
                detail_rect.left() + theme::STROKE_FOCUS,
                detail_rect.bottom(),
            ),
        );
        ui.painter()
            .rect_filled(rule, theme::RADIUS_NONE, p.line_control);
    });
}

fn kv_wrapped_row(ui: &mut Ui, total_w: f32, key: &str, value: &str, value_color: Color32) {
    let p = theme::palette(ui.ctx());
    let key_w = 128.0_f32.min(total_w * 0.36);
    let val_w = (total_w - key_w - theme::SPACE_2).max(80.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        ui.allocate_ui_with_layout(vec2(key_w, 16.0), Layout::left_to_right(Align::Min), |ui| {
            ui.set_min_width(key_w);
            ui.set_max_width(key_w);
            theme::truncated_label(ui, theme::text_small(key, p.text_tertiary));
        });
        wrapped_text_anywhere(ui, value, theme::font_small(), value_color, val_w);
    });
}

/// Renders text that breaks cleanly anywhere so 200-char spaceless paths never overflow (B8).
/// Wrapped in a bounded vertical sub-UI with `Label::wrap()` so horizontal parents cannot
/// override `job.wrap.max_width` with `TextWrapMode::Extend`.
fn wrapped_text_anywhere(ui: &mut Ui, text: &str, font: FontId, color: Color32, max_width: f32) {
    let w = max_width.max(40.0);
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font, color));
    job.wrap.max_width = w;
    job.wrap.break_anywhere = true;
    ui.allocate_ui_with_layout(vec2(w, 0.0), Layout::top_down(Align::Min), |ui| {
        ui.set_max_width(w);
        ui.add(egui::Label::new(job).wrap());
    });
}

#[allow(clippy::too_many_arguments)]
fn single_line_cell(
    ui: &mut Ui,
    width: f32,
    text: &str,
    accessible_name: &str,
    font: FontId,
    color: Color32,
    change_dot: bool,
    right_align: bool,
    tooltip: &str,
) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), Sense::CLICK);
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, accessible_name));
    if change_dot {
        ui.painter().circle_filled(
            pos2(rect.left() + 5.0, rect.center().y),
            theme::CHANGE_DOT_RADIUS,
            p.edited,
        );
    }
    let text_left = if change_dot {
        rect.left() + 14.0
    } else {
        rect.left() + theme::SPACE_1
    };
    let max_text_w = (rect.right() - text_left - theme::SPACE_1).max(12.0);
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font, color));
    job.wrap.max_width = max_text_w;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.painter().layout_job(job);
    let clipped = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
    let pos_x = if right_align {
        (rect.right() - theme::SPACE_1 - galley.size().x).max(text_left)
    } else {
        text_left
    };
    clipped.galley(
        pos2(pos_x, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    if !tooltip.is_empty() {
        theme::hover_text(response, tooltip)
    } else {
        response
    }
}

fn format_picture_list(pics: &[PictureSummary]) -> String {
    if pics.is_empty() {
        return "なし".to_owned();
    }
    pics.iter()
        .map(|p| {
            let dims = match (p.width, p.height) {
                (Some(w), Some(h)) => format!("{w}×{h} "),
                _ => String::new(),
            };
            format!(
                "{dims}{} ({})",
                short_mime(&p.mime_type),
                format_bytes(p.byte_len as u64)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// Pixel-Aware Ellipsis Helpers (G7, B8)
// ---------------------------------------------------------------------------

fn measure_text_w(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
        .size()
        .x
}

/// Pixel-aware end truncation with `…` (handles wide CJK + narrow ASCII accurately; B8).
pub(super) fn truncate_to_width(ui: &Ui, text: &str, font: FontId, max_width: f32) -> String {
    if measure_text_w(ui, text, &font) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0_usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().chain(std::iter::once(&'…')).collect();
        if measure_text_w(ui, &cand, &font) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().chain(std::iter::once(&'…')).collect()
}

/// Pixel-aware middle ellipsis keeping both start and end of a path visible (G7, B8).
pub(super) fn middle_ellipsis_to_width(
    ui: &Ui,
    text: &str,
    font: FontId,
    max_width: f32,
) -> String {
    if measure_text_w(ui, text, &font) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 3 {
        return text.to_owned();
    }
    let mut lo = 2_usize;
    let mut hi = chars.len().saturating_sub(1);
    let mut best = "…".to_owned();
    while lo <= hi {
        let keep = (lo + hi) / 2;
        let head = keep / 2;
        let tail = keep - head;
        let cand: String = chars[..head]
            .iter()
            .chain(std::iter::once(&'…'))
            .chain(chars[chars.len() - tail..].iter())
            .collect();
        if measure_text_w(ui, &cand, &font) <= max_width {
            best = cand;
            lo = keep + 1;
        } else if keep == 0 {
            break;
        } else {
            hi = keep - 1;
        }
    }
    best
}

/// Pixel-aware middle ellipsis that keeps `suffix` (e.g. `.nomayeah.wav / .mp3`) intact
/// while shortening the middle of `stem` (G7, B8).
fn middle_ellipsis_preserving_suffix(
    ui: &Ui,
    stem: &str,
    suffix: &str,
    font: FontId,
    max_width: f32,
) -> String {
    let full = format!("{stem}{suffix}");
    if measure_text_w(ui, &full, &font) <= max_width {
        return full;
    }
    let suffix_w = measure_text_w(ui, suffix, &font);
    // If suffix itself already exceeds budget, fall back to general middle ellipsis over full string.
    if suffix.is_empty() || suffix_w + 24.0 >= max_width {
        return middle_ellipsis_to_width(ui, &full, font, max_width);
    }
    let stem_budget = max_width - suffix_w;
    let short_stem = middle_ellipsis_to_width(ui, stem, font, stem_budget);
    format!("{short_stem}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::model::PictureKind;

    fn make_row(
        id: &str,
        index: usize,
        fields: Vec<(&str, Option<&str>, Option<&str>)>,
        pics_changed: bool,
        pic_after: Option<(&str, u32, u32, &str)>,
        c2pa: Vec<&str>,
    ) -> ConfirmRow {
        let all_field_changes: Vec<FieldDiff> = fields
            .into_iter()
            .map(|(f, b, a)| FieldDiff {
                field: f.to_owned(),
                before: b.map(ToOwned::to_owned),
                after: a.map(ToOwned::to_owned),
            })
            .collect();
        let pictures_after = pic_after
            .map(|(mime, w, h, sha)| {
                vec![PictureSummary {
                    picture_type: PictureKind::CoverFront,
                    mime_type: mime.to_owned(),
                    description: String::new(),
                    width: Some(w),
                    height: Some(h),
                    byte_len: 186_000,
                    sha256: sha.to_owned(),
                    has_c2pa: false,
                }]
            })
            .unwrap_or_default();
        ConfirmRow {
            id: id.to_owned(),
            index,
            convert_preview: None,
            stem_display: format!("0{index}_track"),
            suffix_display: ".nomayeah.wav".to_owned(),
            full_paths: vec![PathBuf::from(format!(
                "C:\\Music\\0{index}_track.nomayeah.wav"
            ))],
            rename: None,
            unique_field_changes: all_field_changes.clone(),
            all_field_changes,
            pictures_changed: pics_changed,
            picture_is_common: false,
            pictures_before: Vec::new(),
            pictures_after,
            c2pa_removals: c2pa.into_iter().map(ToOwned::to_owned).collect(),
            c2pa_is_common: false,
            notices: Vec::new(),
        }
    }

    #[test]
    fn common_changes_hoist_matching_field_after_picture_and_c2pa_and_leave_unique_changes() {
        let mut rows = vec![
            make_row(
                "r1",
                1,
                vec![
                    ("album", Some("Old A"), Some("Winter EP")),
                    ("title", None, Some("Opening")),
                ],
                true,
                Some(("image/jpeg", 1400, 1400, "sha_cover")),
                vec!["riff:C2PA"],
            ),
            make_row(
                "r2",
                2,
                vec![
                    ("album", None, Some("Winter EP")),
                    ("title", None, Some("Night Drive")),
                ],
                true,
                Some(("image/jpeg", 1400, 1400, "sha_cover")),
                vec!["riff:C2PA"],
            ),
            make_row(
                "r3",
                3,
                vec![("album", Some("Other"), Some("Winter EP"))],
                true,
                Some(("image/jpeg", 1400, 1400, "sha_cover")),
                vec!["riff:C2PA"],
            ),
        ];

        let common = extract_common_changes(&mut rows);
        assert_eq!(common.len(), 3);
        assert_eq!(
            common[0],
            CommonChange::Field {
                field: "album".to_owned(),
                label_jp: "アルバム".to_owned(),
                after: Some("Winter EP".to_owned()),
            }
        );
        assert_eq!(
            common[1],
            CommonChange::Picture {
                summary: "ジャケットを差し替え（1400×1400 JPEG）".to_owned(),
            }
        );
        assert_eq!(
            common[2],
            CommonChange::C2pa {
                locations: vec!["riff:C2PA".to_owned()],
            }
        );

        // Row 1 & 2 keep only their track-specific Title change; Row 3 has none.
        assert_eq!(rows[0].unique_field_changes.len(), 1);
        assert_eq!(rows[0].unique_field_changes[0].field, "title");
        assert_eq!(rows[1].unique_field_changes.len(), 1);
        assert_eq!(rows[1].unique_field_changes[0].field, "title");
        assert!(rows[2].unique_field_changes.is_empty());
        assert!(!rows[2].has_unique_changes());
        // Expanded view still preserves every row's original before -> after album diff!
        assert_eq!(rows[0].all_field_changes.len(), 2);
        assert_eq!(
            rows[0].all_field_changes[0].before.as_deref(),
            Some("Old A")
        );
    }

    #[test]
    fn single_row_never_hoists_common_changes() {
        let mut rows = vec![make_row(
            "only",
            1,
            vec![("album", None, Some("Solo"))],
            true,
            Some(("image/png", 512, 512, "sha1")),
            vec!["riff:C2PA"],
        )];
        let common = extract_common_changes(&mut rows);
        assert!(common.is_empty());
        assert_eq!(rows[0].unique_field_changes.len(), 1);
        assert!(!rows[0].picture_is_common);
        assert!(!rows[0].c2pa_is_common);
    }

    #[test]
    fn directory_grouping_and_trailing_two_dirs_follow_section_4_7() {
        #[cfg(windows)]
        let (p1, p2, p3, expected_common, expected_trailing) = (
            PathBuf::from(r"C:\Music\WinterEP\01_opening.nomayeah.wav"),
            PathBuf::from(r"C:\Music\WinterEP\02_night_drive.nomayeah.wav"),
            PathBuf::from(r"D:\Archive\2026\Bonus\03_ending.nomayeah.wav"),
            r"C:\Music\WinterEP\",
            r"2026\Bonus\",
        );
        #[cfg(not(windows))]
        let (p1, p2, p3, expected_common, expected_trailing) = (
            PathBuf::from("/Music/WinterEP/01_opening.nomayeah.wav"),
            PathBuf::from("/Music/WinterEP/02_night_drive.nomayeah.wav"),
            PathBuf::from("/Archive/2026/Bonus/03_ending.nomayeah.wav"),
            "/Music/WinterEP/",
            "2026/Bonus/",
        );

        assert_eq!(
            detect_common_directory(&[p1.as_path(), p2.as_path()]),
            Some(expected_common.to_owned())
        );
        assert_eq!(detect_common_directory(&[p1.as_path(), p3.as_path()]), None);
        assert_eq!(trailing_two_dirs(&p3), expected_trailing);
    }

    #[test]
    fn multi_format_output_display_merges_shared_stem_extensions() {
        #[cfg(windows)]
        let (outs, expected_mixed) = (
            vec![
                PathBuf::from(r"C:\Music\WinterEP\01_opening.nomayeah.wav"),
                PathBuf::from(r"C:\Music\WinterEP\01_opening.nomayeah.mp3"),
            ],
            r"Music\WinterEP\01_opening",
        );
        #[cfg(not(windows))]
        let (outs, expected_mixed) = (
            vec![
                PathBuf::from("/Music/WinterEP/01_opening.nomayeah.wav"),
                PathBuf::from("/Music/WinterEP/01_opening.nomayeah.mp3"),
            ],
            "Music/WinterEP/01_opening",
        );
        let (stem, suffix) = split_multi_output_display(&outs, true);
        assert_eq!(stem, "01_opening");
        assert_eq!(suffix, ".nomayeah.wav / .mp3");

        let (mixed_stem, mixed_suffix) = split_multi_output_display(&outs, false);
        assert_eq!(mixed_stem, expected_mixed);
        assert_eq!(mixed_suffix, ".nomayeah.wav / .mp3");
    }

    #[test]
    fn localize_warning_jp_converts_list_info_and_id3_warnings_to_japanese() {
        assert_eq!(
            localize_warning_jp(
                "RIFF LIST/INFO does not support embedded artwork; pictures will not be written"
            ),
            "WAV (LIST/INFO) はジャケットを書き込めません"
        );
        assert_eq!(
            localize_warning_jp("RIFF LIST/INFO unsupported fields: album_artist, composer"),
            "WAV (LIST/INFO) に入らない項目があります（アルバムアーティスト、作曲者）"
        );
        assert_eq!(
            localize_warning_jp("ID3v2.2 tag detected; saving will upgrade it to ID3v2.4/v2.3"),
            "ID3v2.2 タグを検出しました。書き込み時に ID3v2.4 / v2.3 へ変換されます"
        );
    }

    /// U13: the codecs' other warnings read as Japanese too, and one added later
    /// shows a Japanese notice instead of its English text.
    #[test]
    fn localize_warning_jp_never_passes_english_through() {
        let cases = [
            (
                "Skipped custom Vorbis comment key `BAD=KEY` containing invalid characters",
                "使えない文字を含む拡張タグ（BAD=KEY）は書き込みません",
            ),
            (
                "Replaced malformed RIFF id3 chunk with freshly serialized ID3v2 tag",
                "壊れていた WAV の ID3 タグを作り直しました",
            ),
            (
                "text_list_to_tags: 2 extra line(s) ignored (only 3 file(s) selected)",
                "曲名リストの行が曲より多いため、余った行は使いません",
            ),
            (
                "A brand new warning nobody translated",
                "タグの書き込みについて注意があります",
            ),
            (
                "OGG はタグなし設定のためタグを書き込みません",
                "OGG はタグなし設定のためタグを書き込みません",
            ),
        ];
        for (raw, shown) in cases {
            assert_eq!(localize_warning_jp(raw), shown);
        }
    }

    #[test]
    fn summarize_unique_changes_strictly_separates_user_edits_from_auto_c2pa_without_raw_ids() {
        // 1. Empty: no unique user edits and no unique C2PA.
        let empty_row = make_row("r0", 1, vec![], false, None, vec![]);
        let empty = summarize_unique_changes(&empty_row);
        assert_eq!(empty.user_summary, None);
        assert!(!empty.has_auto_c2pa);

        // 2. Auto C2PA only (e.g. SM-12 Row 04 with id3:GEOB): MUST have user_summary == None
        //    so no `p.edited` purple dot is painted, and MUST NOT expose `id3:GEOB`.
        let auto_only_row = make_row("r1", 2, vec![], false, None, vec!["id3:GEOB"]);
        let auto_only = summarize_unique_changes(&auto_only_row);
        assert_eq!(auto_only.user_summary, None);
        assert!(auto_only.user_details.is_empty());
        assert!(auto_only.has_auto_c2pa);
        assert!(!auto_only_row.has_user_changes());

        // 3. User edits only: user_summary populated, has_auto_c2pa == false.
        let user_only_row = make_row(
            "r2",
            3,
            vec![("title", Some("Old"), Some("New"))],
            false,
            None,
            vec![],
        );
        let user_only = summarize_unique_changes(&user_only_row);
        assert_eq!(
            user_only.user_summary.as_deref(),
            Some("タイトル  Old → New")
        );
        assert!(!user_only.has_auto_c2pa);

        // 4. Mixed user edits + auto C2PA: user_summary counts ONLY user edits (no "ほか 1 件"
        //    from C2PA, no raw identifier), while `has_auto_c2pa` tracks the neutral badge.
        let mixed_row = make_row(
            "r3",
            4,
            vec![("title", Some("Before"), Some("After"))],
            false,
            None,
            vec!["riff:C2PA", "id3:GEOB"],
        );
        let mixed = summarize_unique_changes(&mixed_row);
        assert_eq!(
            mixed.user_summary.as_deref(),
            Some("タイトル  Before → After")
        );
        assert_eq!(mixed.user_details.len(), 1);
        assert!(mixed.has_auto_c2pa);
        assert!(!mixed
            .user_summary
            .as_deref()
            .unwrap_or_default()
            .contains("C2PA"));
    }
}
