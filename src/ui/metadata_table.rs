//! The Tag Edit track sheet: the same table as Convert's (one row per file,
//! hairlines, the header on `bg.base`, a `⋯` row menu and a failure line under
//! the row), with its toolbar and filter row, sorting, multi-select and inline
//! editing (design doc §3 原則 3, §4.2, §4.4, §5.6).

use std::collections::HashMap;

use egui::accesskit::Role;
use egui::{
    pos2, vec2, Align, Align2, Color32, Frame, Key, Layout, Margin, Rect, Sense, Stroke, Ui,
    UiBuilder, WidgetInfo,
};

use super::grid::{self, GridKey, GridState};
use super::keyboard::{self, Region};
use super::metadata_inspector::ArtworkTextureCache;
use super::playback_bar::{row_play_button_with_verb, PlayVerb, RowPlayState};
use super::queue::{
    add_end_air, button, button_width, cell_focus_ring, describe, header_label,
    icon_button_with_sense, icon_text_button, icon_text_button_width, icon_text_toggle_button,
    menu_item_button, name_column_widths, paint_check, paint_clear, paint_cross, paint_filter,
    paint_folder, paint_history, paint_image, paint_menu_dots, paint_plus, paint_warning,
    set_cell_column, sheet_cell, stamp, toggle_button, CellLook, StampState, Tone,
    FORMAT_STAMP_WIDTH, HEADER_ROW_LABEL, TAG_ADJUST_PLAY_COL_MIN_WIDTH,
};
use super::settings::{checkbox, checkbox_with_sense, parse_fullwidth_u32};
use super::theme;
use super::tools::{
    exposed_sheet_width, show_row_note_line, tool_buttons, HiddenNamePreview, PreviewRow,
    SheetColumnSpans, ToolKind, ToolPreview, ToolsState, Workspace,
};
use super::Action;
use crate::metadata::model::{AudioFormat, FieldPatch, TagPatch};
use crate::selection::filename_from_path;
use crate::session::metadata::{
    MetadataCommand, MetadataEditSettings, MetadataEntry, MetadataEntryId, MetadataEntryStatus,
    MetadataFilter, MetadataSession, SortColumn,
};
use crate::session::playback::{
    PlaybackCommand, PlaybackSession, PlaybackTrackKey, PlaybackTrackRequest,
};

/// Builds a simple-playback request for a Tag Edit entry (WAV / MP3 / OGG / FLAC).
pub(super) fn metadata_track_playback_request(entry: &MetadataEntry) -> PlaybackTrackRequest {
    PlaybackTrackRequest::MetadataTrack {
        entry_id: entry.id,
        path: entry.path.clone(),
        file_name: entry.file_name.clone(),
        format: entry.format,
    }
}

/// The toolbar names four tools from this sheet width, the primary tool (`ファイル名からタグ…`)
/// directly from [`TOOLBAR_ONE_TOOL_WIDTH`] (default 1120×760 has sheet_w ≈ 799 pt; v3 §3.5, S1),
/// and below that folds them into one menu.
const TOOLBAR_FULL_WIDTH: f32 = 1360.0;
const TOOLBAR_FULL_HISTORY_WIDTH: f32 = 960.0;
const TOOLBAR_ONE_TOOL_WIDTH: f32 = 760.0;
/// Below these sheet widths the toolbar wraps to a second row instead of overlapping (B1).
const TOOLBAR_WRAP_WIDTH: f32 = 760.0;
const TOOLBAR_WRAP_WIDTH_OPEN: f32 = 820.0;
/// Below this sheet width the status column narrows.
const NARROW_SHEET_WIDTH: f32 = 560.0;
/// One line under a row: a failure reason (§5.6 U9).
const NOTE_HEIGHT: f32 = 24.0;

/// Which table cell column supports inline editing (§4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineColumn {
    Track,
    Title,
    Artist,
    Album,
}

impl InlineColumn {
    const fn label(self) -> &'static str {
        match self {
            Self::Track => "トラック番号",
            Self::Title => "タイトル",
            Self::Artist => "アーティスト",
            Self::Album => "アルバム",
        }
    }
}

/// Active inline cell editor state.
#[derive(Debug, Clone)]
pub(super) struct InlineCellEdit {
    pub entry_id: MetadataEntryId,
    pub column: InlineColumn,
    pub buffer: String,
    pub just_started: bool,
}

/// Transient UI state for the Tag Edit sheet, its toolbar and its filter row.
#[derive(Default)]
pub(super) struct TableState {
    pub inline_edit: Option<InlineCellEdit>,
    pub focus_search_requested: bool,
    /// The filter row is open under the toolbar (「絞り込み」, Ctrl+F; §4.2).
    pub filter_open: bool,
    /// The keyboard cell cursor (§6.3).
    pub grid: GridState<MetadataEntryId>,
    /// Measured row heights, so only the rows in view are laid out (B9).
    row_heights: HashMap<MetadataEntryId, f32>,
    heights_key: Option<(u32, bool, bool, bool)>,
}

impl TableState {
    pub(super) fn start_inline_edit(&mut self, entry: &MetadataEntry, column: InlineColumn) {
        let initial = match column {
            InlineColumn::Track => entry
                .draft
                .track_number
                .map(|n| n.to_string())
                .unwrap_or_default(),
            InlineColumn::Title => entry.draft.title.clone().unwrap_or_default(),
            InlineColumn::Artist => entry.draft.artist.clone().unwrap_or_default(),
            InlineColumn::Album => entry.draft.album.clone().unwrap_or_default(),
        };
        self.inline_edit = Some(InlineCellEdit {
            entry_id: entry.id,
            column,
            buffer: initial,
            just_started: true,
        });
    }

    pub(super) fn cancel_inline_edit(&mut self) {
        self.inline_edit = None;
    }

    /// The filter row shows while it is open or while it filters anything.
    pub(super) fn filter_shown(&self, filter: &MetadataFilter) -> bool {
        self.filter_open || filter.is_active()
    }
}

/// The toolbar above the sheet, in Convert's 40 px frame (§4.2): adding files and
/// folders, the tools, the save history and the filter, with the track count at
/// the right. Narrow windows fold the tools into one menu and add 「編集」; a
/// sheet too narrow for one row (720 px at 150%) wraps it rather than overlap (B1).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_toolbar(
    ui: &mut Ui,
    session: &MetadataSession,
    table: &mut TableState,
    tools: &mut ToolsState,
    narrow_inspector_open: &mut bool,
    wide: bool,
    visible_count: usize,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let sheet_w = ui.available_width();
    let rect = keyboard::region(ui, Region::Tools, |ui| {
        Frame::new()
            .fill(p.bg_surface)
            .inner_margin(Margin::symmetric(
                theme::SPACE_3 as i8,
                theme::SPACE_1 as i8,
            ))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let wrap_at = if !wide && *narrow_inspector_open {
                    TOOLBAR_WRAP_WIDTH_OPEN
                } else {
                    TOOLBAR_WRAP_WIDTH
                };
                if sheet_w < wrap_at {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(theme::GAP_RELATED, theme::GAP_INLINE);
                        toolbar_buttons(ui, session, table, tools, wide, sheet_w, true, actions);
                        toolbar_count(ui, session, visible_count);
                        narrow_toggle(ui, wide, narrow_inspector_open);
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                        if wide
                            && (TOOLBAR_ONE_TOOL_WIDTH..TOOLBAR_FULL_HISTORY_WIDTH)
                                .contains(&sheet_w)
                        {
                            // Compact 8 px side padding on default 1120×760 keeps all 7 buttons
                            // (including direct 「ファイル名からタグ…」 + 2 group dividers + count)
                            // cleanly on one 40 pt row (v3 §3.5, S1, SM-02 788×576).
                            ui.spacing_mut().button_padding.x = theme::SPACE_2;
                        }
                        toolbar_buttons(ui, session, table, tools, wide, sheet_w, false, actions);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                            narrow_toggle(ui, wide, narrow_inspector_open);
                            toolbar_count(ui, session, visible_count);
                        });
                    });
                }
            })
            .response
            .rect
    });
    theme::hline_hair(ui, rect.x_range(), rect.bottom(), p.line_hair);
}

/// Crisp vertical 1 px hairline divider centered inside a `GAP_GROUP` (16 pt) gap
/// between toolbar action groups (8 pt item_spacing on each side; v3 §3.5).
fn toolbar_group_divider(ui: &mut Ui) {
    let p = theme::palette(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(0.0, theme::CONTROL_HEIGHT), Sense::hover());
    let cy = rect.center().y;
    theme::vline_hair(
        ui,
        rect.center().x,
        egui::Rangef::new(cy - 10.0, cy + 10.0),
        p.line_hair,
    );
}

