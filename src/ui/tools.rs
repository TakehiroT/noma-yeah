//! Batch tools shared by the Convert and Tag Edit workspaces (§4.6): the tool
//! panel shown in the inspector's place, the results previewed inside the table,
//! filename pattern candidates ranked by how many files they fit, and plain
//! Japanese reasons for the files a tool cannot use (A11, U13).

use std::collections::HashMap;
use std::hash::{Hash, Hasher as _};
use std::path::{Path, PathBuf};

use egui::accesskit::Role;
use egui::{pos2, vec2, Align, Align2, Layout, Response, Sense, Shape, Ui, UiBuilder, WidgetInfo};

use super::metadata_tools::field_name_jp;
use super::queue::{
    button, button_width, describe, icon_button, menu_item_button, paint_close, paint_warning,
    toggle_button, Tone,
};
use super::settings::{checkbox, parse_fullwidth_u32, section_divider, small};
use super::theme;
use crate::error::AppError;
use crate::metadata::actions::{
    diff_to_tag_patch, evaluate_actions, ActionPipelineOutput, CaseMode, FieldScope, TagAction,
    TagField, WidthMode,
};
use crate::metadata::edit::{plan_rename_from_snapshots, RenameConflictPolicy};
use crate::metadata::model::{FieldDiff, FileDiff, FileMetadataSnapshot, TagPatch, TrackMetadata};
use crate::metadata::template::{CapturePattern, Template};
use crate::selection::filename_from_path;
use crate::session::metadata::{MetadataEntry, MetadataEntryId};
use crate::session::worker::blank_wav_snapshot;
use crate::session::{
    mismatch_reason_ja, render_output_stem, text_metadata, Command, EntryId, Session, Settings,
    TrackRow,
};

/// Which workspace a tool runs in; the output-name tool differs between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Workspace {
    Convert,
    TagEdit,
}

/// One batch tool (§4.6). In Convert, "tag to file name" sets the output file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ToolKind {
    FilenameToTag,
    TextList,
    AutoNumber,
    TagToTag,
    TagToFilename,
    ReplaceClean,
}

impl ToolKind {
    pub(super) const fn title(self, workspace: Workspace) -> &'static str {
        match (self, workspace) {
            (Self::FilenameToTag, _) => "ファイル名からタグ",
            (Self::TextList, _) => "曲名リスト",
            (Self::AutoNumber, _) => "連番",
            (Self::TagToTag, _) => "タグからタグ",
            (Self::TagToFilename, Workspace::Convert) => "出力ファイル名",
            (Self::TagToFilename, Workspace::TagEdit) => "タグからファイル名",
            (Self::ReplaceClean, _) => "置換・整形",
        }
    }

    /// Whether Convert can keep this tool as a rule for tracks added later.
    pub(super) const fn can_be_rule(self) -> bool {
        !matches!(self, Self::TagToFilename)
    }
}

/// Form values and the open tool of one workspace.
#[derive(Debug)]
pub(super) struct ToolsState {
    pub active_tool: Option<ToolKind>,
    /// Tag Edit: the disk Undo history drawer.
    pub history_open: bool,
    /// Convert: keep the tool as a rule that also applies to tracks added later.
    pub as_rule: bool,
    pub fn2tag_pattern: String,
    pub fn2tag_overwrite: bool,
    pub tag2fn_pattern: String,
    pub tag2fn_conflict: RenameConflictPolicy,
    pub tag2fn_sanitize: String,
    pub tag2tag_field_idx: usize,
    pub tag2tag_custom_key: String,
    pub tag2tag_format: String,
    pub tag2tag_skip_empty: bool,
    pub textlist_pattern: String,
    pub textlist_text: String,
    pub textlist_skip_blank: bool,
    pub textlist_overwrite: bool,
    pub autonum_start: String,
    pub autonum_set_total: bool,
    pub autonum_reset_dir: bool,
    pub autonum_reset_disc: bool,
    pub autonum_disc_num: String,
    pub autonum_disc_total: String,
    pub replace_scope_idx: usize,
    pub replace_find: String,
    pub replace_with: String,
    pub replace_case_sensitive: bool,
    pub replace_use_regex: bool,
    /// Tag Edit confirm view: the detailed save options are open.
    pub save_options_open: bool,
}

impl Default for ToolsState {
    fn default() -> Self {
        Self {
            active_tool: None,
            history_open: false,
            as_rule: false,
            fn2tag_pattern: "%track% - %title%".to_owned(),
            fn2tag_overwrite: true,
            tag2fn_pattern: "$num(%track%,2) - %title%".to_owned(),
            tag2fn_conflict: RenameConflictPolicy::Error,
            tag2fn_sanitize: "_".to_owned(),
            tag2tag_field_idx: 0,
            tag2tag_custom_key: String::new(),
            tag2tag_format: "$caps(%title%)".to_owned(),
            tag2tag_skip_empty: true,
            textlist_pattern: "%title%".to_owned(),
            textlist_text: String::new(),
            textlist_skip_blank: true,
            textlist_overwrite: true,
            autonum_start: "1".to_owned(),
            autonum_set_total: true,
            autonum_reset_dir: false,
            autonum_reset_disc: false,
            autonum_disc_num: String::new(),
            autonum_disc_total: String::new(),
            replace_scope_idx: 0,
            replace_find: String::new(),
            replace_with: String::new(),
            replace_case_sensitive: false,
            replace_use_regex: false,
            save_options_open: false,
        }
    }
}

impl ToolsState {
    /// Opens `kind`, or closes it when it is already open.
    pub(super) fn toggle(&mut self, kind: ToolKind) {
        self.active_tool = if self.active_tool == Some(kind) {
            None
        } else {
            Some(kind)
        };
    }
}

const TAG_TO_TAG_FIELDS: [(&str, Option<TagField>); 15] = [
    ("タイトル (title)", Some(TagField::Title)),
    ("アーティスト (artist)", Some(TagField::Artist)),
    ("アルバム (album)", Some(TagField::Album)),
    ("アルバムアーティスト", Some(TagField::AlbumArtist)),
    ("年 / 日付 (date)", Some(TagField::Date)),
    ("ジャンル (genre)", Some(TagField::Genre)),
    ("作曲者 (composer)", Some(TagField::Composer)),
    ("コメント (comment)", Some(TagField::Comment)),
    ("著作権 (copyright)", Some(TagField::Copyright)),
    ("レーベル (publisher)", Some(TagField::Publisher)),
    ("ISRC", Some(TagField::Isrc)),
    ("エンコーダー (encoder)", Some(TagField::Encoder)),
    ("トラック番号 (track)", Some(TagField::TrackNumber)),
    ("BPM", Some(TagField::Bpm)),
    ("拡張タグ (カスタム)", None),
];

const REPLACE_SCOPES: [&str; 7] = [
    "全テキスト項目",
    "全項目 + 拡張タグ",
    "タイトルのみ",
    "アーティストのみ",
    "アルバムのみ",
    "ジャンルのみ",
    "コメントのみ",
];

fn replace_scope_from_idx(idx: usize) -> FieldScope {
    match idx {
        1 => FieldScope::AllTextAndCustom,
        2 => FieldScope::Fields(vec![TagField::Title]),
        3 => FieldScope::Fields(vec![TagField::Artist]),
        4 => FieldScope::Fields(vec![TagField::Album]),
        5 => FieldScope::Fields(vec![TagField::Genre]),
        6 => FieldScope::Fields(vec![TagField::Comment]),
        _ => FieldScope::AllTextFields,
    }
}

/// Filename patterns offered as candidates with plain-Japanese headings,
/// ranked per queue by how many files fit (v2 §2.6 #1, §4.6).
const FILENAME_PATTERNS: [(&str, &str); 8] = [
    ("番号 - 曲名", "%track% - %title%"),
    ("番号_曲名", "%track%_%title%"),
    ("番号. 曲名", "%track%. %title%"),
    ("番号 曲名", "%track% %title%"),
    ("番号 - アーティスト - 曲名", "%track% - %artist% - %title%"),
    ("番号_アーティスト_曲名", "%track%_%artist%_%title%"),
    ("アーティスト - 曲名", "%artist% - %title%"),
    (
        "フォルダー名\\番号 - 曲名",
        "%_directory%\\%track% - %title%",
    ),
];

fn filename_pattern_heading(pattern: &str) -> &'static str {
    FILENAME_PATTERNS
        .iter()
        .find_map(|&(heading, pat)| (pat == pattern).then_some(heading))
        .unwrap_or("書式候補")
}