/// Inserts [`toolbar_group_divider`] on single-row toolbars unconditionally, and on wrapped narrow
/// toolbars whenever the first button of the next group stays on the same row (v3 §3.5, S2).
fn toolbar_group_divider_if_same_row(ui: &mut Ui, next_btn_w: f32, wrapped: bool) {
    if !wrapped || ui.available_rect_before_wrap().width() >= theme::GAP_RELATED + next_btn_w + 1.0
    {
        toolbar_group_divider(ui);
    }
}

/// The toolbar's buttons, left to right, grouped into 3 semantic clusters:
/// `[+ 追加][フォルダーを追加…][クリア]` | `[ファイル名からタグ…][ほかのツール…]` (or `[ツール…]`)
/// | `[上書き保存の履歴][絞り込み]` (v3 §3.5).
#[allow(clippy::too_many_arguments)]
fn toolbar_buttons(
    ui: &mut Ui,
    session: &MetadataSession,
    table: &mut TableState,
    tools: &mut ToolsState,
    wide: bool,
    sheet_w: f32,
    wrapped: bool,
    actions: &mut Vec<Action>,
) {
    let busy = session.is_busy();
    let add = icon_text_button(ui, "追加", Tone::Neutral, !busy, paint_plus);
    let add_tip = if busy {
        "処理中はファイルを追加できません"
    } else {
        "音声ファイルを追加 (Ctrl+O)"
    };
    describe(&add, add_tip);
    let add = if busy {
        theme::hover_text(add, add_tip)
    } else {
        add
    };
    if add.clicked() {
        actions.push(Action::PickMetadataFiles);
    }
    folder_menu(ui, session, !busy, actions);
    let can_clear = !busy && !session.items.is_empty();
    let clear = icon_text_button(ui, "クリア", Tone::Neutral, can_clear, paint_clear);
    if !can_clear {
        let reason = if busy {
            "処理中は一覧をクリアできません"
        } else {
            "一覧に曲がないためクリアできません"
        };
        describe(&clear, reason);
        theme::hover_text(clear, reason);
    } else if clear.clicked() {
        actions.push(Action::Metadata(MetadataCommand::ClearAll));
    }
    let first_tool_label = if wide && sheet_w >= TOOLBAR_ONE_TOOL_WIDTH {
        "ファイル名からタグ…"
    } else {
        "ツール…"
    };
    let first_tool_w = button_width(ui, first_tool_label, Tone::Neutral);
    toolbar_group_divider_if_same_row(ui, first_tool_w, wrapped);
    let tools_before = tools.active_tool;
    if wide && sheet_w >= TOOLBAR_FULL_WIDTH {
        tool_buttons(
            ui,
            tools,
            Workspace::TagEdit,
            &[
                ToolKind::FilenameToTag,
                ToolKind::TextList,
                ToolKind::AutoNumber,
                ToolKind::ReplaceClean,
            ],
            &[(ToolKind::TagToTag, ""), (ToolKind::TagToFilename, "")],
            "ほかのツール…",
            !busy,
        );
    } else if wide && sheet_w >= TOOLBAR_ONE_TOOL_WIDTH {
        tool_buttons(
            ui,
            tools,
            Workspace::TagEdit,
            &[ToolKind::FilenameToTag],
            &[
                (ToolKind::TextList, ""),
                (ToolKind::AutoNumber, "Ctrl+K"),
                (ToolKind::ReplaceClean, ""),
                (ToolKind::TagToTag, ""),
                (ToolKind::TagToFilename, ""),
            ],
            "ほかのツール…",
            !busy,
        );
    } else {
        tool_buttons(
            ui,
            tools,
            Workspace::TagEdit,
            &[],
            &[
                (ToolKind::FilenameToTag, ""),
                (ToolKind::TextList, ""),
                (ToolKind::AutoNumber, "Ctrl+K"),
                (ToolKind::ReplaceClean, ""),
                (ToolKind::TagToTag, ""),
                (ToolKind::TagToFilename, ""),
            ],
            "ツール…",
            !busy,
        );
    }
    // A tool and the save history share the inspector's place (§4.6).
    if tools.active_tool.is_some() && tools.active_tool != tools_before {
        tools.history_open = false;
    }
    let compact_history =
        wide && (TOOLBAR_ONE_TOOL_WIDTH..TOOLBAR_FULL_HISTORY_WIDTH).contains(&sheet_w);
    let history_display = if compact_history {
        "履歴"
    } else {
        "上書き保存の履歴"
    };
    let history_tone = if tools.history_open {
        Tone::Primary
    } else {
        Tone::Neutral
    };
    let history_w = icon_text_button_width(ui, history_display, history_tone);
    toolbar_group_divider_if_same_row(ui, history_w, wrapped);
    let history_btn = icon_text_toggle_button(
        ui,
        history_display,
        tools.history_open,
        !busy,
        paint_history,
    );
    ui.ctx().accesskit_node_builder(history_btn.id, |node| {
        node.set_label("上書き保存の履歴");
    });
    if busy {
        let reason = "処理中は上書き保存の履歴を開けません";
        describe(&history_btn, reason);
        theme::hover_text(history_btn, reason);
    } else {
        if compact_history {
            describe(&history_btn, "上書き保存の履歴を開きます");
        }
        let history_resp = if compact_history {
            theme::hover_text(history_btn, "上書き保存の履歴")
        } else {
            history_btn
        };
        if history_resp.clicked() {
            tools.history_open = !tools.history_open;
            if tools.history_open {
                tools.active_tool = None;
                actions.push(Action::Metadata(MetadataCommand::RequestRefreshHistory));
            }
        }
    }
    let shown = table.filter_shown(&session.filter);
    let filter = icon_text_toggle_button(ui, "絞り込み", shown, true, paint_filter);
    describe(
        &filter,
        "曲を絞り込む (Ctrl+F)。閉じると絞り込みを解除します",
    );
    if filter.clicked() {
        if shown {
            table.filter_open = false;
            if session.filter.is_active() {
                actions.push(Action::Metadata(MetadataCommand::SetFilter(
                    MetadataFilter::default(),
                )));
            }
        } else {
            table.filter_open = true;
            table.focus_search_requested = true;
        }
    }
}

/// 「10 曲」, or 「3 / 10 曲」 while filtered, in tabular numerals as Convert's count.
fn toolbar_count(ui: &mut Ui, session: &MetadataSession, visible_count: usize) {
    let p = theme::palette(ui.ctx());
    let total = session.items.len();
    let count = if visible_count == total {
        format!("{total} 曲")
    } else {
        format!("{visible_count} / {total} 曲")
    };
    ui.add(
        egui::Label::new(
            egui::RichText::new(count)
                .font(theme::font_num_table())
                .color(p.text_primary),
        )
        .extend(),
    );
}

/// 「編集」 opens the inspector over the sheet below 900 px (§4.2).
fn narrow_toggle(ui: &mut Ui, wide: bool, open: &mut bool) {
    if wide {
        return;
    }
    let label = if *open {
        "編集を閉じる"
    } else {
        "編集"
    };
    if toggle_button(ui, label, *open, true).clicked() {
        *open = !*open;
    }
}

/// 「フォルダーを追加…」: the folder dialog, and whether it reads subfolders too.
fn folder_menu(ui: &mut Ui, session: &MetadataSession, enabled: bool, actions: &mut Vec<Action>) {
    let p = theme::palette(ui.ctx());
    let menu = button(ui, "フォルダーを追加…", Tone::Neutral, enabled);
    let menu_tip = if enabled {
        "フォルダーを追加 (Ctrl+Shift+O)"
    } else {
        "処理中はフォルダーを追加できません"
    };
    describe(&menu, menu_tip);
    let menu = if enabled {
        menu
    } else {
        theme::hover_text(menu, menu_tip)
    };
    egui::Popup::menu(&menu)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(240.0);
            if menu_item_button(ui, "フォルダーを選ぶ…（Ctrl+Shift+O）", enabled).clicked()
            {
                actions.push(Action::PickMetadataFolder);
                egui::Popup::close_all(ui.ctx());
            }
            let mut recursive = session.edit_settings.scan_recursive;
            if checkbox(
                ui,
                &mut recursive,
                Some(theme::text_small(
                    "サブフォルダーも読み込む",
                    p.text_primary,
                )),
                enabled,
            )
            .changed()
            {
                let next = MetadataEditSettings {
                    scan_recursive: recursive,
                    ..session.edit_settings.clone()
                };
                actions.push(Action::Metadata(MetadataCommand::UpdateEditSettings(
                    Box::new(next),
                )));
            }
        });
}

/// The filter row under the toolbar (§4.2), shown while 「絞り込み」 is open or
/// anything is filtered: search, format, and three quick filters.
pub(super) fn show_filter_bar(
    ui: &mut Ui,
    session: &MetadataSession,
    state: &mut TableState,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let mut filter = session.filter.clone();
    let mut changed = false;
    let rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin::symmetric(
            theme::SPACE_3 as i8,
            theme::SPACE_1 as i8,
        ))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(theme::SPACE_2, theme::SPACE_1);
                // Search input (Ctrl+F focuses this field)
                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut filter.query)
                        .desired_width(200.0)
                        .min_size(vec2(200.0, theme::CONTROL_HEIGHT))
                        .align(Align2::LEFT_CENTER)
                        .hint_text("検索 (Ctrl+F)"),
                );
                ui.ctx().accesskit_node_builder(search_resp.id, |node| {
                    node.set_label("曲を検索して絞り込む");
                });
                if state.focus_search_requested {
                    search_resp.request_focus();
                    state.focus_search_requested = false;
                }
                changed |= search_resp.changed();

                let fmt_label = match filter.format {
                    None => "すべての形式",
                    Some(AudioFormat::Wav) => "WAV",
                    Some(AudioFormat::Mp3) => "MP3",
                    Some(AudioFormat::Ogg) => "OGG",
                    Some(AudioFormat::Flac) => "FLAC",
                };
                // Wide enough for 「すべての形式」 and its arrow, so it does not grow off the grid (B3).
                let fmt_resp = theme::combo_box("metadata-format-filter")
                    .width(120.0)
                    .selected_text(theme::grid_text(ui, fmt_label))
                    .show_ui(ui, |ui| {
                        for (value, label) in [
                            (None, "すべての形式"),
                            (Some(AudioFormat::Wav), "WAV"),
                            (Some(AudioFormat::Mp3), "MP3"),
                            (Some(AudioFormat::Ogg), "OGG"),
                            (Some(AudioFormat::Flac), "FLAC"),
                        ] {
                            changed |= ui
                                .selectable_value(&mut filter.format, value, label)
                                .changed();
                        }
                        theme::snap_popup_size(ui);
                    })
                    .response;
                ui.ctx().accesskit_node_builder(fmt_resp.id, |node| {
                    node.set_label("形式で絞り込む");
                });

                for (label, flag) in [
                    ("ジャケットなし", &mut filter.missing_artwork),
                    ("C2PA あり", &mut filter.has_c2pa),
                    ("変更あり", &mut filter.modified_only),
                ] {
                    if toggle_button(ui, label, *flag, true).clicked() {
                        *flag = !*flag;
                        changed = true;
                    }
                }
                if filter.is_active() && button(ui, "絞り込みを解除", Tone::Neutral, true).clicked()
                {
                    filter = MetadataFilter::default();
                    changed = true;
                }
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, rect.x_range(), rect.bottom(), p.line_hair);
    if changed {
        actions.push(Action::Metadata(MetadataCommand::SetFilter(filter)));
    }
}

/// Column widths of the sheet, worked out once per frame from its width.
#[derive(Clone, Copy)]
struct ColumnWidths {
    cb_w: f32,
    num_w: f32,
    show_play: bool,
    play_w: f32,
    art_w: f32,
    file_w: f32,
    title_w: f32,
    artist_w: f32,
    album_w: f32,
    fmt_w: f32,
    status_w: f32,
    menu_w: f32,
    show_album: bool,
    /// A tool's reasons go on a line under the row, because the panel open over a
    /// narrow sheet (< 900 px) covers the status column (§4.6).
    notes_under_rows: bool,
}

impl ColumnWidths {
    /// Convert's column arithmetic (§4.2): fixed columns first, then the names share the rest.
    fn new(viewport_w: f32, table_w: f32, tool_open: bool, notes_under_rows: bool) -> Self {
        let cb_w = theme::CONTROL_HEIGHT;
        // Wide enough for both right-aligned track numbers (`01`) and `未入力` (v3 §5.4, 4 px grid).
        let num_w = 52.0;
        // Design §2.2: keep the 32 pt play column from >= 620 pt viewport width up;
        // narrower viewports (V3/V4) fold play into the row menu, P/Ctrl+Space, and inspector.
        let show_play = viewport_w >= TAG_ADJUST_PLAY_COL_MIN_WIDTH;
        let play_w = if show_play {
            theme::CONTROL_HEIGHT
        } else {
            0.0
        };
        let art_w = 32.0;
        let fmt_w = FORMAT_STAMP_WIDTH;
        // The status column widens while a tool is open so its reasons read in full, and
        // narrows on a narrow sheet (720 px at 130% and 150%) so the row ends inside it,
        // yet still holds its longest word, 「WAV 不整合」, after the mark (B1).
        let status_w = match (tool_open && !notes_under_rows, table_w < NARROW_SHEET_WIDTH) {
            (true, _) => theme::round_down_grid((table_w * 0.3).clamp(96.0, 176.0)),
            (false, true) => 84.0,
            (false, false) => 96.0,
        };
        let menu_w = theme::CONTROL_HEIGHT;
        let h_pad = theme::SPACE_2 * 2.0;
        let gap = theme::SPACE_1;
        let fixed = cb_w + num_w + play_w + art_w + fmt_w + status_w + menu_w + h_pad;
        let base_gaps = if show_play { 9.0 } else { 8.0 };
        let show_album = table_w - (fixed + gap * (base_gaps + 1.0)) >= 340.0;
        let gaps = if show_album {
            base_gaps + 1.0
        } else {
            base_gaps
        };
        let flex = (table_w - fixed - gap * gaps).max(48.0);
        let (file_w, title_w, artist_w, album_w) =
            name_column_widths(flex, if show_album { 3 } else { 2 });
        Self {
            cb_w,
            num_w,
            show_play,
            play_w,
            art_w,
            file_w,
            title_w,
            artist_w,
            album_w,
            fmt_w,
            status_w,
            menu_w,
            show_album,
            notes_under_rows,
        }
    }

    /// Widths of the shared left-to-right columns used to tell which previewed
    /// fields stay exposed left of a narrow tool drawer.
    const fn column_spans(&self) -> SheetColumnSpans {
        SheetColumnSpans {
            cb_w: self.cb_w,
            num_w: self.num_w,
            play_w: self.play_w,
            art_w: self.art_w,
            file_w: self.file_w,
            title_w: self.title_w,
            artist_w: self.artist_w,
            album_w: if self.show_album { self.album_w } else { 0.0 },
        }
    }

    /// The columns the cell cursor moves through, left to right (§6.3).
    const fn nav(&self) -> &'static [TableCol] {
        use TableCol::{Album, Artist, FileName, Format, Menu, Number, Play, Status, Title};
        match (self.show_play, self.show_album) {
            (true, true) => &[
                Number, Play, FileName, Title, Artist, Album, Format, Status, Menu,
            ],
            (true, false) => &[Number, Play, FileName, Title, Artist, Format, Status, Menu],
            (false, true) => &[Number, FileName, Title, Artist, Album, Format, Status, Menu],
            (false, false) => &[Number, FileName, Title, Artist, Format, Status, Menu],
        }
    }

    fn index(&self, col: TableCol) -> usize {
        self.nav().iter().position(|c| *c == col).unwrap_or(0)
    }
}

/// A column the cell cursor can stand on. The selection box and the thumbnail
/// are left out: Space toggles the row from any cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableCol {
    Number,
    Play,
    FileName,
    Title,
    Artist,
    Album,
    Format,
    Status,
    Menu,
}

impl TableCol {
    const fn inline_column(self) -> Option<InlineColumn> {
        match self {
            Self::Number => Some(InlineColumn::Track),
            Self::Title => Some(InlineColumn::Title),
            Self::Artist => Some(InlineColumn::Artist),
            Self::Album => Some(InlineColumn::Album),
            _ => None,
        }
    }
}

/// Renders the sheet (or the empty state). While a tool is open, `preview` puts its
/// proposed values into the cells and its reasons into the status column (§4.6).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_metadata_table(
    ui: &mut Ui,
    session: &MetadataSession,
    playback: &PlaybackSession,
    visible: &[usize],
    hovering: bool,
    state: &mut TableState,
    textures: &mut ArtworkTextureCache,
    preview: Option<&ToolPreview<MetadataEntryId>>,
    notes_under_rows: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    ui.spacing_mut().item_spacing.y = 0.0;
    if session.items.is_empty() {
        keyboard::region(ui, Region::Table, |ui| {
            empty_state(ui, !session.is_busy(), hovering, actions);
        });
        return;
    }

    let busy = session.is_busy();
    let viewport_w = ui.ctx().content_rect().width();
    let cols = ColumnWidths::new(
        viewport_w,
        ui.available_width(),
        preview.is_some(),
        notes_under_rows,
    );
    let nav = cols.nav();
    let table_rect_start = ui.available_rect_before_wrap();
    let mut body_top = ui.cursor().top();

    let table = UiBuilder::new()
        .accessibility_role(Role::Table)
        .accessibility_label("タグ編集一覧");
    keyboard::region(ui, Region::Table, |ui| {
        ui.scope_builder(table, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
                node.set_row_count(visible.len() + 1);
                node.set_column_count(nav.len() + 2);
            });
            header_row(ui, session, visible, busy, &cols, actions);
            // Keep 4 px separation below the 32 px header controls at every scroll position (B3/H9).
            let header_gap = theme::table_header_body_gap(ui.ctx());
            if header_gap > 0.0 {
                ui.add_space(header_gap);
            }
            body_top = ui.cursor().top();

            if visible.is_empty() {
                ui.add_space(theme::SPACE_8);
                ui.vertical_centered(|ui| {
                    ui.label(theme::text_body(
                        "絞り込みの条件に合う曲がありません",
                        p.text_secondary,
                    ));
                });
                return;
            }
            show_body(
                ui, session, playback, visible, busy, &cols, preview, state, textures, actions,
            );
        });
    });

    // Drag-hover acceptance overlay over the rows (§4.2), as Convert draws it.
    if hovering {
        let overlay_rect = Rect::from_min_max(
            pos2(table_rect_start.left(), body_top),
            table_rect_start.right_bottom(),
        );
        let painter = ui.painter();
        super::queue::paint_drop_outline(ui, overlay_rect, p.signal);
        let pill = Rect::from_center_size(overlay_rect.center(), vec2(300.0, 44.0));
        painter.rect(
            pill,
            theme::RADIUS_SURFACE,
            p.bg_overlay,
            Stroke::new(theme::hair(ui.ctx()), p.signal),
            egui::StrokeKind::Inside,
        );
        painter.text(
            pill.center(),
            Align2::CENTER_CENTER,
            "ここへドロップしてファイルを追加",
            theme::font_emphasis(),
            p.text_primary,
        );
    }
}