/// Candidate patterns with the number of `paths` each one fits, most first
/// (ties keep the order above). A fit must also yield valid numbers.
#[must_use]
pub(super) fn rank_filename_patterns(paths: &[&Path]) -> Vec<(&'static str, usize)> {
    let mut ranked: Vec<(&'static str, usize)> = FILENAME_PATTERNS
        .iter()
        .map(|&(_, pattern)| {
            let fits = CapturePattern::parse(pattern).map_or(0, |compiled| {
                paths
                    .iter()
                    .filter(|path| {
                        compiled
                            .match_path(path)
                            .and_then(|c| c.into_tag_patch(&TrackMetadata::default(), true))
                            .is_ok()
                    })
                    .count()
            });
            (pattern, fits)
        })
        .collect();
    ranked.sort_by_key(|&(_, fits)| std::cmp::Reverse(fits));
    ranked
}

/// [`rank_filename_patterns`], kept in egui's memory until the files change: it matches
/// every file name against every candidate, which 1000 tracks cannot pay per frame (B9).
fn ranked_filename_patterns(ui: &Ui, paths: &[&Path]) -> Vec<(&'static str, usize)> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    paths.hash(&mut hasher);
    let key = hasher.finish();
    let id = egui::Id::unique("filename-pattern-ranking");
    let cached = ui.data(|data| data.get_temp::<(u64, Vec<(&'static str, usize)>)>(id));
    if let Some((_, ranked)) = cached.filter(|(cached_key, _)| *cached_key == key) {
        return ranked;
    }
    let ranked = rank_filename_patterns(paths);
    ui.data_mut(|data| data.insert_temp(id, (key, ranked.clone())));
    ranked
}

/// Plain-Japanese explanation of a tool that cannot run at all (bad pattern or format).
#[must_use]
pub(super) fn tool_error_ja(kind: ToolKind, error: &AppError) -> &'static str {
    match (kind, error) {
        (ToolKind::ReplaceClean, AppError::InvalidTemplate(_)) => {
            "検索文字列を読み取れません。正規表現を使う場合は、書式を確認してください。"
        }
        (_, AppError::InvalidTemplate(_)) => {
            "書式を読み取れません。%title% のような項目名と、項目間の区切り文字を確認してください。"
        }
        (_, AppError::RenameConflict { .. }) => "この書式では、使えるファイル名になりません。",
        _ => "このツールを実行できませんでした。書式と対象の曲を確認してください。",
    }
}

/// Plain-Japanese reason one file cannot be renamed (by the error code, never its text).
fn rename_reason_ja(code: &str) -> &'static str {
    match code {
        "rename_conflict" => "ほかの曲と同じ名前か、使えない名前です",
        "invalid_template" => "名前の書式を使えません",
        _ => "この名前にはできません",
    }
}

/// What the form asks the tool to do.
enum ToolRequest {
    Action(TagAction),
    Rename(String),
}

fn tool_request(kind: ToolKind, state: &ToolsState) -> Result<ToolRequest, &'static str> {
    let request = match kind {
        ToolKind::FilenameToTag => {
            if state.fn2tag_pattern.trim().is_empty() {
                return Err("書式を入力すると、プレビューが表に表示されます。");
            }
            ToolRequest::Action(TagAction::FilenameToTag {
                pattern: state.fn2tag_pattern.clone(),
                overwrite_existing: state.fn2tag_overwrite,
            })
        }
        ToolKind::TextList => {
            if state.textlist_text.trim().is_empty() {
                return Err("曲名リストを貼り付けると、プレビューが表に表示されます。");
            }
            ToolRequest::Action(TagAction::TextListToTags {
                text: state.textlist_text.clone(),
                pattern: state.textlist_pattern.clone(),
                skip_blank_lines: state.textlist_skip_blank,
                overwrite_existing: state.textlist_overwrite,
            })
        }
        ToolKind::AutoNumber => ToolRequest::Action(TagAction::AutoNumber {
            start: parse_fullwidth_u32(&state.autonum_start)
                .unwrap_or(1)
                .max(1),
            set_total: state.autonum_set_total,
            reset_per_directory: state.autonum_reset_dir,
            reset_per_disc: state.autonum_reset_disc,
            disc_number: parse_fullwidth_u32(&state.autonum_disc_num).filter(|&v| v > 0),
            disc_total: parse_fullwidth_u32(&state.autonum_disc_total).filter(|&v| v > 0),
        }),
        ToolKind::TagToTag => ToolRequest::Action(TagAction::TagToTag {
            target: match TAG_TO_TAG_FIELDS.get(state.tag2tag_field_idx) {
                Some((_, Some(field))) => field.clone(),
                _ => TagField::Custom(state.tag2tag_custom_key.clone()),
            },
            format: state.tag2tag_format.clone(),
            skip_if_empty: state.tag2tag_skip_empty,
        }),
        ToolKind::TagToFilename => {
            if state.tag2fn_pattern.trim().is_empty() {
                return Err("書式を入力すると、プレビューが表に表示されます。");
            }
            ToolRequest::Rename(state.tag2fn_pattern.clone())
        }
        ToolKind::ReplaceClean => {
            if state.replace_find.is_empty() {
                return Err("検索文字列を入力すると、プレビューが表に表示されます。");
            }
            ToolRequest::Action(TagAction::Replace {
                fields: replace_scope_from_idx(state.replace_scope_idx),
                find: state.replace_find.clone(),
                replace_with: state.replace_with.clone(),
                case_sensitive: state.replace_case_sensitive,
                use_regex: state.replace_use_regex,
            })
        }
    };
    Ok(request)
}

/// The values a tool proposes for one row; only fields it would change are set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PreviewRow {
    pub title: Option<Option<String>>,
    pub artist: Option<Option<String>>,
    pub album: Option<Option<String>>,
    pub track: Option<Option<u32>>,
    /// New file name (Tag Edit) or output name (Convert).
    pub name: Option<String>,
    /// Why the tool cannot use this row, in plain Japanese.
    pub reason: Option<String>,
    /// Every field the tool changes, so fields without a column still show (§4.6).
    pub changes: Vec<FieldDiff>,
}

/// Exposed sheet width left of the narrow tool drawer, or `None` when the
/// inspector sits beside the sheet instead of covering it.
pub(super) fn exposed_sheet_width(window_width: f32) -> Option<f32> {
    (window_width < super::RESPONSIVE_INSPECTOR_BREAKPOINT)
        .then(|| (window_width - super::narrow_inspector_width(window_width)).max(0.0))
}

/// Widths of the shared left-to-right sheet columns (`queue` and `metadata_table`
/// draw them in the same order with `SPACE_2` outer margin and `SPACE_1` gaps).
#[derive(Clone, Copy)]
pub(super) struct SheetColumnSpans {
    pub cb_w: f32,
    pub num_w: f32,
    pub play_w: f32,
    pub art_w: f32,
    pub file_w: f32,
    pub title_w: f32,
    pub artist_w: f32,
    pub album_w: f32,
}

impl SheetColumnSpans {
    /// Returns `(visible_tag_fields, file_column_hidden)` for the current window width.
    ///
    /// On wide layouts every existing column is visible. On narrow layouts where the
    /// opaque tool drawer covers `x >= exposed_right`, any column whose right edge
    /// extends past `exposed_right` is omitted from `visible_tag_fields` (or sets
    /// `file_column_hidden`) so its preview value is surfaced below the row in the
    /// exposed region instead of vanishing under the drawer (§4.6).
    pub(super) fn visible_preview_columns(self, window_width: f32) -> (Vec<&'static str>, bool) {
        let exposed = exposed_sheet_width(window_width);
        let fits = |right: f32| exposed.is_none_or(|limit| right <= limit + 0.5);
        let gap = theme::SPACE_1;
        let mut x = theme::SPACE_2 + self.cb_w + gap;
        let mut shown = Vec::with_capacity(4);

        let num_right = x + self.num_w;
        if self.num_w > 0.0 && fits(num_right) {
            shown.push("track_number");
        }
        if self.num_w > 0.0 {
            x = num_right + gap;
        }
        if self.play_w > 0.0 {
            x += self.play_w + gap;
        }
        if self.art_w > 0.0 {
            x += self.art_w + gap;
        }

        let file_right = x + self.file_w;
        let file_hidden = !fits(file_right);
        x = file_right + gap;

        for (name, width) in [
            ("title", self.title_w),
            ("artist", self.artist_w),
            ("album", self.album_w),
        ] {
            if width <= 0.0 {
                continue;
            }
            let right = x + width;
            if fits(right) {
                shown.push(name);
            }
            x = right + gap;
        }
        (shown, file_hidden)
    }
}

/// Three column widths inside the narrow exposed strip so the Japanese headings
/// (`項目`, `変更前`, `変更後`) stay uncut even at 720×560 @ 150% (`content_w = 144`).
fn narrow_preview_column_widths(content_w: f32) -> [f32; 3] {
    let gap = theme::SPACE_1;
    let inner = (content_w - 2.0 * gap).max(0.0);
    if inner < 114.0 {
        let w = (inner / 3.0).max(0.0);
        return [w, w, w];
    }
    let w0 = (inner * 0.36).max(50.0).min(inner - 78.0);
    let rest = (inner - w0).max(0.0);
    let w1 = (rest * 0.46).max(39.0).min((rest - 39.0).max(0.0));
    let w2 = (rest - w1).max(0.0);
    [w0, w1, w2]
}

fn show_preview_row(ui: &mut Ui, narrow_widths: Option<[f32; 3]>, cells: [egui::RichText; 3]) {
    match narrow_widths {
        None => {
            ui.columns(3, |cols| {
                for (col, text) in cols.iter_mut().zip(cells) {
                    theme::truncated_label(col, text);
                }
            });
        }
        Some(widths) => {
            let total_w = widths.iter().sum::<f32>() + 2.0 * theme::SPACE_1;
            ui.allocate_ui_with_layout(
                vec2(total_w, 0.0),
                Layout::left_to_right(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                    for (width, text) in widths.into_iter().zip(cells) {
                        ui.allocate_ui_with_layout(
                            vec2(width, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(width);
                                ui.set_max_width(width);
                                theme::truncated_label(ui, text);
                            },
                        );
                    }
                },
            );
        }
    }
}