/// The 32 px header row on `bg.base` with its hairline, sortable by its names.
fn header_row(
    ui: &mut Ui,
    session: &MetadataSession,
    visible: &[usize],
    busy: bool,
    cols: &ColumnWidths,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let all_visible_selected = !visible.is_empty()
        && visible
            .iter()
            .all(|&idx| session.selection.contains(session.items[idx].id));
    let rect = Frame::new()
        .fill(p.bg_base)
        .inner_margin(Margin::symmetric(theme::SPACE_2 as i8, 0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(theme::TABLE_HEADER_HEIGHT);
            let header = UiBuilder::new()
                .accessibility_role(Role::Row)
                .accessibility_label(HEADER_ROW_LABEL);
            ui.scope_builder(header, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                    // Not a Tab stop: Ctrl+A and Esc select and clear from the cells (§6.3).
                    let mut select_all = all_visible_selected;
                    let cb = checkbox_with_sense(
                        ui,
                        &mut select_all,
                        None,
                        !busy && !visible.is_empty(),
                        Sense::CLICK,
                    );
                    ui.ctx().accesskit_node_builder(cb.id, |node| {
                        node.set_label("表示中の全ファイルを選択");
                    });
                    set_cell_column(ui, &cb, 0);
                    if cb.changed() {
                        actions.push(Action::Metadata(if select_all {
                            MetadataCommand::SelectAllVisible
                        } else {
                            MetadataCommand::ClearSelection
                        }));
                    }
                    for col in cols.nav() {
                        let column = cols.index(*col) + 2;
                        let (label, name, sort, width, align) = match col {
                            TableCol::Number => (
                                "#",
                                "トラック番号",
                                Some(SortColumn::Track),
                                cols.num_w,
                                Align2::RIGHT_CENTER,
                            ),
                            TableCol::Play => {
                                ("", "再生", None, cols.play_w, Align2::CENTER_CENTER)
                            }
                            TableCol::FileName => (
                                "ファイル名",
                                "ファイル名",
                                Some(SortColumn::FileName),
                                cols.file_w,
                                Align2::LEFT_CENTER,
                            ),
                            TableCol::Title => (
                                "タイトル",
                                "タイトル",
                                Some(SortColumn::Title),
                                cols.title_w,
                                Align2::LEFT_CENTER,
                            ),
                            TableCol::Artist => (
                                "アーティスト",
                                "アーティスト",
                                Some(SortColumn::Artist),
                                cols.artist_w,
                                Align2::LEFT_CENTER,
                            ),
                            TableCol::Album => (
                                "アルバム",
                                "アルバム",
                                Some(SortColumn::Album),
                                cols.album_w,
                                Align2::LEFT_CENTER,
                            ),
                            TableCol::Format => (
                                "形式",
                                "形式",
                                Some(SortColumn::Format),
                                cols.fmt_w,
                                Align2::LEFT_CENTER,
                            ),
                            TableCol::Status => (
                                "状態",
                                "状態",
                                Some(SortColumn::Status),
                                cols.status_w,
                                Align2::LEFT_CENTER,
                            ),
                            TableCol::Menu => {
                                ("", "操作", None, cols.menu_w, Align2::CENTER_CENTER)
                            }
                        };
                        if *col == TableCol::FileName {
                            // The thumbnail column sits between # and the name, as in Convert.
                            header_label(
                                ui,
                                "画",
                                "ジャケット列",
                                1,
                                cols.art_w,
                                Align2::CENTER_CENTER,
                            );
                        }
                        match sort {
                            Some(sort) => sort_header(
                                ui,
                                (label, name),
                                sort,
                                (width, column),
                                align,
                                session,
                                actions,
                            ),
                            None => {
                                header_label(ui, label, &format!("{name}列"), column, width, align)
                            }
                        }
                    }
                });
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, rect.x_range(), rect.bottom(), p.line_hair);
}

/// A column name that sorts the sheet when pressed, drawn like Convert's names.
fn sort_header(
    ui: &mut Ui,
    (label, name): (&str, &str),
    col: SortColumn,
    (width, column): (f32, usize),
    align: Align2,
    session: &MetadataSession,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let active = session.sort.column == col;
    let text = match (active, session.sort.ascending) {
        (false, _) => label.to_owned(),
        (true, true) => format!("{label} (昇)"),
        (true, false) => format!("{label} (降)"),
    };
    let header = UiBuilder::new()
        .accessibility_role(Role::ColumnHeader)
        .accessibility_label(format!("{name}列"));
    ui.scope_builder(header, |ui| {
        ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
            node.set_column_index(column);
        });
        let (rect, response) = ui.allocate_exact_size(
            vec2(width.max(theme::CONTROL_HEIGHT), theme::TABLE_HEADER_HEIGHT),
            Sense::click(),
        );
        response
            .widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{name}で並び替え")));
        if response.hovered() {
            ui.painter()
                .rect_filled(rect, theme::RADIUS_CONTROL, p.bg_raised);
        }
        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        let pos = if align == Align2::RIGHT_CENTER {
            pos2(rect.right() - theme::SPACE_1, rect.center().y)
        } else {
            pos2(rect.left() + theme::SPACE_1, rect.center().y)
        };
        let color = if active { p.signal } else { p.text_secondary };
        // A name wider than its column ends in 「…」 instead of running into the next (B1).
        let mut job = egui::text::LayoutJob::single_section(
            text,
            egui::TextFormat::simple(theme::font_small(), color),
        );
        job.wrap.max_width = (rect.width() - 2.0 * theme::SPACE_1).max(8.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        job.wrap.overflow_character = Some('…');
        let galley = ui.painter().layout_job(job);
        let top_left = align.anchor_size(pos, galley.size()).min;
        ui.painter().galley(top_left, galley, color);
        if response.clicked() {
            actions.push(Action::Metadata(MetadataCommand::ToggleSort(col)));
        }
    });
}

/// A row's height before it has been drawn: the 36 px line and its failure line.
fn estimated_row_height(entry: &MetadataEntry) -> f32 {
    let failed = matches!(entry.status, MetadataEntryStatus::Failed(_));
    theme::TABLE_ROW_HEIGHT + if failed { NOTE_HEIGHT } else { 0.0 }
}

/// The rows, only those in view laid out (B9); the focused cell's keys are read first (§6.3).
#[allow(clippy::too_many_arguments)]
fn show_body(
    ui: &mut Ui,
    session: &MetadataSession,
    playback: &PlaybackSession,
    visible: &[usize],
    busy: bool,
    cols: &ColumnWidths,
    preview: Option<&ToolPreview<MetadataEntryId>>,
    state: &mut TableState,
    textures: &mut ArtworkTextureCache,
    actions: &mut Vec<Action>,
) {
    let nav = cols.nav();
    let ids: Vec<MetadataEntryId> = visible.iter().map(|&idx| session.items[idx].id).collect();
    state.grid.retain(&ids, ui.ctx());
    if let Some((entry_id, col)) = state.grid.focused(ui) {
        let native_enter = matches!(nav.get(col), Some(&TableCol::Menu | &TableCol::Play));
        let keys = state.grid.read_keys(ui, native_enter);
        apply_table_keys(
            session,
            visible,
            nav,
            busy,
            state,
            (entry_id, col),
            &keys,
            actions,
        );
    }

    // Measured heights hold while the width, the open tool, lock, and play column stay the same.
    let key = (
        ui.available_width().round() as u32,
        preview.is_some(),
        busy,
        cols.show_play,
    );
    if state.heights_key != Some(key) {
        state.row_heights.clear();
        state.heights_key = Some(key);
    }
    let follow = state
        .grid
        .following()
        .and_then(|id| ids.iter().position(|row_id| *row_id == id));
    let still = state.grid.holds_clicked_cell(ui.ctx());
    let mut heights = std::mem::take(&mut state.row_heights);
    let mut begun = false;
    ui.spacing_mut().scroll = theme::sheet_scroll_style();
    let min_body_h = if playback.is_dock_visible() {
        20.0
    } else {
        theme::TABLE_ROW_HEIGHT
    };
    let body_avail = ui.available_height().max(min_body_h);
    let window_width = ui.ctx().content_rect().width();
    let (shown_preview_cols, file_preview_hidden) =
        cols.column_spans().visible_preview_columns(window_width);
    let under_overlay = exposed_sheet_width(window_width).is_some();
    grid::show_measured_rows(
        ui,
        Some(
            egui::ScrollArea::vertical()
                .id_salt("metadata-table-rows")
                .min_scrolled_height(body_avail.min(theme::TABLE_ROW_HEIGHT))
                .max_height(body_avail)
                .auto_shrink([false, false]),
        ),
        &ids,
        &mut heights,
        |index| {
            let entry = &session.items[visible[index]];
            let preview_extra =
                preview
                    .and_then(|preview| preview.row(entry.id))
                    .map_or(0.0, |preview| {
                        preview.estimated_extra_height(
                            &shown_preview_cols,
                            file_preview_hidden,
                            false,
                            under_overlay,
                            cols.notes_under_rows,
                        )
                    });
            estimated_row_height(entry) + preview_extra
        },
        follow,
        still,
        |row_ui, drawn, index| {
            if !begun {
                state
                    .grid
                    .begin_frame(ids[drawn.clone()].iter().copied(), nav.len());
                begun = true;
            }
            let entry = &session.items[visible[index]];
            table_row(
                row_ui,
                index,
                entry,
                playback,
                session.selection.contains(entry.id),
                session.edit_settings.write.strip_c2pa,
                busy,
                cols,
                preview.and_then(|preview| preview.row(entry.id)),
                state,
                textures,
                actions,
            );
        },
    );
    state.row_heights = heights;
}

/// Moves the cell cursor, toggles or extends the selection, or starts editing (§6.3).
#[allow(clippy::too_many_arguments)]
fn apply_table_keys(
    session: &MetadataSession,
    visible: &[usize],
    nav: &[TableCol],
    busy: bool,
    state: &mut TableState,
    (entry_id, col): (MetadataEntryId, usize),
    keys: &[GridKey],
    actions: &mut Vec<Action>,
) {
    let id_at = |display_idx: usize| session.items[visible[display_idx]].id;
    let Some(row) = visible
        .iter()
        .position(|&idx| session.items[idx].id == entry_id)
    else {
        return;
    };
    let mut at = (row, col);
    let mut selected_any = !session.selection.is_empty();
    for key in keys {
        match *key {
            GridKey::Move(step) => {
                at = grid::step(at, step, visible.len(), nav.len());
                // Skip the disabled Play button while saving/undoing/scanning so keyboard focus never stalls.
                if busy && nav.get(at.1) == Some(&TableCol::Play) {
                    let nudge = match step {
                        grid::Step::Cols(dx) if dx < 0 => grid::Step::Cols(-1),
                        _ => grid::Step::Cols(1),
                    };
                    at = grid::step(at, nudge, visible.len(), nav.len());
                }
                state.grid.move_to((id_at(at.0), at.1));
            }
            GridKey::Extend(by) => {
                if !selected_any {
                    actions.push(Action::Metadata(MetadataCommand::SelectOnly(id_at(at.0))));
                    selected_any = true;
                }
                at = grid::step(at, grid::Step::Rows(by), visible.len(), nav.len());
                actions.push(Action::Metadata(MetadataCommand::SelectRange(id_at(at.0))));
                state.grid.move_to((id_at(at.0), at.1));
            }
            GridKey::Toggle => {
                actions.push(Action::Metadata(MetadataCommand::ToggleSelect(id_at(at.0))));
                selected_any = true;
            }
            GridKey::Edit => {
                let Some(column) = nav[at.1].inline_column().filter(|_| !busy) else {
                    continue;
                };
                let entry = &session.items[visible[at.0]];
                actions.push(Action::Metadata(MetadataCommand::SelectOnly(entry.id)));
                state.start_inline_edit(entry, column);
                // Focus comes back to the cell once the edit ends.
                state.grid.move_to((entry.id, at.1));
            }
        }
    }
}

/// Names a drawn cell's column, rings it while focused and records it with the cell cursor.
fn finish_cell(
    ui: &Ui,
    state: &mut TableState,
    cell: grid::Cell<MetadataEntryId>,
    response: &egui::Response,
) {
    set_cell_column(ui, response, cell.1 + 2);
    cell_focus_ring(ui, response);
    state.grid.register(cell, response);
}

#[allow(clippy::too_many_arguments)]
fn table_row(
    ui: &mut Ui,
    display_idx: usize,
    entry: &MetadataEntry,
    playback: &PlaybackSession,
    selected: bool,
    strip_c2pa: bool,
    busy: bool,
    cols: &ColumnWidths,
    preview_row: Option<&PreviewRow>,
    state: &mut TableState,
    textures: &mut ArtworkTextureCache,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let bg = if selected {
        p.bg_selected
    } else {
        Color32::TRANSPARENT
    };
    let row_name = if selected {
        format!("{}、選択済み", entry.file_name)
    } else {
        entry.file_name.clone()
    };
    let row_builder = UiBuilder::new()
        .accessibility_role(Role::Row)
        .accessibility_label(row_name);

    ui.scope_builder(row_builder, |ui| {
        ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
            node.set_row_index(display_idx + 1);
        });
        let row_rect = Frame::new()
            .fill(bg)
            .inner_margin(Margin::symmetric(theme::SPACE_2 as i8, 0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.horizontal(|ui| {
                    ui.set_min_height(theme::TABLE_ROW_HEIGHT);
                    ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                    row_cells(
                        ui,
                        entry,
                        playback,
                        selected,
                        strip_c2pa,
                        busy,
                        cols,
                        preview_row,
                        state,
                        textures,
                        actions,
                    );
                });
                if let MetadataEntryStatus::Failed(err) = &entry.status {
                    failure_line(ui, cols, err);
                }
                if let Some(preview) = preview_row {
                    if let Some(reason) =
                        preview.reason.as_deref().filter(|_| cols.notes_under_rows)
                    {
                        tool_note_line(ui, cols, reason);
                    }
                    let (shown, file_hidden) = cols
                        .column_spans()
                        .visible_preview_columns(ui.ctx().content_rect().width());
                    let hidden_name = file_hidden.then_some(HiddenNamePreview::Rename {
                        label: "ファイル名",
                        before: entry.file_name.as_str(),
                    });
                    preview.show_hidden_changes(
                        ui,
                        &shown,
                        hidden_name,
                        cols.cb_w + theme::SPACE_1 + 20.0,
                    );
                }
            })
            .response
            .rect;

        // Selected row: bg.selected, the 2 px signal bar inset past the 3 px left warning rail (AC8b).
        if selected {
            let bar_left = row_rect.left() + theme::SPACE_1;
            let bar = Rect::from_min_max(
                pos2(bar_left, row_rect.top()),
                pos2(bar_left + theme::STROKE_FOCUS, row_rect.bottom()),
            );
            ui.painter().rect_filled(bar, theme::RADIUS_NONE, p.signal);
        }
    });
}