/// Draws one warning/reason line below a track row (§4.6, U9).
///
/// When `under_overlay` is true and a narrow tool drawer covers the right side of
/// the sheet, the line drops the checkbox indent and wraps inside the exposed strip
/// left of the drawer so the reason never runs behind it.
pub(super) fn show_row_note_line(
    ui: &mut Ui,
    indent: f32,
    min_height: f32,
    under_overlay: bool,
    note: &str,
) {
    let p = theme::palette(ui.ctx());
    let exposed_w = under_overlay
        .then(|| exposed_sheet_width(ui.ctx().content_rect().width()))
        .flatten()
        .map(|left_width| (left_width - 2.0 * theme::SPACE_2).max(40.0));

    if let Some(content_w) = exposed_w {
        let icon_w = 16.0;
        let text_w = (content_w - icon_w - theme::SPACE_1).max(20.0);
        ui.allocate_ui_with_layout(
            vec2(content_w, 0.0),
            Layout::left_to_right(Align::Min),
            |ui| {
                if min_height > 0.0 {
                    ui.set_min_height(min_height);
                }
                ui.set_width(content_w);
                ui.set_max_width(content_w);
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                let (icon_r, _) = ui.allocate_exact_size(vec2(icon_w, 20.0), Sense::hover());
                paint_warning(ui, icon_r.center(), 6.0, p.warning);
                ui.allocate_ui_with_layout(vec2(text_w, 0.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_width(text_w);
                    ui.set_max_width(text_w);
                    ui.add(egui::Label::new(theme::text_small(note, p.warning_text)).wrap());
                });
            },
        );
    } else {
        ui.horizontal(|ui| {
            if min_height > 0.0 {
                ui.set_min_height(min_height);
            }
            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
            ui.add_space(indent);
            let (icon_r, _) = ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
            paint_warning(ui, icon_r.center(), 6.0, p.warning);
            ui.add(egui::Label::new(theme::text_small(note, p.warning_text)).wrap());
        });
    }
    ui.add_space(theme::SPACE_1);
}

/// How a hidden file/output name preview is labeled below a row when the
/// filename column runs under the narrow tool drawer (§4.6).
#[derive(Clone, Copy)]
pub(super) enum HiddenNamePreview<'a> {
    /// Tag Edit: renaming an existing file on disk has a true before/after pair.
    Rename { label: &'a str, before: &'a str },
    /// Convert: previewing a candidate output name without mislabeling the source
    /// filename as the previous output name.
    OutputCandidate { label: &'a str },
}

impl PreviewRow {
    fn between(before: &TrackMetadata, after: &TrackMetadata) -> Self {
        Self {
            title: (before.title != after.title).then(|| after.title.clone()),
            artist: (before.artist != after.artist).then(|| after.artist.clone()),
            album: (before.album != after.album).then(|| after.album.clone()),
            track: (before.track_number != after.track_number).then_some(after.track_number),
            name: None,
            reason: None,
            changes: FileDiff::compute(PathBuf::new(), before, after, Vec::new(), Vec::new())
                .field_changes,
        }
    }

    /// Changes to fields not readable in the exposed part of the track sheet (§4.6):
    /// fields without a column on wide layouts, plus any sheet column covered by the
    /// narrow tool drawer (including a proposed output/file name via `hidden_name`).
    pub(super) fn show_hidden_changes(
        &self,
        ui: &mut Ui,
        shown: &[&str],
        hidden_name: Option<HiddenNamePreview<'_>>,
        indent: f32,
    ) {
        let mut rename_row: Option<(&str, &str, &str)> = None;
        let mut candidate_row: Option<(&str, &str)> = None;
        if let (Some(kind), Some(after)) = (hidden_name, self.name.as_deref()) {
            match kind {
                HiddenNamePreview::Rename { label, before } => {
                    rename_row = Some((label, before, after));
                }
                HiddenNamePreview::OutputCandidate { label } => {
                    candidate_row = Some((label, after));
                }
            }
        }
        let field_rows: Vec<_> = self
            .changes
            .iter()
            .filter(|change| !shown.contains(&change.field.as_str()))
            .collect();
        if rename_row.is_none() && candidate_row.is_none() && field_rows.is_empty() {
            return;
        }
        let p = theme::palette(ui.ctx());
        let exposed = exposed_sheet_width(ui.ctx().content_rect().width());
        let under_overlay = exposed.is_some();
        let covers_sheet_col = rename_row.is_some()
            || candidate_row.is_some()
            || field_rows.iter().any(|change| {
                matches!(
                    change.field.as_str(),
                    "title" | "artist" | "album" | "track_number"
                )
            });
        let heading = if under_overlay && covers_sheet_col {
            "プレビュー（未適用）"
        } else {
            "ほかの項目（未適用）"
        };
        let has_diff_table = rename_row.is_some() || !field_rows.is_empty();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if !under_overlay {
                ui.add_space(indent);
            }
            ui.vertical(|ui| {
                let mut field_heading = heading;
                let narrow_widths = exposed.map(|left_width| {
                    // Keep the preview in the part of the sheet the tool panel leaves exposed.
                    let content_w = (left_width - 2.0 * theme::SPACE_2).max(0.0);
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);
                    theme::truncated_label(ui, theme::text_small(heading, p.text_primary));
                    field_heading = "項目";
                    narrow_preview_column_widths(content_w)
                });
                if !under_overlay {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                }
                if let Some((label, after)) = candidate_row {
                    theme::truncated_label(ui, theme::text_small(label, p.text_secondary));
                    theme::truncated_label(ui, theme::text_small(after, p.text_primary));
                }
                if has_diff_table {
                    show_preview_row(
                        ui,
                        narrow_widths,
                        [
                            theme::text_small(field_heading, p.text_secondary),
                            theme::text_small("変更前", p.text_secondary),
                            theme::text_small("変更後", p.text_secondary),
                        ],
                    );
                    if let Some((label, before, after)) = rename_row {
                        show_preview_row(
                            ui,
                            narrow_widths,
                            [
                                theme::text_small(label, p.text_primary),
                                theme::text_small(before, p.text_secondary),
                                theme::text_small(after, p.text_primary),
                            ],
                        );
                    }
                    for change in field_rows {
                        show_preview_row(
                            ui,
                            narrow_widths,
                            [
                                theme::text_small(field_name_jp(&change.field), p.text_primary),
                                theme::text_small(
                                    change.before.as_deref().unwrap_or("未入力"),
                                    p.text_secondary,
                                ),
                                theme::text_small(
                                    change.after.as_deref().unwrap_or("未入力"),
                                    p.text_primary,
                                ),
                            ],
                        );
                    }
                }
            });
        });
        ui.add_space(theme::SPACE_1);
    }

    /// Estimated extra height this preview adds below the 36 px main row before
    /// the row is laid out, so virtualized scrolling (`grid::show_measured_rows`)
    /// sizes the scroll range accurately while a tool is open.
    pub(super) fn estimated_extra_height(
        &self,
        shown: &[&str],
        file_hidden: bool,
        name_is_candidate: bool,
        under_overlay: bool,
        reason_under_row: bool,
    ) -> f32 {
        let mut extra = 0.0;
        let has_hidden_name = file_hidden && self.name.is_some();
        let has_candidate = has_hidden_name && name_is_candidate;
        let diff_rows = usize::from(has_hidden_name && !name_is_candidate)
            + self
                .changes
                .iter()
                .filter(|change| !shown.contains(&change.field.as_str()))
                .count();
        if has_candidate || diff_rows > 0 {
            let mut lines = usize::from(under_overlay);
            if has_candidate {
                lines += 2;
            }
            if diff_rows > 0 {
                lines += diff_rows + 1;
            }
            extra += lines as f32 * theme::LINE_HEIGHT_SMALL + theme::SPACE_1;
        }
        if reason_under_row && self.reason.is_some() {
            extra += if under_overlay { 36.0 } else { 24.0 };
        }
        extra
    }
}

/// What "適用" does with a preview.
pub(super) enum ToolApply<K> {
    /// Tag Edit: stage the evaluated results into the drafts.
    Stage(Box<ActionPipelineOutput>),
    /// Tag Edit: stage file renames.
    Renames(Vec<(K, Option<PathBuf>)>),
    /// Convert: put per-track results into each track's individual layer.
    TrackPatches(Vec<(K, TagPatch)>),
    /// Convert: keep the tool as a rule for tracks added later too.
    Rule(TagAction),
    /// Convert: set the output file name format.
    OutputName(String),
}

/// A tool's result for each row, shown in the table before "適用" (§4.6).
pub(super) struct ToolPreview<K> {
    pub rows: HashMap<K, PreviewRow>,
    pub changed: usize,
    pub skipped: usize,
    /// Guidance while the form is incomplete.
    pub hint: Option<&'static str>,
    /// Why the tool cannot run with the current form.
    pub error: Option<&'static str>,
    pub notes: Vec<String>,
    pub apply: Option<ToolApply<K>>,
}

impl<K> Default for ToolPreview<K> {
    fn default() -> Self {
        Self {
            rows: HashMap::new(),
            changed: 0,
            skipped: 0,
            hint: None,
            error: None,
            notes: Vec::new(),
            apply: None,
        }
    }
}

impl<K: Copy + Eq + Hash> ToolPreview<K> {
    fn with_hint(hint: &'static str) -> Self {
        Self {
            hint: Some(hint),
            ..Self::default()
        }
    }

    fn with_error(error: &'static str) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }

    fn push(&mut self, key: K, row: PreviewRow, changed: bool) {
        if changed {
            self.changed += 1;
        }
        if row.reason.is_some() {
            self.skipped += 1;
        }
        self.rows.insert(key, row);
    }

    #[must_use]
    pub(super) fn row(&self, key: K) -> Option<&PreviewRow> {
        self.rows.get(&key)
    }
}

fn first_reason(output: &ActionPipelineOutput, index: usize) -> Option<String> {
    output.items[index]
        .skipped_actions
        .first()
        .map(|notice| mismatch_reason_ja(notice.kind).to_owned())
}

fn list_note(output: &ActionPipelineOutput) -> Option<String> {
    (output.ignored_list_lines > 0).then(|| {
        format!(
            "曲名リストの末尾 {} 行は曲数を超えるため使用されません。",
            output.ignored_list_lines
        )
    })
}

/// Tag Edit: selected entries in display order, or every visible entry.
pub(super) fn metadata_targets<'a>(
    items: &'a [MetadataEntry],
    selected: Vec<&'a MetadataEntry>,
    visible: &[usize],
) -> Vec<&'a MetadataEntry> {
    if selected.is_empty() {
        visible.iter().map(|&idx| &items[idx]).collect()
    } else {
        selected
    }
}

/// A text-only copy of an entry's draft (tools never read artwork; staging keeps it).
fn draft_text_snapshot(entry: &MetadataEntry) -> FileMetadataSnapshot {
    FileMetadataSnapshot {
        path: entry.path.clone(),
        format: entry.format,
        revision: entry.snapshot.revision.clone(),
        audio_info: entry.snapshot.audio_info.clone(),
        metadata: text_metadata(&entry.draft),
        diagnostics: entry.snapshot.diagnostics.clone(),
    }
}

/// Tag Edit preview: the tool run over the drafts of `targets`.
pub(super) fn metadata_preview(
    targets: &[&MetadataEntry],
    kind: ToolKind,
    state: &ToolsState,
) -> ToolPreview<MetadataEntryId> {
    let request = match tool_request(kind, state) {
        Ok(request) => request,
        Err(hint) => return ToolPreview::with_hint(hint),
    };
    let snapshots: Vec<FileMetadataSnapshot> = targets
        .iter()
        .map(|entry| draft_text_snapshot(entry))
        .collect();
    match request {
        ToolRequest::Action(action) => {
            let output = match evaluate_actions(&snapshots, &[action]) {
                Ok(output) => output,
                Err(error) => return ToolPreview::with_error(tool_error_ja(kind, &error)),
            };
            let mut preview = ToolPreview::default();
            for (index, entry) in targets.iter().enumerate() {
                let item = &output.items[index];
                let mut row = PreviewRow::between(&entry.draft, &item.after);
                row.reason = first_reason(&output, index);
                preview.push(entry.id, row, !item.patch.is_empty() || item.force_rewrite);
            }
            preview.notes.extend(list_note(&output));
            if preview.changed > 0 {
                preview.apply = Some(ToolApply::Stage(Box::new(output)));
            }
            preview
        }
        ToolRequest::Rename(pattern) => {
            let plan = match plan_rename_from_snapshots(
                &snapshots,
                &pattern,
                state.tag2fn_conflict,
                &state.tag2fn_sanitize,
            ) {
                Ok(plan) => plan,
                Err(error) => return ToolPreview::with_error(tool_error_ja(kind, &error)),
            };
            let mut preview = ToolPreview::default();
            for (entry, item) in targets.iter().zip(&plan.items) {
                let renamed = !item.unchanged && item.error.is_none();
                let row = PreviewRow {
                    name: renamed.then(|| filename_from_path(&item.to)),
                    reason: item
                        .error
                        .as_ref()
                        .map(|error| rename_reason_ja(&error.code).to_owned()),
                    ..PreviewRow::default()
                };
                preview.push(entry.id, row, renamed);
            }
            if plan.conflict_count == 0 && plan.rename_count > 0 {
                preview.apply = Some(ToolApply::Renames(
                    targets
                        .iter()
                        .zip(&plan.items)
                        .map(|(entry, item)| (entry.id, (!item.unchanged).then(|| item.to.clone())))
                        .collect(),
                ));
            }
            preview
        }
    }
}

/// Convert: the editable rows a tool acts on (selected ones, else all); rules and
/// the output name always act on every row.
pub(super) fn convert_targets<'a, 'b>(
    session: &Session,
    rows: &'b [TrackRow<'a>],
    all: bool,
) -> Vec<&'b TrackRow<'a>> {
    let editable: Vec<&TrackRow<'a>> = rows
        .iter()
        .filter(|row| row.editable && row.primary.source.path.is_some())
        .collect();
    if all {
        return editable;
    }
    let selected: Vec<&TrackRow<'a>> = editable
        .iter()
        .copied()
        .filter(|row| session.selection.contains(row.id))
        .collect();
    if selected.is_empty() {
        editable
    } else {
        selected
    }
}

/// Whether a Convert tool acts on every track: rules and the output name do.
pub(super) fn convert_acts_on_all(kind: ToolKind, state: &ToolsState) -> bool {
    !kind.can_be_rule() || state.as_rule
}

/// Convert preview: the tool run over the tags each track will be written with.
pub(super) fn convert_preview(
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &Settings,
    kind: ToolKind,
    state: &ToolsState,
) -> ToolPreview<EntryId> {
    let request = match tool_request(kind, state) {
        Ok(request) => request,
        Err(hint) => return ToolPreview::with_hint(hint),
    };
    let targets = convert_targets(session, rows, convert_acts_on_all(kind, state));
    match request {
        ToolRequest::Action(action) if state.as_rule => {
            let mut rules = session.rules().to_vec();
            rules.push(action.clone());
            let new_rule = rules.len() - 1;
            let outcomes = match session.evaluate_rules(&rules) {
                Ok(outcomes) => outcomes,
                Err(error) => return ToolPreview::with_error(tool_error_ja(kind, &error)),
            };
            let mut preview = ToolPreview::default();
            for row in targets {
                let before = session.resolve_track(row, settings).values();
                let after = session
                    .resolve_track_with(row, settings, &outcomes)
                    .values();
                let mut preview_row = PreviewRow::between(&before, &after);
                preview_row.reason = outcomes
                    .get(&row.id)
                    .and_then(|outcome| {
                        outcome
                            .skipped
                            .iter()
                            .find(|notice| notice.action_index == new_rule)
                    })
                    .map(|notice| mismatch_reason_ja(notice.kind).to_owned());
                preview.push(row.id, preview_row, before != after);
            }
            preview.apply = Some(ToolApply::Rule(action));
            preview
        }
        ToolRequest::Action(action) => {
            let befores: Vec<TrackMetadata> = targets
                .iter()
                .map(|row| session.resolve_track(row, settings).values())
                .collect();
            let snapshots: Vec<FileMetadataSnapshot> = targets
                .iter()
                .zip(&befores)
                .map(|(row, before)| track_snapshot(row, before))
                .collect();
            let output = match evaluate_actions(&snapshots, &[action]) {
                Ok(output) => output,
                Err(error) => return ToolPreview::with_error(tool_error_ja(kind, &error)),
            };
            let mut preview = ToolPreview::default();
            let mut patches = Vec::new();
            for (index, (row, before)) in targets.iter().zip(&befores).enumerate() {
                let after = &output.items[index].after;
                let mut preview_row = PreviewRow::between(before, after);
                preview_row.reason = first_reason(&output, index);
                let patch = diff_to_tag_patch(before, after);
                let changed = !patch.is_empty();
                if changed {
                    patches.push((row.id, patch));
                }
                preview.push(row.id, preview_row, changed);
            }
            preview.notes.extend(list_note(&output));
            if !patches.is_empty() {
                preview.apply = Some(ToolApply::TrackPatches(patches));
            }
            preview
        }
        ToolRequest::Rename(pattern) => {
            let Ok(template) = Template::parse(&pattern) else {
                return ToolPreview::with_error(tool_error_ja(
                    kind,
                    &AppError::InvalidTemplate(String::new()),
                ));
            };
            let suffix = if settings.append_suffix {
                ".nomayeah"
            } else {
                ""
            };
            let extensions: Vec<&str> = settings.formats.iter().map(|f| f.extension()).collect();
            let mut preview = ToolPreview::default();
            for row in targets {
                let Some(path) = row.primary.source.path.as_deref() else {
                    continue;
                };
                let meta = session.resolve_track(row, settings).values();
                let preview_row = match render_output_stem(&template, &meta, path) {
                    Ok(stem) => PreviewRow {
                        name: Some(format!("{stem}{suffix}.{}", extensions.join(" / ."))),
                        ..PreviewRow::default()
                    },
                    Err(error) => PreviewRow {
                        reason: Some(error.message().to_owned()),
                        ..PreviewRow::default()
                    },
                };
                let changed = preview_row.name.is_some();
                preview.push(row.id, preview_row, changed);
            }
            if session.output_name_template() != Some(pattern.as_str()) {
                preview.apply = Some(ToolApply::OutputName(pattern));
            }
            preview
        }
    }
}