/// The 36 px line of a row, left to right in Convert's order (§4.2).
#[allow(clippy::too_many_arguments)]
fn row_cells(
    ui: &mut Ui,
    entry: &MetadataEntry,
    playback: &PlaybackSession,
    selected: bool,
    strip_c2pa: bool,
    busy: bool,
    cols: &ColumnWidths,
    preview_row: Option<&PreviewRow>,
    state: &mut TableState,
    textures: &mut ArtworkTextureCache,
    actions: &mut Vec<Action>,
) {
    let cell = |col: TableCol| (entry.id, cols.index(col));
    let play_state = RowPlayState::for_track(playback, &PlaybackTrackKey::MetadataTrack(entry.id));

    // Checkbox. Not a Tab stop: Space on any cell toggles the row (§6.3).
    let mut checked = selected;
    let cb = checkbox_with_sense(ui, &mut checked, None, !busy, Sense::CLICK);
    ui.ctx().accesskit_node_builder(cb.id, |node| {
        node.set_label(format!("{} を選択", entry.file_name));
    });
    set_cell_column(ui, &cb, 0);
    if cb.changed() {
        actions.push(Action::Metadata(MetadataCommand::ToggleSelect(entry.id)));
    }

    track_number_cell(ui, entry, cols, preview_row, busy, state, actions);

    // 32×32 simple play/pause button (hidden below 620 pt viewport width; design §2.2).
    if cols.show_play {
        let play_cell = cell(TableCol::Play);
        let play_reason = busy.then_some("処理中は再生できません");
        let play_resp = row_play_button_with_verb(
            ui,
            &entry.file_name,
            play_state,
            PlayVerb::Play,
            !busy,
            play_reason,
            state.grid.sense(play_cell),
            true,
        );
        set_cell_column(ui, &play_resp, cols.index(TableCol::Play) + 2);
        state.grid.register(play_cell, &play_resp);
        if play_resp.clicked() {
            actions.push(Action::Playback(PlaybackCommand::PlayTrack(
                metadata_track_playback_request(entry),
            )));
        }
    }

    let art = artwork_cell(ui, entry, cols.art_w, textures);
    set_cell_column(ui, &art, 1);
    handle_row_click(ui, &art, entry.id, actions);

    // File name: the proposed name while the rename tool is open, else any staged rename.
    let path_text = entry.path.display().to_string();
    let name_sense = state.grid.sense(cell(TableCol::FileName));
    let name_resp = match preview_row.and_then(|preview| preview.name.as_deref()) {
        Some(next) => sheet_cell(
            ui,
            cols.file_w,
            next,
            &format!("{next}、ツールの結果（未適用）"),
            CellLook::PROPOSED,
            &path_text,
            name_sense,
        ),
        None => {
            let renamed = entry
                .staged_rename
                .as_ref()
                .filter(|dest| *dest != &entry.path);
            let shown = renamed.map_or_else(
                || entry.file_name.clone(),
                |dest| format!("{} → {}", entry.file_name, filename_from_path(dest)),
            );
            sheet_cell(
                ui,
                cols.file_w,
                &shown,
                &shown,
                CellLook {
                    dirty: renamed.is_some(),
                    ..CellLook::PLAIN
                },
                &path_text,
                name_sense,
            )
        }
    };
    finish_cell(ui, state, cell(TableCol::FileName), &name_resp);
    handle_row_click(ui, &name_resp, entry.id, actions);

    let text_columns = [
        (
            InlineColumn::Title,
            TableCol::Title,
            cols.title_w,
            &entry.draft.title,
            &entry.snapshot.metadata.title,
            preview_row.and_then(|preview| preview.title.as_ref()),
        ),
        (
            InlineColumn::Artist,
            TableCol::Artist,
            cols.artist_w,
            &entry.draft.artist,
            &entry.snapshot.metadata.artist,
            preview_row.and_then(|preview| preview.artist.as_ref()),
        ),
        (
            InlineColumn::Album,
            TableCol::Album,
            cols.album_w,
            &entry.draft.album,
            &entry.snapshot.metadata.album,
            preview_row.and_then(|preview| preview.album.as_ref()),
        ),
    ];
    for (column, col, width, value, before, proposed) in text_columns {
        if col == TableCol::Album && !cols.show_album {
            continue;
        }
        editable_text_cell(
            ui,
            entry,
            column,
            (width, cols.index(col)),
            (value.as_deref(), value != before),
            proposed,
            busy,
            state,
            actions,
        );
    }

    // The format stamp says what happened to the file, as Convert's stamps do (§5.6).
    let fmt_cell = cell(TableCol::Format);
    let (fmt_rect, fmt_resp) = ui.allocate_exact_size(
        vec2(cols.fmt_w, theme::TABLE_ROW_HEIGHT),
        state.grid.sense(fmt_cell),
    );
    let mut stamps = ui.new_child(
        UiBuilder::new()
            .max_rect(fmt_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let (stamp_state, word) = match &entry.status {
        MetadataEntryStatus::Saving => (StampState::Processing, "保存中"),
        MetadataEntryStatus::Saved => (StampState::Done, "保存済み"),
        MetadataEntryStatus::Failed(_) => (StampState::Failed, "失敗"),
        MetadataEntryStatus::Modified => (StampState::Queued, "保存前"),
        MetadataEntryStatus::Clean => (StampState::Queued, "変更なし"),
    };
    let name = entry.format.extension().to_uppercase();
    stamp(&mut stamps, &name, stamp_state, word);
    // The cell says the format; its state only once a save touched the file.
    let cell_name = if stamp_state == StampState::Queued {
        name.clone()
    } else {
        format!("{name}、{word}")
    };
    fmt_resp.widget_info(|| WidgetInfo::labeled(Role::Cell, true, &cell_name));
    finish_cell(ui, state, fmt_cell, &fmt_resp);
    handle_row_click(ui, &fmt_resp, entry.id, actions);

    // Skip reasons go under the row on narrow sheets, where there is room to read them.
    let status_sense = state.grid.sense(cell(TableCol::Status));
    let reason = preview_row
        .and_then(|preview| preview.reason.as_deref())
        .filter(|_| !cols.notes_under_rows);
    let status_resp = if let Some(reason) = reason {
        tool_note_cell(ui, entry, reason, cols.status_w, status_sense)
    } else {
        status_cell(ui, entry, strip_c2pa, cols.status_w, status_sense)
    };
    finish_cell(ui, state, cell(TableCol::Status), &status_resp);
    handle_row_click(ui, &status_resp, entry.id, actions);

    // Row operations menu `⋯` (32×32, A7), as Convert's rows have.
    let menu_cell = cell(TableCol::Menu);
    let menu = icon_button_with_sense(
        ui,
        &format!("{} の操作メニュー", entry.file_name),
        true,
        state.grid.sense(menu_cell),
        paint_menu_dots,
    );
    set_cell_column(ui, &menu, cols.index(TableCol::Menu) + 2);
    state.grid.register(menu_cell, &menu);
    egui::Popup::menu(&menu).show(|ui| {
        ui.set_min_width(216.0);
        let play_menu_label = match play_state {
            RowPlayState::Playing => "一時停止",
            RowPlayState::Paused => "再生を再開",
            RowPlayState::Idle | RowPlayState::Loading => "再生する",
        };
        if menu_item_button(ui, play_menu_label, !busy).clicked() {
            actions.push(Action::Playback(PlaybackCommand::PlayTrack(
                metadata_track_playback_request(entry),
            )));
            egui::Popup::close_all(ui.ctx());
        }
        if matches!(play_state, RowPlayState::Playing | RowPlayState::Paused)
            && menu_item_button(ui, "再生を停止", true).clicked()
        {
            actions.push(Action::Playback(PlaybackCommand::Stop));
            egui::Popup::close_all(ui.ctx());
        }
        if menu_item_button(ui, "ファイルの場所を開く", true).clicked() {
            actions.push(Action::Reveal(entry.path.clone()));
            egui::Popup::close_all(ui.ctx());
        }
        if menu_item_button(ui, "ファイルを読み込み直す", !busy).clicked() {
            actions.push(Action::Metadata(MetadataCommand::RequestReloadEntries(
                vec![entry.id],
            )));
            egui::Popup::close_all(ui.ctx());
        }
        if menu_item_button(ui, "一覧から外す", !busy).clicked() {
            actions.push(Action::Metadata(MetadataCommand::RemoveEntry(entry.id)));
            egui::Popup::close_all(ui.ctx());
        }
        theme::snap_popup_size(ui);
    });
}

/// A tool's words on the line under the row, where the panel over a narrow sheet
/// does not cover them, as Convert's sheet writes its notes (§4.6, U9).
fn tool_note_line(ui: &mut Ui, cols: &ColumnWidths, reason: &str) {
    show_row_note_line(
        ui,
        cols.cb_w + theme::SPACE_1,
        NOTE_HEIGHT - theme::SPACE_1,
        cols.notes_under_rows,
        reason,
    );
}

/// The reason a save failed and what to do next, in sentences under the row (§5.6, U9).
fn failure_line(ui: &mut Ui, cols: &ColumnWidths, err: &crate::error::ProcessingError) {
    let p = theme::palette(ui.ctx());
    let next = if err.code == "stale_file" {
        "行のメニューから「ファイルを読み込み直す」を選んでください。"
    } else if err.retryable {
        "「失敗だけ再試行」からやり直せます。"
    } else {
        "ファイルを確かめてから、もう一度上書き保存してください。"
    };
    ui.horizontal(|ui| {
        ui.set_min_height(NOTE_HEIGHT - theme::SPACE_1);
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
        ui.add_space(cols.cb_w + theme::SPACE_1);
        let (icon_r, _) = ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
        paint_cross(ui, icon_r.center(), 5.5, p.danger);
        ui.add(
            egui::Label::new(theme::text_small(
                format!("上書き保存できませんでした。{}{next}", err.reason_ja()),
                p.danger,
            ))
            .wrap(),
        );
    });
    ui.add_space(theme::SPACE_1);
}

/// The `#` column: the track number tag, right-aligned in tabular numerals (B4).
fn track_number_cell(
    ui: &mut Ui,
    entry: &MetadataEntry,
    cols: &ColumnWidths,
    preview_row: Option<&PreviewRow>,
    busy: bool,
    state: &mut TableState,
    actions: &mut Vec<Action>,
) {
    if editing(state, entry, InlineColumn::Track) && !busy {
        inline_editor(ui, entry, InlineColumn::Track, cols.num_w, state, actions);
        return;
    }
    let proposed = preview_row.and_then(|preview| preview.track);
    let value = proposed.unwrap_or(entry.draft.track_number);
    let text = value.map_or_else(|| "未入力".to_owned(), |n| format!("{n:02}"));
    let dirty =
        proposed.is_none() && entry.draft.track_number != entry.snapshot.metadata.track_number;
    let a11y = match (proposed.is_some(), dirty, value.is_some()) {
        (true, _, _) => format!("トラック {text}、ツールの結果（未適用）"),
        (false, true, _) => format!("トラック {text}、変更あり"),
        (false, false, false) => "トラック、空".to_owned(),
        (false, false, true) => format!("トラック {text}"),
    };
    let look = CellLook {
        dirty,
        muted: value.is_none(),
        numeric: value.is_some(),
        proposed: proposed.is_some(),
        ..CellLook::PLAIN
    };
    let cell = (entry.id, cols.index(TableCol::Number));
    let resp = sheet_cell(
        ui,
        cols.num_w,
        &text,
        &a11y,
        look,
        "",
        state.grid.sense(cell),
    );
    finish_cell(ui, state, cell, &resp);
    if resp.double_clicked() && !busy {
        actions.push(Action::Metadata(MetadataCommand::SelectOnly(entry.id)));
        state.start_inline_edit(entry, InlineColumn::Track);
    } else {
        handle_row_click(ui, &resp, entry.id, actions);
    }
}

/// The 32 px thumbnail column, named so its state is read aloud (U10).
fn artwork_cell(
    ui: &mut Ui,
    entry: &MetadataEntry,
    width: f32,
    textures: &mut ArtworkTextureCache,
) -> egui::Response {
    let p = theme::palette(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), Sense::click());
    let changed = !entry.draft.pictures.iter().map(|pic| &pic.sha256).eq(entry
        .snapshot
        .metadata
        .pictures
        .iter()
        .map(|pic| &pic.sha256));
    match entry.draft.pictures.first() {
        Some(first) => match textures.get_or_load(ui.ctx(), first) {
            Some(tex) => {
                let thumb = Rect::from_center_size(rect.center(), vec2(24.0, 24.0));
                egui::Image::new((tex.id(), vec2(24.0, 24.0)))
                    .corner_radius(theme::RADIUS_ARTWORK)
                    .paint_at(ui, thumb);
            }
            None => paint_image(ui, rect.center(), p.text_secondary),
        },
        None => paint_image(ui, rect.center(), p.line_control),
    }
    if changed {
        ui.painter().circle_filled(
            pos2(rect.left() + 4.0, rect.top() + 8.0),
            theme::CHANGE_DOT_RADIUS,
            p.edited,
        );
    }
    let name = match (changed, entry.draft.pictures.is_empty()) {
        (true, _) => "ジャケット、変更あり",
        (false, false) => "ジャケットあり",
        (false, true) => "ジャケットなし",
    };
    resp.widget_info(|| WidgetInfo::labeled(Role::Cell, true, name));
    resp
}

fn editing(state: &TableState, entry: &MetadataEntry, column: InlineColumn) -> bool {
    state
        .inline_edit
        .as_ref()
        .is_some_and(|ed| ed.entry_id == entry.id && ed.column == column)
}

/// A title, artist or album cell; double-click, Enter or F2 edits it in place.
#[allow(clippy::too_many_arguments)]
fn editable_text_cell(
    ui: &mut Ui,
    entry: &MetadataEntry,
    column: InlineColumn,
    (width, col): (f32, usize),
    (value, dirty): (Option<&str>, bool),
    proposed: Option<&Option<String>>,
    busy: bool,
    state: &mut TableState,
    actions: &mut Vec<Action>,
) {
    if editing(state, entry, column) && !busy {
        inline_editor(ui, entry, column, width, state, actions);
        return;
    }
    let cell = (entry.id, col);
    let sense = state.grid.sense(cell);
    let resp = match proposed {
        Some(next) => {
            let shown = next.as_deref().unwrap_or("未入力");
            let a11y = format!(
                "{}、ツールの結果（未適用）",
                next.as_deref().unwrap_or("空")
            );
            let look = CellLook {
                muted: next.is_none(),
                ..CellLook::PROPOSED
            };
            sheet_cell(ui, width, shown, &a11y, look, shown, sense)
        }
        None => {
            let shown = value.unwrap_or("未入力");
            let a11y = match (value, dirty) {
                (None, true) => "空、変更あり".to_owned(),
                (None, false) => "空".to_owned(),
                (Some(text), true) => format!("{text}、変更あり"),
                (Some(text), false) => text.to_owned(),
            };
            let look = CellLook {
                dirty,
                muted: value.is_none(),
                ..CellLook::PLAIN
            };
            sheet_cell(ui, width, shown, &a11y, look, value.unwrap_or(""), sense)
        }
    };
    finish_cell(ui, state, cell, &resp);
    if resp.double_clicked() && !busy {
        actions.push(Action::Metadata(MetadataCommand::SelectOnly(entry.id)));
        state.start_inline_edit(entry, column);
    } else {
        handle_row_click(ui, &resp, entry.id, actions);
    }
}

/// The text field a cell turns into while edited: Enter commits, Esc cancels (§6.3).
fn inline_editor(
    ui: &mut Ui,
    entry: &MetadataEntry,
    column: InlineColumn,
    width: f32,
    state: &mut TableState,
    actions: &mut Vec<Action>,
) {
    let mut commit = false;
    let mut cancel = false;
    if let Some(ed) = state.inline_edit.as_mut() {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut ed.buffer)
                .desired_width(width)
                .min_size(vec2(
                    width.max(theme::CONTROL_HEIGHT),
                    theme::CONTROL_HEIGHT,
                ))
                .align(Align2::LEFT_CENTER)
                .clip_text(true),
        );
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_label(format!("{} の{}を編集", entry.file_name, column.label()));
        });
        if ed.just_started {
            resp.request_focus();
            ed.just_started = false;
        } else if resp.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                cancel = true;
            } else {
                commit = true;
            }
        }
        if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            commit = true;
        }
        if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
            cancel = true;
        }
    }
    if cancel {
        state.inline_edit = None;
        return;
    }
    if !commit {
        return;
    }
    let Some(ed) = state.inline_edit.take() else {
        return;
    };
    let text = |buffer: String| {
        if buffer.is_empty() {
            FieldPatch::Clear
        } else {
            FieldPatch::Set(buffer)
        }
    };
    let mut patch = TagPatch::default();
    match column {
        InlineColumn::Track => {
            let trimmed = ed.buffer.trim();
            if trimmed.is_empty() {
                patch.track_number = FieldPatch::Clear;
            } else if let Some(number) = parse_fullwidth_u32(trimmed) {
                patch.track_number = FieldPatch::Set(number);
            } else {
                // Not a number: nothing changes, as with Convert's track cell.
                return;
            }
        }
        InlineColumn::Title => patch.title = text(ed.buffer),
        InlineColumn::Artist => patch.artist = text(ed.buffer),
        InlineColumn::Album => patch.album = text(ed.buffer),
    }
    actions.push(Action::Metadata(MetadataCommand::ApplyPatchToEntry {
        id: entry.id,
        patch: Box::new(patch),
        description: format!("{} を編集", column.label()),
        coalesce_key: None,
    }));
}