/// Convert: the session command that "適用" sends for `preview`.
pub(super) fn convert_apply_command(preview: &ToolPreview<EntryId>) -> Option<Command> {
    match preview.apply.as_ref()? {
        ToolApply::TrackPatches(patches) => Some(Command::ApplyTrackPatches(patches.clone())),
        ToolApply::Rule(rule) => Some(Command::AddRule(rule.clone())),
        ToolApply::OutputName(template) => {
            Some(Command::SetOutputNameTemplate(Some(template.clone())))
        }
        ToolApply::Stage(_) | ToolApply::Renames(_) => None,
    }
}

/// Convert: a one-click cleaning step, applied to the tool's tracks at once or kept as a rule.
pub(super) fn convert_quick_command(
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &Settings,
    as_rule: bool,
    action: TagAction,
) -> Option<Command> {
    if as_rule {
        return Some(Command::AddRule(action));
    }
    let targets = convert_targets(session, rows, false);
    let befores: Vec<TrackMetadata> = targets
        .iter()
        .map(|row| session.resolve_track(row, settings).values())
        .collect();
    let snapshots: Vec<FileMetadataSnapshot> = targets
        .iter()
        .zip(&befores)
        .map(|(row, before)| track_snapshot(row, before))
        .collect();
    let output = evaluate_actions(&snapshots, &[action]).ok()?;
    let patches: Vec<(EntryId, TagPatch)> = targets
        .iter()
        .zip(&befores)
        .zip(&output.items)
        .map(|((row, before), item)| (row.id, diff_to_tag_patch(before, &item.after)))
        .filter(|(_, patch)| !patch.is_empty())
        .collect();
    (!patches.is_empty()).then_some(Command::ApplyTrackPatches(patches))
}

/// A snapshot carrying `meta` as the tags of one Convert track (tools read only tags and path).
pub(super) fn track_snapshot(row: &TrackRow<'_>, meta: &TrackMetadata) -> FileMetadataSnapshot {
    let path = row
        .primary
        .source
        .path
        .as_deref()
        .unwrap_or_else(|| Path::new(&row.primary.source.name));
    let mut snapshot = blank_wav_snapshot(path);
    snapshot.metadata = meta.clone();
    snapshot
}

/// Height kept below the scrolling form for the result, the rule checkbox and 適用 / キャンセル.
const PANEL_FOOTER_HEIGHT: f32 = 168.0;

/// Below this much room for the form, form and footer scroll together.
const MIN_FORM_HEIGHT: f32 = 2.0 * theme::CONTROL_HEIGHT;

/// Filename candidates shown at once, best fits first.
const SHOWN_CANDIDATES: usize = 4;

/// What the user did in the tool panel this frame.
#[derive(Default)]
pub(super) struct PanelOutcome {
    pub apply: bool,
    pub close: bool,
    /// Narrow Convert overlay: user clicked 「変更…」 to choose an output folder.
    pub pick_output_dir: bool,
    /// A one-click cleaning step to apply right away (undoable, so no preview).
    pub quick: Option<(&'static str, TagAction)>,
}

/// Output destination shown inside the narrow Convert tool drawer while the track
/// sheet yields its destination bar to keep the exposed narrow preview visible.
pub(super) struct DestinationContext<'a> {
    pub output_dir: Option<&'a Path>,
    pub default_tooltip: String,
}

/// Inputs the tool panel shows besides the form itself.
pub(super) struct PanelContext<'a> {
    pub workspace: Workspace,
    pub scope_label: String,
    /// File paths for ranking filename pattern candidates.
    pub paths: Vec<&'a Path>,
    pub enabled: bool,
    pub destination: Option<DestinationContext<'a>>,
}

/// The tool panel drawn in the inspector's place (§4.6). The table shows the
/// results; the panel holds the form, a count of what changes, and 適用 / キャンセル.
pub(super) fn show_tool_panel<K: Copy + Eq + Hash>(
    ui: &mut Ui,
    kind: ToolKind,
    state: &mut ToolsState,
    preview: &ToolPreview<K>,
    context: &PanelContext<'_>,
) -> PanelOutcome {
    // Named as a dialog for assistive tech (§6.4); it stays in the Tab order of the
    // window, so the table and the execution bar remain reachable while it is open.
    let dialog = UiBuilder::new()
        .accessibility_role(Role::Dialog)
        .accessibility_label(kind.title(context.workspace));
    ui.scope_builder(dialog, |ui| {
        show_tool_panel_content(ui, kind, state, preview, context)
    })
    .inner
}

fn show_tool_panel_content<K: Copy + Eq + Hash>(
    ui: &mut Ui,
    kind: ToolKind,
    state: &mut ToolsState,
    preview: &ToolPreview<K>,
    context: &PanelContext<'_>,
) -> PanelOutcome {
    let p = theme::palette(ui.ctx());
    let mut outcome = PanelOutcome::default();
    let compact_height = ui.available_height() < 460.0;
    ui.horizontal(|ui| {
        ui.label(theme::text_heading(
            kind.title(context.workspace),
            p.text_primary,
        ));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if icon_button(ui, "ツールを閉じる", true, paint_close).clicked() {
                outcome.close = true;
            }
        });
    });
    ui.label(theme::text_body(&context.scope_label, p.text_secondary));
    if let Some(dest) = &context.destination {
        ui.add_space(theme::SPACE_1);
        if show_compact_destination_row(ui, dest, context.enabled) {
            outcome.pick_output_dir = true;
        }
    }
    if compact_height {
        compact_tool_divider(ui);
    } else {
        section_divider(ui);
    }

    // The form scrolls and the result with 適用 / キャンセル stays in view below it. The
    // footer's height is measured each frame; when too little room is left for the
    // form (720 × 560 at 150%), form and result scroll together and only the
    // 適用 / キャンセル row stays pinned, so nothing spills over the table (B1).
    let footer_id = ui.scope_id().with("tool-panel-footer");
    let footer_h = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(footer_id))
        .unwrap_or(if compact_height {
            132.0
        } else {
            PANEL_FOOTER_HEIGHT
        });
    let form_h = theme::round_down_grid((ui.available_height() - footer_h).max(0.0));
    // The thin bar stays visible, so a form cut off by a short window reads as more below.
    ui.spacing_mut().scroll = theme::scroll_style();
    let scroll = egui::ScrollArea::vertical()
        .id_salt(("tool-panel", context.workspace == Workspace::Convert))
        .auto_shrink([false, true]);
    if form_h < MIN_FORM_HEIGHT {
        let buttons_h = theme::CONTROL_HEIGHT + theme::SPACE_2;
        let area_h = theme::round_down_grid((ui.available_height() - buttons_h).max(0.0));
        let area = scroll.max_height(area_h);
        theme::show_following_focus(area, ui, |ui| {
            ui.set_width(ui.available_width());
            outcome.quick = show_form(ui, kind, state, context, compact_height);
            show_footer_result(ui, kind, state, preview, context, compact_height);
        });
        ui.add_space(theme::SPACE_2);
        show_footer_buttons(ui, preview, context, &mut outcome);
    } else {
        theme::show_following_focus(scroll.max_height(form_h), ui, |ui| {
            ui.set_width(ui.available_width());
            outcome.quick = show_form(ui, kind, state, context, compact_height);
        });
        let top = ui.cursor().top();
        show_footer_result(ui, kind, state, preview, context, compact_height);
        show_footer_buttons(ui, preview, context, &mut outcome);
        let used = ui.cursor().top() - top;
        ui.ctx().data_mut(|d| d.insert_temp(footer_id, used));
    }
    outcome
}

/// Compact 16 pt symmetric divider used only in short `< 460 pt` tool drawers (V1 720×560)
/// so the first format candidate stays completely visible above the pinned footer (§4.6).
fn compact_tool_divider(ui: &mut Ui) {
    let p = theme::palette(ui.ctx());
    let before = (theme::GAP_RELATED - ui.spacing().item_spacing.y).max(0.0);
    if before > 0.0 {
        ui.add_space(before);
    }
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    theme::hline_hair(ui, rect.x_range(), rect.center().y, p.line_hair);
    let after = (theme::GAP_RELATED - ui.spacing().item_spacing.y).max(0.0);
    if after > 0.0 {
        ui.add_space(after);
    }
}

/// Single-row output destination indicator and 「変更…」 button rendered inside the
/// narrow Convert tool drawer so the active folder and picker control stay visible
/// and clickable while the drawer covers the right side of the track sheet.
fn show_compact_destination_row(ui: &mut Ui, dest: &DestinationContext<'_>, enabled: bool) -> bool {
    let p = theme::palette(ui.ctx());
    let avail_w = ui.available_width();
    let mut picked = false;
    ui.horizontal(|ui| {
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        let prefix = ui.label(theme::text_small("出力先", p.text_tertiary));
        let change_w = button_width(ui, "変更…", Tone::Neutral);
        let reserved = prefix.rect.width() + change_w + 2.0 * theme::SPACE_2 + 4.0;
        let path_budget = (avail_w - reserved).max(48.0);

        match dest.output_dir {
            Some(dir) => {
                let full = dir.to_string_lossy().into_owned();
                let short = super::confirm::middle_ellipsis_to_width(
                    ui,
                    &full,
                    theme::font_small(),
                    path_budget,
                );
                theme::hover_text(ui.label(theme::text_small(short, p.text_primary)), &full);
            }
            None => {
                let label = "入力と同じフォルダー";
                let short = super::confirm::middle_ellipsis_to_width(
                    ui,
                    label,
                    theme::font_small(),
                    path_budget,
                );
                theme::hover_text(
                    ui.label(theme::text_small(short, p.text_secondary)),
                    &dest.default_tooltip,
                );
            }
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let change_resp = button(ui, "変更…", Tone::Neutral, enabled);
            ui.ctx().accesskit_node_builder(change_resp.id, |node| {
                node.set_label("出力先フォルダーを変更");
            });
            describe(&change_resp, "出力先のフォルダーを選びます");
            if change_resp.clicked() {
                picked = true;
            }
        });
    });
    picked
}

fn show_form(
    ui: &mut Ui,
    kind: ToolKind,
    state: &mut ToolsState,
    context: &PanelContext<'_>,
    compact_height: bool,
) -> Option<(&'static str, TagAction)> {
    let enabled = context.enabled;
    ui.spacing_mut().item_spacing.y = theme::SPACE_2;
    match kind {
        ToolKind::FilenameToTag => {
            form_filename_to_tag(ui, state, enabled, &context.paths, compact_height)
        }
        ToolKind::TextList => form_text_list(ui, state, enabled),
        ToolKind::AutoNumber => form_auto_number(ui, state, enabled),
        ToolKind::TagToTag => form_tag_to_tag(ui, state, enabled),
        ToolKind::TagToFilename => form_tag_to_filename(ui, state, enabled, context.workspace),
        ToolKind::ReplaceClean => {
            return form_replace_clean(ui, state, enabled, context.workspace);
        }
    }
    None
}

/// The result under the form: how many files change, and in Convert whether the tool
/// stays as a rule.
fn show_footer_result<K>(
    ui: &mut Ui,
    kind: ToolKind,
    state: &mut ToolsState,
    preview: &ToolPreview<K>,
    context: &PanelContext<'_>,
    compact_height: bool,
) {
    let p = theme::palette(ui.ctx());
    let enabled = context.enabled;
    if compact_height {
        compact_tool_divider(ui);
    } else {
        section_divider(ui);
    }
    ui.spacing_mut().item_spacing.y = theme::SPACE_2;
    show_result_summary(ui, kind, preview);
    if context.workspace == Workspace::Convert {
        if kind.can_be_rule() {
            checkbox(
                ui,
                &mut state.as_rule,
                Some(theme::text_small(
                    "あとから追加する曲にも適用する",
                    p.text_primary,
                )),
                enabled,
            );
        } else {
            small(
                ui,
                "出力ファイル名の書式は、あとから追加した曲にも使います。",
                p.text_secondary,
            );
        }
    }
}

/// プレビューを適用 (single `Tone::Primary` while tool is open; v2 §2.6 #4, AC10) and キャンセル,
/// always in view at the bottom of the panel (§4.6).
fn show_footer_buttons<K>(
    ui: &mut Ui,
    preview: &ToolPreview<K>,
    context: &PanelContext<'_>,
    outcome: &mut PanelOutcome,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        let can_apply = context.enabled && preview.apply.is_some();
        let apply_resp = button(ui, "プレビューを適用", Tone::Primary, can_apply);
        if !can_apply {
            let reason = if !context.enabled {
                "処理が完了するまで適用できません"
            } else if preview.error.is_some() {
                "書式のエラーを修正すると適用できます"
            } else if preview.hint.is_some() {
                "入力内容を記入すると適用できます"
            } else {
                "変更される曲がないため適用できません"
            };
            describe(&apply_resp, reason);
            theme::hover_text(apply_resp, reason);
        } else if apply_resp.clicked() {
            outcome.apply = true;
        }
        if button(ui, "キャンセル", Tone::Neutral, true).clicked() {
            outcome.close = true;
        }
    });
}

fn show_result_summary<K>(ui: &mut Ui, kind: ToolKind, preview: &ToolPreview<K>) {
    let p = theme::palette(ui.ctx());
    if let Some(error) = preview.error {
        small(ui, error, p.danger);
        return;
    }
    if let Some(hint) = preview.hint {
        small(ui, hint, p.text_secondary);
        return;
    }
    let changed_label = if kind == ToolKind::TagToFilename {
        "名前が変わる曲"
    } else {
        "変わる曲"
    };
    let mut summary = format!("{changed_label} {}", preview.changed);
    if preview.skipped > 0 {
        summary.push_str(&format!("、当てはまらない曲 {}", preview.skipped));
    }
    ui.label(theme::text_body(summary, p.text_primary));
    if preview.skipped > 0 {
        small(
            ui,
            "当てはまらない理由は、表の各行に出ます。",
            p.text_secondary,
        );
    }
    for note in &preview.notes {
        small(ui, note, p.warning_text);
    }
}

fn labeled_text(
    ui: &mut Ui,
    label: &str,
    value: &mut String,
    hint: &str,
    enabled: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        let label_id = ui.label(theme::text_small(label, p.text_secondary)).id;
        ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(value)
                .desired_width(f32::INFINITY)
                .min_size(vec2(0.0, theme::CONTROL_HEIGHT))
                .align(Align2::LEFT_CENTER)
                .hint_text(hint),
        )
        .labelled_by(label_id)
    })
    .inner
}

fn chips(ui: &mut Ui, label: &str, chips: &[(&str, &str)], target: &mut String, enabled: bool) {
    let p = theme::palette(ui.ctx());
    ui.label(theme::text_small(label, p.text_secondary));
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(theme::SPACE_1, theme::SPACE_1);
        for &(caption, pattern) in chips {
            let resp = button(ui, caption, Tone::Neutral, enabled);
            let tip = format!("書式: {pattern}");
            describe(&resp, &tip);
            let resp = theme::hover_text(resp, tip);
            if resp.clicked() {
                pattern.clone_into(target);
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn filename_candidate_button(
    ui: &mut Ui,
    heading: &str,
    pattern: &str,
    fits: usize,
    total: usize,
    selected: bool,
    enabled: bool,
    compact_height: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let width = theme::round_down_grid(ui.available_width()).max(theme::CONTROL_HEIGHT);
    // v3 §3.5: 8 pt top/bottom padding + 14 px heading + 12 px pattern = 56 pt (4 px grid).
    // On compact short drawers (V1 720×560), 48 pt keeps candidate #1 unclipped above the footer.
    let height = if compact_height { 48.0 } else { 56.0 };
    let pad_y = if compact_height {
        theme::GAP_INLINE
    } else {
        theme::GAP_RELATED
    };
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
        let a11y = format!("{heading}（{pattern}） {fits} / {total} 曲に一致");
        response.widget_info(|| {
            WidgetInfo::selected(Role::Button, ui.is_enabled(), selected, a11y.clone())
        });
        let tip = if ui.is_enabled() {
            a11y.as_str()
        } else {
            "処理中は書式候補を変更できません"
        };
        describe(&response, tip);

        let (fill, stroke) = if !ui.is_enabled() {
            (
                p.bg_surface,
                egui::Stroke::new(theme::hair(ui.ctx()), p.line_hair),
            )
        } else if selected {
            (
                p.bg_raised,
                egui::Stroke::new(theme::STROKE_FOCUS, p.signal),
            )
        } else if response.hovered() {
            (
                p.bg_raised,
                egui::Stroke::new(theme::hair(ui.ctx()), p.signal),
            )
        } else {
            (
                p.bg_surface,
                egui::Stroke::new(theme::hair(ui.ctx()), p.line_control),
            )
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );

        let pad_x = theme::SPACE_2;
        let count_text = format!("{fits} / {total} 曲に一致");
        let count_color = if !ui.is_enabled() {
            p.text_disabled
        } else if fits == total && total > 0 {
            p.signal
        } else {
            p.text_secondary
        };
        let count_galley = painter.layout_no_wrap(count_text, theme::font_num_small(), count_color);
        let heading_color = if !ui.is_enabled() {
            p.text_disabled
        } else {
            p.text_primary
        };
        let heading_max_w =
            (rect.width() - 2.0 * pad_x - count_galley.size().x - theme::SPACE_2).max(24.0);
        let mut heading_job = egui::text::LayoutJob::single_section(
            heading.to_owned(),
            egui::TextFormat::simple(
                if selected {
                    theme::font_emphasis()
                } else {
                    theme::font_body()
                },
                heading_color,
            ),
        );
        heading_job.wrap.max_width = heading_max_w;
        heading_job.wrap.max_rows = 1;
        heading_job.wrap.break_anywhere = true;
        heading_job.wrap.overflow_character = Some('…');
        let heading_galley = painter.layout_job(heading_job);

        let pat_color = if !ui.is_enabled() {
            p.text_disabled
        } else {
            p.text_tertiary
        };
        let mut pat_job = egui::text::LayoutJob::single_section(
            pattern.to_owned(),
            egui::TextFormat::simple(theme::font_small(), pat_color),
        );
        pat_job.wrap.max_width = (rect.width() - 2.0 * pad_x).max(24.0);
        pat_job.wrap.max_rows = 1;
        pat_job.wrap.break_anywhere = true;
        pat_job.wrap.overflow_character = Some('…');
        let pat_galley = painter.layout_job(pat_job);

        let clipped = painter.with_clip_rect(rect.shrink2(vec2(2.0, 1.0)));
        let top_y = rect.top() + pad_y;
        let bot_y = rect.bottom() - pad_y - pat_galley.size().y;
        clipped.galley(
            pos2(rect.left() + pad_x, top_y),
            heading_galley,
            heading_color,
        );
        clipped.galley(
            pos2(rect.right() - pad_x - count_galley.size().x, top_y + 1.0),
            count_galley,
            count_color,
        );
        clipped.galley(pos2(rect.left() + pad_x, bot_y), pat_galley, pat_color);

        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, a11y)
    })
    .inner
}