/// The status column while a tool is open and skips this file (§4.6).
fn tool_note_cell(
    ui: &mut Ui,
    entry: &MetadataEntry,
    text: &str,
    width: f32,
    sense: Sense,
) -> egui::Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(
        vec2(width.max(theme::CONTROL_HEIGHT), theme::TABLE_ROW_HEIGHT),
        sense,
    );
    paint_warning(ui, rect.left_center() + vec2(8.0, 0.0), 5.0, p.warning);
    let name = format!("{} の状態: {text}", entry.file_name);
    let color = p.warning_text;
    let text_left = rect.left() + 18.0;
    response.widget_info(|| WidgetInfo::labeled(Role::Cell, true, &name));
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(theme::font_small(), color),
    );
    job.wrap.max_width = (rect.right() - text_left - theme::SPACE_1).max(16.0);
    job.wrap.max_rows = 2;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.painter().layout_job(job);
    let top = rect.center().y - galley.size().y / 2.0;
    ui.painter().galley(pos2(text_left, top), galley, color);
    response
}

/// What the status column says about a file: plain text with its mark, never a
/// framed button (C1). A failure's reason is the line under the row.
fn status_cell(
    ui: &mut Ui,
    entry: &MetadataEntry,
    strip_c2pa: bool,
    width: f32,
    sense: Sense,
) -> egui::Response {
    enum Mark {
        None,
        Dot,
        Check,
        Warning,
        Cross,
        Auto,
    }
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(
        vec2(width.max(theme::CONTROL_HEIGHT), theme::TABLE_ROW_HEIGHT),
        sense,
    );
    let (label, color, mark, description) = match &entry.status {
        MetadataEntryStatus::Failed(err) => (
            if err.code == "stale_file" {
                "外部で更新".to_owned()
            } else {
                "失敗".to_owned()
            },
            p.danger,
            Mark::Cross,
            Some(err.reason_ja()),
        ),
        MetadataEntryStatus::Saving => ("保存中…".to_owned(), p.signal, Mark::None, None),
        _ if entry.is_dirty() => (
            format!("変更 {}", entry.changed_item_count()),
            p.text_secondary,
            Mark::Dot,
            None,
        ),
        _ if entry.has_c2pa() => {
            if strip_c2pa {
                (
                    "C2PA".to_owned(),
                    p.text_secondary,
                    Mark::Auto,
                    Some(
                        "自動処理: AI 来歴情報（C2PA）を検出しました。上書き保存するときに自動で取り除きます。"
                            .to_owned(),
                    ),
                )
            } else {
                (
                    "C2PA".to_owned(),
                    p.warning_text,
                    Mark::Warning,
                    Some(
                        "注意: AI 来歴情報（C2PA）を検出しました。現在の上書き保存設定では保持されます。"
                            .to_owned(),
                    ),
                )
            }
        }
        _ if entry.has_wav_sync_mismatch() => (
            "WAV 不整合".to_owned(),
            p.warning_text,
            Mark::Warning,
            Some("WAV の id3 と LIST/INFO のタグが一致しません。".to_owned()),
        ),
        MetadataEntryStatus::Saved => ("保存済み".to_owned(), p.success, Mark::Check, None),
        MetadataEntryStatus::Clean | MetadataEntryStatus::Modified => {
            (String::new(), p.text_secondary, Mark::None, None)
        }
    };
    let spoken = if label.is_empty() {
        "変更なし"
    } else {
        label.as_str()
    };
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::Cell,
            true,
            format!("{} の状態: {spoken}", entry.file_name),
        )
    });
    let text_left = match mark {
        Mark::None => rect.left() + theme::SPACE_1,
        Mark::Dot => {
            ui.painter().circle_filled(
                pos2(rect.left() + 6.0, rect.center().y),
                theme::CHANGE_DOT_RADIUS,
                p.edited,
            );
            rect.left() + 14.0
        }
        Mark::Check => {
            paint_check(ui, pos2(rect.left() + 8.0, rect.center().y), 5.0, color);
            rect.left() + 18.0
        }
        Mark::Warning => {
            paint_warning(ui, pos2(rect.left() + 8.0, rect.center().y), 5.0, color);
            rect.left() + 18.0
        }
        Mark::Cross => {
            paint_cross(ui, pos2(rect.left() + 8.0, rect.center().y), 5.0, color);
            rect.left() + 18.0
        }
        Mark::Auto => {
            // Neutral ring marker distinguishing automatic C2PA handling from amber warning (AC7).
            let c = pos2(rect.left() + 8.0, rect.center().y);
            ui.painter()
                .circle_stroke(c, 4.5, Stroke::new(theme::STROKE_ICON, p.line_control));
            ui.painter().circle_filled(c, 1.5, p.text_secondary);
            rect.left() + 18.0
        }
    };
    // A word the column cannot hold ends in "…" rather than being cut (B1); the full word
    // is read aloud, and a failure's reason is the line under the row.
    let mut job = egui::text::LayoutJob::single_section(
        label,
        egui::TextFormat::simple(theme::font_small(), color),
    );
    job.wrap.max_width = rect.right() - text_left;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.painter().layout_job(job);
    ui.painter().with_clip_rect(rect).galley(
        pos2(text_left, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    match description {
        Some(text) => {
            // The reason is read aloud too, not only shown under the pointer (U9).
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_description(text.clone());
            });
            theme::hover_text(response, text)
        }
        None => response,
    }
}