fn form_filename_to_tag(
    ui: &mut Ui,
    state: &mut ToolsState,
    enabled: bool,
    paths: &[&Path],
    compact_height: bool,
) {
    let p = theme::palette(ui.ctx());
    labeled_text(
        ui,
        "書式",
        &mut state.fn2tag_pattern,
        "%track% - %title%",
        enabled,
    );
    if !compact_height {
        ui.add_space(theme::GAP_RELATED);
    }
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        ui.label(theme::text_small(
            "書式の候補（合う曲の多い順）",
            p.text_secondary,
        ));
        let total = paths.len();
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::GAP_RELATED;
            for (pattern, fits) in ranked_filename_patterns(ui, paths)
                .into_iter()
                .take(SHOWN_CANDIDATES)
            {
                let heading = filename_pattern_heading(pattern);
                let selected = state.fn2tag_pattern == pattern;
                if filename_candidate_button(
                    ui,
                    heading,
                    pattern,
                    fits,
                    total,
                    selected,
                    enabled,
                    compact_height,
                )
                .clicked()
                {
                    pattern.clone_into(&mut state.fn2tag_pattern);
                }
            }
        });
    });
    ui.spacing_mut().item_spacing.y = theme::SPACE_2;
    // Below the candidates, so a short window shows them first (§4.6).
    checkbox(
        ui,
        &mut state.fn2tag_overwrite,
        Some(theme::text_small("既存のタグも上書きする", p.text_primary)),
        enabled,
    );
}

fn form_text_list(ui: &mut Ui, state: &mut ToolsState, enabled: bool) {
    let p = theme::palette(ui.ctx());
    labeled_text(
        ui,
        "行の書式",
        &mut state.textlist_pattern,
        "%title%",
        enabled,
    );
    chips(
        ui,
        "書式の例",
        &[
            ("曲名のみ", "%title%"),
            ("番号. 曲名", "%track%. %title%"),
            ("番号 - 曲名", "%track% - %title%"),
            ("アーティスト - 曲名", "%artist% - %title%"),
        ],
        &mut state.textlist_pattern,
        enabled,
    );
    let list_label = ui
        .label(theme::text_small(
            "曲名リスト（1 行に 1 曲。上の曲から順に入ります）",
            p.text_secondary,
        ))
        .id;
    theme::with_grid_line_height(ui, |ui| {
        ui.add_enabled(
            enabled,
            // Five 20 px rows + 12 px vertical padding = 112 px; every additional row adds 20 px (B3).
            egui::TextEdit::multiline(&mut state.textlist_text)
                .desired_rows(5)
                .desired_width(f32::INFINITY)
                .min_size(vec2(0.0, 112.0))
                .hint_text("Opening\nMain Theme\nEnding"),
        )
    })
    .labelled_by(list_label);
    checkbox(
        ui,
        &mut state.textlist_skip_blank,
        Some(theme::text_small("空行をスキップする", p.text_primary)),
        enabled,
    );
    checkbox(
        ui,
        &mut state.textlist_overwrite,
        Some(theme::text_small("既存のタグも上書きする", p.text_primary)),
        enabled,
    );
}

fn form_auto_number(ui: &mut Ui, state: &mut ToolsState, enabled: bool) {
    let p = theme::palette(ui.ctx());
    labeled_text(ui, "開始番号", &mut state.autonum_start, "1", enabled);
    checkbox(
        ui,
        &mut state.autonum_set_total,
        Some(theme::text_small("総トラック数も入れる", p.text_primary)),
        enabled,
    );
    checkbox(
        ui,
        &mut state.autonum_reset_dir,
        Some(theme::text_small("フォルダーごとに 1 から", p.text_primary)),
        enabled,
    );
    checkbox(
        ui,
        &mut state.autonum_reset_disc,
        Some(theme::text_small("ディスクごとに 1 から", p.text_primary)),
        enabled,
    );
    labeled_text(
        ui,
        "ディスク番号（任意）",
        &mut state.autonum_disc_num,
        "1",
        enabled,
    );
    labeled_text(
        ui,
        "総ディスク数（任意）",
        &mut state.autonum_disc_total,
        "2",
        enabled,
    );
}

fn form_tag_to_tag(ui: &mut Ui, state: &mut ToolsState, enabled: bool) {
    let p = theme::palette(ui.ctx());
    let field_label = ui
        .label(theme::text_small("変更する項目", p.text_secondary))
        .id;
    let current = TAG_TO_TAG_FIELDS
        .get(state.tag2tag_field_idx)
        .map_or("タイトル", |(name, _)| *name);
    ui.add_enabled_ui(enabled, |ui| {
        let popup_h = theme::round_down_grid(
            (ui.ctx().content_rect().bottom()
                - ui.cursor().top()
                - theme::CONTROL_HEIGHT
                - theme::SPACE_4)
                .clamp(96.0, 200.0),
        );
        theme::combo_box("tag2tag-target-field")
            .width(ui.available_width())
            .height(popup_h)
            .selected_text(current)
            .show_ui(ui, |ui| {
                for (idx, (name, _)) in TAG_TO_TAG_FIELDS.iter().enumerate() {
                    ui.selectable_value(&mut state.tag2tag_field_idx, idx, *name);
                }
            })
            .response
            .labelled_by(field_label);
    });
    let is_custom = TAG_TO_TAG_FIELDS
        .get(state.tag2tag_field_idx)
        .is_some_and(|(_, field)| field.is_none());
    if is_custom {
        labeled_text(
            ui,
            "拡張タグの名前",
            &mut state.tag2tag_custom_key,
            "MOOD",
            enabled,
        );
    }
    labeled_text(
        ui,
        "書式",
        &mut state.tag2tag_format,
        "Mastered %year%",
        enabled,
    );
    chips(
        ui,
        "書式の例",
        &[
            ("先頭を大文字", "$caps(%title%)"),
            ("前後空白を除去", "$trim(%artist%)"),
            ("年を付与", "Mastered %year%"),
            ("アルバムアーティスト優先", "$if2(%albumartist%,%artist%)"),
        ],
        &mut state.tag2tag_format,
        enabled,
    );
    checkbox(
        ui,
        &mut state.tag2tag_skip_empty,
        Some(theme::text_small("結果が空なら変えない", p.text_primary)),
        enabled,
    );
}

fn form_tag_to_filename(ui: &mut Ui, state: &mut ToolsState, enabled: bool, workspace: Workspace) {
    let p = theme::palette(ui.ctx());
    labeled_text(
        ui,
        "書式",
        &mut state.tag2fn_pattern,
        "$num(%track%,2) - %title%",
        enabled,
    );
    chips(
        ui,
        "書式の例",
        &[
            ("01 - 曲名", "$num(%track%,2) - %title%"),
            (
                "01 - アーティスト - 曲名",
                "$num(%track%,2) - %artist% - %title%",
            ),
            ("アーティスト - 曲名", "%artist% - %title%"),
        ],
        &mut state.tag2fn_pattern,
        enabled,
    );
    if workspace == Workspace::Convert {
        small(
            ui,
            "同じ名前になる曲には (2) のような番号を付けます。",
            p.text_secondary,
        );
        return;
    }
    let policy_label = ui
        .label(theme::text_small("名前が重なったとき", p.text_secondary))
        .id;
    ui.add_enabled_ui(enabled, |ui| {
        let popup_h = theme::round_down_grid(
            (ui.ctx().content_rect().bottom()
                - ui.cursor().top()
                - theme::CONTROL_HEIGHT
                - theme::SPACE_4)
                .clamp(96.0, 200.0),
        );
        theme::combo_box("rename-conflict-policy")
            .width(ui.available_width())
            .height(popup_h)
            .selected_text(match state.tag2fn_conflict {
                RenameConflictPolicy::Error => "変更せず通知する",
                RenameConflictPolicy::Number => "(2) のような番号を付ける",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut state.tag2fn_conflict,
                    RenameConflictPolicy::Error,
                    "変更せず通知する",
                );
                ui.selectable_value(
                    &mut state.tag2fn_conflict,
                    RenameConflictPolicy::Number,
                    "(2) のような番号を付ける",
                );
            })
            .response
            .labelled_by(policy_label);
    });
    labeled_text(
        ui,
        "ファイル名に使えない文字の置換先",
        &mut state.tag2fn_sanitize,
        "_",
        enabled,
    );
}

fn form_replace_clean(
    ui: &mut Ui,
    state: &mut ToolsState,
    enabled: bool,
    workspace: Workspace,
) -> Option<(&'static str, TagAction)> {
    let p = theme::palette(ui.ctx());
    let scope_label = ui
        .label(theme::text_small("置換の対象", p.text_secondary))
        .id;
    let current = REPLACE_SCOPES
        .get(state.replace_scope_idx)
        .copied()
        .unwrap_or("全テキスト項目");
    ui.add_enabled_ui(enabled, |ui| {
        let popup_h = theme::round_down_grid(
            (ui.ctx().content_rect().bottom()
                - ui.cursor().top()
                - theme::CONTROL_HEIGHT
                - theme::SPACE_4)
                .clamp(96.0, 200.0),
        );
        theme::combo_box("replace-scope")
            .width(ui.available_width())
            .height(popup_h)
            .selected_text(current)
            .show_ui(ui, |ui| {
                for (idx, name) in REPLACE_SCOPES.iter().enumerate() {
                    ui.selectable_value(&mut state.replace_scope_idx, idx, *name);
                }
            })
            .response
            .labelled_by(scope_label);
    });
    labeled_text(ui, "検索", &mut state.replace_find, "検索文字列", enabled);
    labeled_text(
        ui,
        "置換後",
        &mut state.replace_with,
        "置換後の文字列",
        enabled,
    );
    checkbox(
        ui,
        &mut state.replace_case_sensitive,
        Some(theme::text_small(
            "大文字と小文字を区別する",
            p.text_primary,
        )),
        enabled,
    );
    checkbox(
        ui,
        &mut state.replace_use_regex,
        Some(theme::text_small("正規表現を使う", p.text_primary)),
        enabled,
    );

    section_divider(ui);
    ui.label(theme::text_small(
        "一括整形（クリックですぐ適用されますが、元に戻せます）",
        p.text_secondary,
    ));
    let mut quick = None;
    let mut steps: Vec<(&'static str, TagAction)> = vec![
        (
            "前後空白トリム",
            TagAction::TrimWhitespace {
                fields: FieldScope::AllTextFields,
                collapse_internal_spaces: false,
            },
        ),
        (
            "連続空白を圧縮",
            TagAction::TrimWhitespace {
                fields: FieldScope::AllTextFields,
                collapse_internal_spaces: true,
            },
        ),
        (
            "全角英数 → 半角",
            TagAction::WidthNormalize {
                fields: FieldScope::AllTextFields,
                mode: WidthMode::FullwidthToHalfwidthAscii,
            },
        ),
        (
            "半角カナ → 全角",
            TagAction::WidthNormalize {
                fields: FieldScope::AllTextFields,
                mode: WidthMode::HalfwidthKatakanaToFullwidth,
            },
        ),
        (
            "タイトルケース",
            TagAction::CaseConvert {
                fields: FieldScope::AllTextFields,
                mode: CaseMode::Title,
            },
        ),
    ];
    if workspace == Workspace::TagEdit {
        // Container steps change how files are written, which only direct editing does.
        steps.extend([
            ("WAV id3 / LIST 同期", TagAction::SyncWavTags),
            ("C2PA 一括除去", TagAction::StripC2pa),
            ("MP3 ID3v1 除去", TagAction::StripId3v1),
        ]);
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(theme::SPACE_1, theme::SPACE_1);
        for (label, action) in steps {
            if button(ui, label, Tone::Neutral, enabled).clicked() {
                quick = Some((label, action));
            }
        }
    });
    quick
}

/// Toolbar entries that open tools: `visible` as buttons, `more` in a menu (§4.2).
pub(super) fn tool_buttons(
    ui: &mut Ui,
    state: &mut ToolsState,
    workspace: Workspace,
    visible: &[ToolKind],
    more: &[(ToolKind, &str)],
    more_label: &str,
    enabled: bool,
) {
    let disabled_reason = "処理中は一括ツールを使えません";
    for &kind in visible {
        let label = format!("{}…", kind.title(workspace));
        let open = state.active_tool == Some(kind);
        let resp = toggle_button(ui, &label, open, enabled);
        if !enabled {
            describe(&resp, disabled_reason);
            theme::hover_text(resp, disabled_reason);
        } else if resp.clicked() {
            state.toggle(kind);
        }
    }
    if more.is_empty() {
        return;
    }
    let open = more
        .iter()
        .any(|(kind, _)| state.active_tool == Some(*kind));
    let menu = toggle_button(ui, more_label, open, enabled);
    let menu = if !enabled {
        describe(&menu, disabled_reason);
        theme::hover_text(menu, disabled_reason)
    } else {
        menu
    };
    egui::Popup::menu(&menu).show(|ui| {
        ui.set_min_width(200.0);
        for &(kind, shortcut) in more {
            let label = if shortcut.is_empty() {
                format!("{}…", kind.title(workspace))
            } else {
                format!("{}…（{shortcut}）", kind.title(workspace))
            };
            if menu_item_button(ui, &label, enabled).clicked() {
                state.active_tool = Some(kind);
            }
        }
    });
}

/// Dotted underline marking a value a tool proposes but has not applied (§4.6).
pub(super) fn paint_proposed_underline(ui: &Ui, left: f32, right: f32, y: f32) {
    let p = theme::palette(ui.ctx());
    ui.painter().extend(Shape::dotted_line(
        &[pos2(left, y), pos2(right.max(left), y)],
        p.signal,
        theme::SPACE_1 - 1.0,
        theme::hair(ui.ctx()),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::template::MismatchKind;

    #[test]
    fn filename_candidates_rank_the_underscore_pattern_first_for_underscored_names() {
        let names = ["01_opening.wav", "02_night drive.wav", "03_ending.wav"];
        let paths: Vec<PathBuf> = names.iter().map(|n| Path::new("C:/m").join(n)).collect();
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();

        let ranked = rank_filename_patterns(&refs);

        assert_eq!(ranked[0], ("%track%_%title%", 3));
        assert_eq!(ranked.iter().filter(|(_, n)| *n == 3).count(), 1);
        assert!(ranked.contains(&("%track% - %title%", 0)));
        assert!(ranked.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    /// A11: every reason a tool can give for a file is plain Japanese, never the
    /// English detail the library keeps for MCP.
    #[test]
    fn a11_every_mismatch_reason_reads_as_japanese() {
        let kinds = [
            MismatchKind::FileName,
            MismatchKind::Directory,
            MismatchKind::MissingDirectory,
            MismatchKind::Encoding,
            MismatchKind::NotANumber,
            MismatchKind::MissingLine,
            MismatchKind::Line,
            MismatchKind::EmptyKey,
            MismatchKind::Other,
        ];
        let errors = [
            AppError::InvalidTemplate("unknown placeholder `%foo%`".into()),
            AppError::RenameConflict {
                path: PathBuf::from("a.wav"),
                detail: "rendered filename stem is empty after sanitization".into(),
            },
            AppError::Metadata("boom".into()),
        ];
        let mut texts: Vec<&str> = kinds.iter().map(|&k| mismatch_reason_ja(k)).collect();
        for kind in [ToolKind::FilenameToTag, ToolKind::ReplaceClean] {
            texts.extend(errors.iter().map(|e| tool_error_ja(kind, e)));
        }
        texts.extend(["rename_conflict", "invalid_template", "io_error"].map(rename_reason_ja));
        for text in texts {
            assert!(!has_english_words(text), "English leaked: {text}");
        }
    }

    /// Runs of three or more ASCII letters, outside `%placeholder%` tokens, count as English.
    fn has_english_words(text: &str) -> bool {
        let without_tokens: String = text.split('%').step_by(2).collect();
        let mut run = 0;
        for ch in without_tokens.chars() {
            run = if ch.is_ascii_alphabetic() { run + 1 } else { 0 };
            if run >= 3 {
                return true;
            }
        }
        false
    }

    #[test]
    fn a11_a_filename_that_misses_the_pattern_gets_a_japanese_reason_and_a_bad_number_too() {
        let snapshots: Vec<FileMetadataSnapshot> = ["C:/m/readme.wav", "C:/m/Intro - Song.wav"]
            .iter()
            .map(|p| blank_wav_snapshot(Path::new(p)))
            .collect();
        let output = evaluate_actions(
            &snapshots,
            &[TagAction::FilenameToTag {
                pattern: "%track% - %title%".to_owned(),
                overwrite_existing: true,
            }],
        )
        .unwrap();

        assert_eq!(
            first_reason(&output, 0).as_deref(),
            Some("ファイル名が書式に合いません")
        );
        assert_eq!(
            first_reason(&output, 1).as_deref(),
            Some("番号の部分が数字ではありません")
        );
    }
}