fn handle_row_click(
    ui: &Ui,
    response: &egui::Response,
    id: MetadataEntryId,
    actions: &mut Vec<Action>,
) {
    if !response.clicked() {
        return;
    }
    let modifiers = ui.input(|i| i.modifiers);
    if modifiers.shift {
        actions.push(Action::Metadata(MetadataCommand::SelectRange(id)));
    } else if modifiers.command || modifiers.ctrl {
        actions.push(Action::Metadata(MetadataCommand::ToggleSelect(id)));
    } else {
        actions.push(Action::Metadata(MetadataCommand::SelectOnly(id)));
    }
}

/// The empty sheet: what to drop, two ways to choose files, and the one sentence
/// that says this workspace rewrites the chosen files (§4.1, §5.6).
fn empty_state(ui: &mut Ui, enabled: bool, hovering: bool, actions: &mut Vec<Action>) {
    let p = theme::palette(ui.ctx());
    let area = ui.available_rect_before_wrap();
    // The last resort, when even the tightest stack does not fit (B1): the sheet scrolls
    // under a visible bar instead of hiding the note behind the execution bar.
    ui.spacing_mut().scroll = theme::scroll_style();
    let scroll = egui::ScrollArea::vertical()
        .id_salt("tag-edit-empty-state")
        .auto_shrink(false)
        .min_scrolled_height(area.height().clamp(0.0, 64.0))
        .max_height(area.height().max(0.0));
    theme::show_following_focus(scroll, ui, |ui| {
        empty_stack(ui, area.height(), enabled, hovering, actions)
    });
    // Files over the window light the whole sheet as one drop target (§4.2).
    if hovering {
        super::queue::paint_drop_outline(ui, area, p.signal);
    }
}

fn empty_stack(ui: &mut Ui, height: f32, enabled: bool, hovering: bool, actions: &mut Vec<Action>) {
    let p = theme::palette(ui.ctx());
    const NOTE: &str =
        "WAV、MP3、OGG、FLAC のタグとジャケットを編集します。選んだファイルを書き換えます。";
    let avail_w = ui.available_width().max(120.0);
    let note_single_w = ui
        .painter()
        .layout_no_wrap(NOTE.to_owned(), theme::font_body(), Color32::PLACEHOLDER)
        .size()
        .x;
    let note_h = if note_single_w <= avail_w {
        theme::LINE_HEIGHT_BODY
    } else {
        let lines = (note_single_w / avail_w).ceil().clamp(2.0, 3.0);
        lines * theme::LINE_HEIGHT_BODY_WRAP
    };
    // Heading, buttons and note; the folder picture sits above them when there is room.
    let rows = theme::LINE_HEIGHT_HEADING + note_h + theme::CONTROL_HEIGHT;
    let folder_h = 40.0 + theme::SPACE_2;
    // A short sheet (720 × 560 at 150%, notices over it) keeps the note, which §4.1 shows
    // at all times, above the execution bar with a step of air: the picture goes first, as
    // in Convert's empty state, then the two gaps shrink.
    let show_folder = height >= rows + 2.0 * theme::SPACE_4 + folder_h + 2.0 * theme::SPACE_4;
    let gap = if show_folder {
        theme::SPACE_4
    } else {
        ((height - rows - theme::SPACE_2 - theme::SPACE_2) / 2.0)
            .clamp(theme::SPACE_1, theme::SPACE_4)
    };
    let content_h = rows + 2.0 * gap + if show_folder { folder_h } else { 0.0 };
    let top = (height * 0.3)
        .min(height - content_h - theme::SPACE_3)
        .max(0.0);
    let size = vec2(ui.available_width(), height);
    let bottom = ui.cursor().top() + height;
    ui.allocate_ui_with_layout(size, Layout::top_down(Align::Center), |ui| {
        ui.set_min_size(size);
        ui.spacing_mut().item_spacing.y = 0.0;
        if top > 0.0 {
            ui.add_space(top);
        }
        if show_folder {
            let (icon_rect, _) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::hover());
            paint_folder(
                ui,
                icon_rect.center(),
                if hovering { p.signal } else { p.text_secondary },
            );
            ui.add_space(theme::SPACE_2);
        }
        ui.label(theme::text_heading(
            "音声ファイルやフォルダーをここへドロップ",
            p.text_primary,
        ));
        ui.add_space(gap);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            ui.add_space((ui.available_width() - 264.0).max(0.0) / 2.0);
            let files = button(ui, "ファイルを選ぶ", Tone::Neutral, enabled);
            describe(&files, "音声ファイルを追加 (Ctrl+O)");
            if files.clicked() {
                actions.push(Action::PickMetadataFiles);
            }
            let folder = button(ui, "フォルダーを選ぶ", Tone::Neutral, enabled);
            describe(&folder, "フォルダーを追加 (Ctrl+Shift+O)");
            if folder.clicked() {
                actions.push(Action::PickMetadataFolder);
            }
        });
        ui.add_space(gap);
        ui.add(
            egui::Label::new(theme::text_body_fitted(ui, NOTE, avail_w, p.text_secondary)).wrap(),
        );
        add_end_air(ui, bottom);
    });
}
