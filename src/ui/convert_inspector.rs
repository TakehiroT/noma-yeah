//! Permanent right-hand inspector (320 px wide, overlay below 900 px) for the
//! Convert workspace (`docs/ARCHITECTURE.md` §11 & §19).
//!
//! Displays either:
//! - The detail settings panel when "詳細設定…" is active (§4.9),
//! - A read-only output report when completed tracks are selected (A15), or
//! - Unified 3-state artwork + tag controls for "すべての曲" (common batch layer)
//!   or the selected editable track(s) (individual override layer).

use std::collections::BTreeSet;
use std::sync::Arc;

use egui::accesskit::Role;
use egui::text::{LayoutJob, TextFormat};
use egui::{
    pos2, vec2, Align, Align2, Frame, Id, Layout, Margin, Rect, RichText, Sense, Stroke, Ui,
    UiBuilder, WidgetInfo,
};

use super::metadata_inspector::{
    attention_line, audio_stream_rows, kv_row, short_mime, InspectorState,
};
use super::playback_bar::{row_play_button, RowPlayState};
use super::queue::{
    auto_notice_block, button, button_width, convert_track_playback_request, describe,
    format_silence_edge_detail, icon_button, is_ogg_tags_disabled, menu_item_button, paint_close,
    paint_image, paint_menu_dots, Tone,
};
use super::settings::{
    disclosure, parse_fullwidth_u32, section_divider, show_advanced_panel, small,
};
use super::theme;
use super::{Action, ArtworkPickerTarget, ArtworkPreviewCache, Run};
use crate::format::{format_bytes, format_duration, middle_ellipsis};
use crate::metadata::model::{
    ArtworkTargetFormat, FieldPatch, ImageInput, PicturePatch, PictureSlot, TagPatch, TrackMetadata,
};
use crate::selection::filename_from_path;
use crate::session::playback::{PlaybackCommand, PlaybackSession, PlaybackTrackKey};
use crate::session::{
    Command, EditScope, EntryId, FormatSet, InputMetadata, MetadataFieldKey, ResolvedField,
    ResolvedTrackMetadata, Session, Settings, SilenceOutcome, SlotState, TagLayer, TrackRow,
};

/// Renders the Convert workspace right-hand inspector panel (flat `bg.surface`, no outer card border; C1).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_convert_inspector(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &mut Settings,
    playback: &PlaybackSession,
    run: Run,
    wide: bool,
    advanced_open: &mut bool,
    narrow_inspector_open: &mut bool,
    state: &mut InspectorState,
    artwork_previews: &ArtworkPreviewCache,
    actions: &mut Vec<Action>,
) {
    if *advanced_open {
        show_advanced_panel(ui, settings, run, advanced_open);
        return;
    }

    let p = theme::palette(ui.ctx());
    let locked = run.locked();

    let selected_rows: Vec<&TrackRow<'_>> = rows
        .iter()
        .filter(|r| session.selection.contains(r.id))
        .collect();
    let readonly_selected = !selected_rows.is_empty() && selected_rows.iter().all(|r| !r.editable);
    let readonly_all =
        selected_rows.is_empty() && !rows.is_empty() && rows.iter().all(|r| !r.editable);
    let readonly_mode = readonly_selected || readonly_all;

    // Header for narrow overlay mode (< 900 px)
    if !wide {
        let (heading, close_label) = if readonly_mode {
            ("変換結果の詳細", "変換結果の詳細を閉じる")
        } else {
            ("タグ調整", "タグ調整を閉じる")
        };
        ui.horizontal(|ui| {
            ui.label(theme::text_heading(heading, p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, close_label, true, paint_close).clicked() {
                    *narrow_inspector_open = false;
                }
            });
        });
        section_divider(ui);
    }

    // The thin bar stays visible, so a cut-off field reads as more below, and a field Tab
    // moves to below the fold scrolls up into view (B1).
    ui.spacing_mut().scroll = theme::scroll_style();
    let area = egui::ScrollArea::vertical()
        .id_salt("convert-inspector-scroll")
        .auto_shrink([false, false]);
    theme::show_following_focus(area, ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;

        // Case 1: Selected tracks exist and NONE of them are editable (completed / error rows; A15)
        if readonly_selected {
            show_readonly_selection_inspector(
                ui,
                &selected_rows,
                true,
                session.last_run_settings.as_ref(),
                playback,
                run,
                actions,
            );
            return;
        }

        // Case 2: Nothing selected, queue has tracks, and ALL tracks are non-editable (all completed/error; A15)
        if readonly_all {
            let all_refs: Vec<&TrackRow<'_>> = rows.iter().collect();
            show_readonly_selection_inspector(
                ui,
                &all_refs,
                false,
                session.last_run_settings.as_ref(),
                playback,
                run,
                actions,
            );
            return;
        }

        // Determine editing scope & target editable rows (§4.4)
        let (scope, target_rows, skipped_non_editable): (EditScope, Vec<&TrackRow<'_>>, usize) =
            if selected_rows.is_empty() {
                let all_editable: Vec<&TrackRow<'_>> = rows.iter().filter(|r| r.editable).collect();
                (EditScope::Batch, all_editable, 0)
            } else {
                let editable: Vec<&TrackRow<'_>> = selected_rows
                    .iter()
                    .copied()
                    .filter(|r| r.editable)
                    .collect();
                let skipped = selected_rows.len().saturating_sub(editable.len());
                let ids: Vec<EntryId> = editable.iter().map(|r| r.id).collect();
                (EditScope::Tracks(ids), editable, skipped)
            };

        // Editing target segmented scope switch + clear visual target card (v2 §2.6 #2, AC8c)
        let editable_rows: Vec<&TrackRow<'_>> = rows.iter().filter(|r| r.editable).collect();
        let editable_total = editable_rows.len();
        let first_editable_id = editable_rows.first().map(|r| r.id);
        let selected_editable_count = match &scope {
            EditScope::Batch => 0,
            EditScope::Tracks(ids) => ids.len(),
        };

        show_scope_segmented_switch(
            ui,
            matches!(scope, EditScope::Batch),
            editable_total,
            selected_editable_count,
            first_editable_id,
            actions,
        );

        match &scope {
            EditScope::Batch => {
                scope_target_card(ui, p.edited, |ui| {
                    ui.label(theme::text_small(
                        format!(
                            "すべての曲（全 {editable_total} 曲）にまとめて反映（後から追加する曲にも適用）"
                        ),
                        p.text_secondary,
                    ));
                });
            }
            EditScope::Tracks(ids) if ids.len() == 1 => {
                let row = target_rows[0];
                scope_target_card(ui, p.signal, |ui| {
                    theme::truncated_label(
                        ui,
                        theme::text_emphasis(
                            format!("{} だけを編集中", row.primary.source.name),
                            p.text_primary,
                        ),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        let back_btn = button(ui, "全曲共通に戻る", Tone::Neutral, true);
                        describe(&back_btn, "選択を解除して全曲共通の編集へ戻ります");
                        if back_btn.clicked() {
                            actions.push(Action::Session(Command::ClearSelection));
                        }
                        // Show mini play button inside inspector when narrow TagAdjust hides the table play column (< 620 pt; design §2.2).
                        if ui.ctx().content_rect().width()
                            < super::queue::TAG_ADJUST_PLAY_COL_MIN_WIDTH
                        {
                            let req = convert_track_playback_request(
                                row,
                                settings,
                                session.last_run_settings.as_ref(),
                                None,
                            );
                            let play_enabled =
                                req.is_some() && !matches!(run, Run::Running | Run::Stopping);
                            let play_reason = if matches!(run, Run::Running | Run::Stopping) {
                                Some("変換の実行中は試聴できません")
                            } else if req.is_none() {
                                Some("この項目は試聴できません")
                            } else {
                                None
                            };
                            let play_state = RowPlayState::for_track(
                                playback,
                                &PlaybackTrackKey::ConvertTrack(row.id),
                            );
                            let play_resp = row_play_button(
                                ui,
                                &row.primary.source.name,
                                play_state,
                                play_enabled,
                                play_reason,
                                Sense::click(),
                                false,
                            );
                            if play_resp.clicked() {
                                if let Some(request) = req {
                                    actions.push(Action::Playback(PlaybackCommand::PlayTrack(
                                        request,
                                    )));
                                }
                            }
                        }
                    });
                });
                if let Some(path) = &row.primary.source.path {
                    let full = path.display().to_string();
                    let short = super::confirm::middle_ellipsis_to_width(
                        ui,
                        &full,
                        theme::font_small(),
                        ui.available_width().max(120.0),
                    );
                    theme::hover_text(ui.label(theme::text_small(short, p.text_tertiary)), full);
                }
                match &row.primary.input_metadata {
                    InputMetadata::Loaded(snap) => audio_stream_rows(ui, &snap.audio_info),
                    InputMetadata::Pending => {
                        ui.label(theme::text_small("タグを読み込み中…", p.text_tertiary));
                    }
                    InputMetadata::Failed(_) => {
                        attention_line(ui, "注意: 入力タグを読めませんでした");
                    }
                }
            }
            EditScope::Tracks(ids) => {
                scope_target_card(ui, p.signal, |ui| {
                    ui.label(theme::text_emphasis(
                        format!("選択した {} 曲をまとめて編集中", ids.len()),
                        p.text_primary,
                    ));
                    ui.label(theme::text_small(
                        "選んだ曲だけに反映します",
                        p.text_secondary,
                    ));
                    let back_btn = button(ui, "全曲共通に戻る", Tone::Neutral, true);
                    describe(&back_btn, "選択を解除して全曲共通の編集へ戻ります");
                    if back_btn.clicked() {
                        actions.push(Action::Session(Command::ClearSelection));
                    }
                });
            }
        }
        if skipped_non_editable > 0 {
            small(
                ui,
                &format!("完了・エラー行（{skipped_non_editable} 件）は編集対象外です。"),
                p.text_tertiary,
            );
        }

        // OGG-only tag-less guard (§4.9: disable editing; bar above sheet holds the quick action so wording isn't duplicated, C10)
        if is_ogg_tags_disabled(settings) {
            section_divider(ui);
            ui.label(theme::text_emphasis("タグ編集オフ", p.text_primary));
            small(
                ui,
                "詳細設定の「OGG タグ出力」から書き込みを有効にできます。",
                p.text_secondary,
            );
            return;
        }

        let summary =
            get_or_compute_inspector_summary(ui.ctx(), session, &target_rows, &scope, settings);
        let enabled = !locked;

        // Track-level C2PA automatic-processing indicator (neutral `[自動]` pill when removing;
        // amber warning only when user explicitly opted to keep C2PA; v2 §2.4 #3, §3.2, AC7, AC12).
        if summary.artwork.c2pa_count > 0 {
            let c2pa_count = summary.artwork.c2pa_count;
            if settings.keep_c2pa {
                attention_line(
                    ui,
                    &format!("注意: {c2pa_count} 曲の AI 来歴情報（C2PA）を変換後も保持します"),
                );
            } else {
                auto_notice_block(
                    ui,
                    &format!("AI 来歴情報（C2PA）を除去（{c2pa_count} 曲）"),
                    Some(
                        "生成 AI ツールが付与した来歴データを出力ファイルから取り除きます（詳細設定で残せます）",
                    ),
                );
            }
        }

        section_divider(ui);

        // Artwork section (§4.2 wireframe & §4.3.2)
        convert_inspector_artwork(
            ui,
            &scope,
            &target_rows,
            &summary.artwork,
            state,
            artwork_previews,
            enabled,
            actions,
        );

        section_divider(ui);

        // Primary tag fields (always visible; v3 §3.5: 4 px label->field, 16 px field->next label)
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;
            inspector_text_field(
                ui,
                "タイトル",
                MetadataFieldKey::Title,
                &scope,
                &summary.title,
                |p, fp| p.title = fp,
                enabled,
                false,
                actions,
            );
            inspector_text_field(
                ui,
                "アーティスト",
                MetadataFieldKey::Artist,
                &scope,
                &summary.artist,
                |p, fp| p.artist = fp,
                enabled,
                false,
                actions,
            );
            inspector_text_field(
                ui,
                "アルバム",
                MetadataFieldKey::Album,
                &scope,
                &summary.album,
                |p, fp| p.album = fp,
                enabled,
                false,
                actions,
            );
            inspector_u32_field(
                ui,
                "トラック",
                MetadataFieldKey::TrackNumber,
                &scope,
                &summary.track_number,
                |p, fp| p.track_number = fp,
                enabled,
                actions,
            );
        });

        section_divider(ui);

        // Collapsible "そのほかの項目" (§4.2 wireframe)
        disclosure(ui, "そのほかの項目", &mut state.convert_advanced_open);
        if state.convert_advanced_open {
            ui.add_space(theme::GAP_RELATED);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;
                ui.columns(2, |cols| {
                    inspector_u32_field(
                        &mut cols[0],
                        "総トラック",
                        MetadataFieldKey::TrackTotal,
                        &scope,
                        &summary.track_total,
                        |p, fp| p.track_total = fp,
                        enabled,
                        actions,
                    );
                    inspector_text_field(
                        &mut cols[1],
                        "年 / 日付",
                        MetadataFieldKey::Date,
                        &scope,
                        &summary.date,
                        |p, fp| p.date = fp,
                        enabled,
                        false,
                        actions,
                    );
                });
                inspector_text_field(
                    ui,
                    "アルバムアーティスト",
                    MetadataFieldKey::AlbumArtist,
                    &scope,
                    &summary.album_artist,
                    |p, fp| p.album_artist = fp,
                    enabled,
                    false,
                    actions,
                );
                inspector_text_field(
                    ui,
                    "ジャンル",
                    MetadataFieldKey::Genre,
                    &scope,
                    &summary.genre,
                    |p, fp| p.genre = fp,
                    enabled,
                    false,
                    actions,
                );
                inspector_text_field(
                    ui,
                    "コメント",
                    MetadataFieldKey::Comment,
                    &scope,
                    &summary.comment,
                    |p, fp| p.comment = fp,
                    enabled,
                    false,
                    actions,
                );
                ui.columns(2, |cols| {
                    inspector_u32_field(
                        &mut cols[0],
                        "ディスク",
                        MetadataFieldKey::DiscNumber,
                        &scope,
                        &summary.disc_number,
                        |p, fp| p.disc_number = fp,
                        enabled,
                        actions,
                    );
                    inspector_u32_field(
                        &mut cols[1],
                        "総ディスク",
                        MetadataFieldKey::DiscTotal,
                        &scope,
                        &summary.disc_total,
                        |p, fp| p.disc_total = fp,
                        enabled,
                        actions,
                    );
                });
                inspector_text_field(
                    ui,
                    "作曲者",
                    MetadataFieldKey::Composer,
                    &scope,
                    &summary.composer,
                    |p, fp| p.composer = fp,
                    enabled,
                    false,
                    actions,
                );
                ui.columns(2, |cols| {
                    inspector_u32_field(
                        &mut cols[0],
                        "BPM",
                        MetadataFieldKey::Bpm,
                        &scope,
                        &summary.bpm,
                        |p, fp| p.bpm = fp,
                        enabled,
                        actions,
                    );
                    inspector_text_field(
                        &mut cols[1],
                        "キー",
                        MetadataFieldKey::InitialKey,
                        &scope,
                        &summary.initial_key,
                        |p, fp| p.initial_key = fp,
                        enabled,
                        false,
                        actions,
                    );
                });
                inspector_text_field(
                    ui,
                    "著作権",
                    MetadataFieldKey::Copyright,
                    &scope,
                    &summary.copyright,
                    |p, fp| p.copyright = fp,
                    enabled,
                    false,
                    actions,
                );
                inspector_text_field(
                    ui,
                    "レーベル / 発行元",
                    MetadataFieldKey::Publisher,
                    &scope,
                    &summary.publisher,
                    |p, fp| p.publisher = fp,
                    enabled,
                    false,
                    actions,
                );
                inspector_text_field(
                    ui,
                    "ISRC",
                    MetadataFieldKey::Isrc,
                    &scope,
                    &summary.isrc,
                    |p, fp| p.isrc = fp,
                    enabled,
                    false,
                    actions,
                );
                inspector_text_field(
                    ui,
                    "エンコーダー",
                    MetadataFieldKey::Encoder,
                    &scope,
                    &summary.encoder,
                    |p, fp| p.encoder = fp,
                    enabled,
                    false,
                    actions,
                );
                inspector_text_field(
                    ui,
                    "歌詞",
                    MetadataFieldKey::Lyrics,
                    &scope,
                    &summary.lyrics,
                    |p, fp| p.lyrics = fp,
                    enabled,
                    true,
                    actions,
                );
            });

            // Extended / custom tags
            section_divider(ui);
            let custom_label = format!("拡張タグ ({} 件)", summary.custom.len());
            disclosure(ui, &custom_label, &mut state.convert_custom_open);
            if state.convert_custom_open {
                ui.add_space(theme::GAP_RELATED);
                convert_custom_tags_editor(
                    ui,
                    &scope,
                    &summary.custom,
                    &mut state.convert_new_custom_key,
                    &mut state.convert_new_custom_val,
                    enabled,
                    actions,
                );
            }
        }

        let has_any_patch =
            !session.batch_metadata_patch.is_empty() || !session.metadata_overrides.is_empty();
        if has_any_patch {
            section_divider(ui);
            if button(ui, "タグの変更をすべて元に戻す", Tone::Neutral, enabled).clicked()
            {
                actions.push(Action::Session(Command::ClearMetadataPatches));
            }
        }
    });
}

/// Right-side foreground detail drawer opened when clicking a completed/error row in
/// `ConvertViewMode::ConvertFocus` (v2 §2.7 #3).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_convert_detail_drawer(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    playback: &PlaybackSession,
    run: Run,
    open: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    ui.horizontal(|ui| {
        ui.label(theme::text_heading("変換結果の詳細", p.text_primary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if icon_button(ui, "変換結果の詳細を閉じる", true, paint_close).clicked() {
                *open = false;
            }
        });
    });
    section_divider(ui);

    let inner_w = ui.available_width();
    let selected_rows: Vec<&TrackRow<'_>> = rows
        .iter()
        .filter(|r| session.selection.contains(r.id))
        .collect();
    ui.spacing_mut().scroll = theme::scroll_style();
    let area = egui::ScrollArea::vertical()
        .id_salt("convert-detail-drawer-scroll")
        .max_width(inner_w)
        .auto_shrink([false, false]);
    theme::show_following_focus(area, ui, |ui| {
        let content_w = ui.available_width().min(inner_w);
        ui.set_width(content_w);
        ui.set_max_width(content_w);
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;
        if !selected_rows.is_empty() {
            show_readonly_selection_inspector(
                ui,
                &selected_rows,
                true,
                session.last_run_settings.as_ref(),
                playback,
                run,
                actions,
            );
        } else {
            let all_refs: Vec<&TrackRow<'_>> = rows.iter().collect();
            show_readonly_selection_inspector(
                ui,
                &all_refs,
                false,
                session.last_run_settings.as_ref(),
                playback,
                run,
                actions,
            );
        }
    });
}

/// Renders a key/value row whose value wraps cleanly inside the narrow detail drawer
/// without expanding the drawer horizontally (C2/H3, §2.7 #3).
fn wrapped_kv_row(
    ui: &mut Ui,
    key: &str,
    value: &str,
    value_color: egui::Color32,
    break_anywhere: bool,
) {
    let p = theme::palette(ui.ctx());
    let avail = ui.available_width();
    let key_w = 88.0;
    let val_w = (avail - key_w - theme::SPACE_2).max(60.0);
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 18.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            ui.allocate_ui_with_layout(
                vec2(key_w, 18.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_width(key_w);
                    theme::truncated_label(ui, theme::text_small(key, p.text_tertiary));
                },
            );
            let mut job = LayoutJob::single_section(
                value.to_owned(),
                TextFormat::simple(theme::font_small(), value_color),
            );
            job.wrap.max_width = val_w;
            job.wrap.break_anywhere = break_anywhere;
            let galley = ui.painter().layout_job(job);
            ui.add(egui::Label::new(galley));
        });
    });
}

/// Read-only output report inspector shown when only completed/error rows are active (A15, C8, v2 §2.7 #3).
#[allow(clippy::too_many_arguments)]
fn show_readonly_selection_inspector(
    ui: &mut Ui,
    selected: &[&TrackRow<'_>],
    explicit_selection: bool,
    last_run_settings: Option<&Settings>,
    playback: &PlaybackSession,
    run: Run,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let locked = run.locked();

    ui.label(theme::text_small(
        if explicit_selection {
            "選択中の項目"
        } else {
            "変換結果"
        },
        p.text_tertiary,
    ));
    if selected.len() == 1 {
        let row = selected[0];
        theme::truncated_label(
            ui,
            theme::text_emphasis(&row.primary.source.name, p.text_primary),
        );
        if row.is_completed {
            ui.label(theme::text_small(
                "変換済み（再編集不可）",
                p.text_secondary,
            ));
        } else if row
            .formats
            .iter()
            .any(|f| matches!(f.state, SlotState::Processing))
        {
            ui.label(theme::text_small("変換中…", p.signal));
        } else if !row.failures.is_empty() {
            ui.label(theme::text_small("変換失敗（再編集不可）", p.danger));
        } else if locked {
            ui.label(theme::text_small("変換待ち…", p.text_secondary));
        }
        if let Some(silence) = row.silence_result(last_run_settings) {
            match silence.outcome {
                SilenceOutcome::Normalized { head, tail, .. } => {
                    wrapped_kv_row(
                        ui,
                        "冒頭無音",
                        &format_silence_edge_detail(head),
                        p.text_primary,
                        false,
                    );
                    wrapped_kv_row(
                        ui,
                        "末尾無音",
                        &format_silence_edge_detail(tail),
                        p.text_primary,
                        false,
                    );
                }
                SilenceOutcome::Skipped => {
                    wrapped_kv_row(
                        ui,
                        "無音正規化",
                        "オフ（無音はそのまま）",
                        p.text_secondary,
                        false,
                    );
                }
            }
        }

        // Per-format structured output details (key/value pairs, NO middot chains; C8)
        for slot in &row.formats {
            if let SlotState::Done(report) = slot.state {
                section_divider(ui);
                let fmt_name = slot.format.extension().to_uppercase();
                let out_name = filename_from_path(std::path::Path::new(&report.output_path));
                let title_extra = theme::CONTROL_HEIGHT + theme::SPACE_2;
                let short_out = super::confirm::middle_ellipsis_to_width(
                    ui,
                    &out_name,
                    theme::font_emphasis(),
                    (ui.available_width() - 64.0 - title_extra).max(60.0),
                );
                let row_w = ui.available_width();
                ui.horizontal(|ui| {
                    ui.set_width(row_w);
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let lbl_w = (row_w - theme::CONTROL_HEIGHT - theme::SPACE_2).max(60.0);
                    ui.allocate_ui_with_layout(
                        vec2(lbl_w, theme::CONTROL_HEIGHT),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(lbl_w);
                            ui.set_max_width(lbl_w);
                            theme::hover_text(
                                ui.add(
                                    egui::Label::new(theme::text_emphasis(
                                        format!("{fmt_name} — {short_out}"),
                                        p.text_primary,
                                    ))
                                    .truncate()
                                    .show_tooltip_when_elided(false),
                                ),
                                &report.output_path,
                            );
                        },
                    );
                    let play_enabled = !matches!(run, Run::Running | Run::Stopping);
                    let play_reason = (!play_enabled).then_some("変換の実行中は試聴できません");
                    let play_state = RowPlayState::for_completed_format(
                        playback,
                        &PlaybackTrackKey::ConvertTrack(row.id),
                        slot.format,
                    );
                    let play_resp = row_play_button(
                        ui,
                        &out_name,
                        play_state,
                        play_enabled,
                        play_reason,
                        Sense::click(),
                        false,
                    );
                    if play_resp.clicked() {
                        if let Some(req) = convert_track_playback_request(
                            row,
                            &Settings::default(),
                            last_run_settings,
                            Some(slot.format),
                        ) {
                            actions.push(Action::Playback(PlaybackCommand::PlayTrack(req)));
                        }
                    }
                });

                let mut size_str = format!(
                    "{} → {}",
                    format_bytes(row.primary.size),
                    format_bytes(report.output_size_bytes)
                );
                if row.primary.size > report.output_size_bytes {
                    let pct = ((1.0 - report.output_size_bytes as f64 / row.primary.size as f64)
                        * 100.0)
                        .round();
                    size_str.push_str(&format!("（{pct}%削減）"));
                }
                kv_row(ui, "容量", &size_str, p.success);

                let dur_str = format!(
                    "{} → {}",
                    format_duration(report.original_duration_ms as f64 / 1000.0),
                    format_duration(report.resulting_duration_ms as f64 / 1000.0)
                );
                kv_row(ui, "長さ", &dur_str, p.text_primary);
                wrapped_kv_row(ui, "出力パス", &report.output_path, p.text_secondary, true);

                let (rate, channels) = report
                    .ogg
                    .as_ref()
                    .map_or((report.sample_rate, report.channels), |ogg| {
                        (ogg.sample_rate, ogg.channels)
                    });
                // Only PCM outputs keep a bit depth; MP3 and Vorbis have none.
                let pcm = report.output_format == "wav" || report.output_format == "flac";
                audio_stream_rows(
                    ui,
                    &crate::metadata::AudioStreamInfo {
                        sample_rate: Some(rate),
                        channels: Some(channels),
                        bits_per_sample: pcm.then_some(report.bits_per_sample),
                        bitrate_kbps: None,
                        duration_ms: None,
                    },
                );

                if let Some(ogg) = &report.ogg {
                    kv_row(
                        ui,
                        "形式",
                        &format!("Vorbis q{}", ogg.quality),
                        p.text_primary,
                    );
                }
                if report.output_format == "mp3" {
                    match (report.mp3_bitrate_kbps, report.mp3_vbr_quality) {
                        (Some(kbps), _) => kv_row(
                            ui,
                            "ビットレート",
                            &format!("CBR {kbps} kbps"),
                            p.text_primary,
                        ),
                        (None, Some(q)) => {
                            kv_row(ui, "ビットレート", &format!("VBR q{q}"), p.text_primary)
                        }
                        (None, None) => {}
                    }
                    if report.mp3_resampled_to_48khz == Some(true) {
                        kv_row(ui, "変換", "48 kHz にリサンプル済み", p.warning_text);
                    }
                }
                if let Some(rms) = report.fade_out_detect_rms_dbfs {
                    let fade_val = if report.fade_out_applied == Some(true) {
                        format!("適用 ({rms:.1} dBFS)")
                    } else {
                        format!("スキップ ({rms:.1} dBFS)")
                    };
                    kv_row(ui, "フェード", &fade_val, p.text_primary);
                }
                if report.metadata_written {
                    kv_row(ui, "タグ", "書き込み済み", p.text_primary);
                }
                if report.artwork_embedded {
                    kv_row(ui, "ジャケット", "埋め込み済み", p.text_primary);
                }
                if report.c2pa_removed {
                    kv_row(ui, "C2PA", "除去済み", p.text_primary);
                }
            }
        }

        for fail in &row.failures {
            section_divider(ui);
            let format = fail
                .format
                .map(|f| format!(" ({})", f.extension().to_uppercase()))
                .unwrap_or_default();
            ui.add(
                egui::Label::new(theme::text_small(
                    format!("失敗{format}: {}", fail.error.reason_ja()),
                    p.danger,
                ))
                .wrap(),
            );
        }

        section_divider(ui);
        let mut row_buttons: Vec<(&'static str, Action)> = Vec::new();
        if explicit_selection {
            if let Some(out) = &row.first_output_path {
                row_buttons.push(("この曲のフォルダーを開く", Action::Reveal(out.clone())));
            }
            if !row.done_output_paths.is_empty() {
                row_buttons.push((
                    "この曲のタグを編集",
                    Action::SendPathsToMetadata(row.done_output_paths.clone()),
                ));
            }
        }
        if !locked && row.can_requeue() {
            row_buttons.push((
                "変換待ちに戻す",
                Action::Session(Command::RequeueTrack(row.id)),
            ));
        }
        if !locked {
            row_buttons.push(("一覧から外す", Action::Session(Command::Remove(row.id))));
        }
        let max_row_w = ui.available_width().max(120.0);
        let gap = theme::SPACE_2;
        while !row_buttons.is_empty() {
            let mut count = 1;
            let mut used = button_width(ui, row_buttons[0].0, Tone::Neutral);
            while count < row_buttons.len() {
                let next_w = button_width(ui, row_buttons[count].0, Tone::Neutral);
                if used + gap + next_w <= max_row_w {
                    used += gap + next_w;
                    count += 1;
                } else {
                    break;
                }
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (label, act) in row_buttons.drain(..count) {
                    if button(ui, label, Tone::Neutral, true).clicked() {
                        actions.push(act);
                    }
                }
            });
        }
    } else if explicit_selection {
        let all_done_paths: Vec<std::path::PathBuf> = selected
            .iter()
            .flat_map(|r| r.done_output_paths.iter().cloned())
            .collect();
        let any_active = locked
            || selected.iter().any(|r| {
                r.formats
                    .iter()
                    .any(|f| matches!(f.state, SlotState::Processing))
            });
        ui.label(theme::text_emphasis(
            if any_active {
                format!("処理対象 {} 件を選択中", selected.len())
            } else {
                format!("完了・エラー行 {} 件を選択中", selected.len())
            },
            p.text_primary,
        ));
        small(
            ui,
            if any_active {
                "変換が終わるか停止するまでタグは編集できません。"
            } else {
                "変換済みの曲は再編集できません。出力ファイルをタグ編集で開いて修正してください。"
            },
            p.text_secondary,
        );
        if !any_active && !all_done_paths.is_empty() {
            section_divider(ui);
            if button(ui, "選択した出力ファイルのタグを編集", Tone::Neutral, true).clicked()
            {
                actions.push(Action::SendPathsToMetadata(all_done_paths));
            }
        }
    } else {
        let done_count = selected.iter().filter(|r| r.is_completed).count();
        let failed_count = selected.iter().filter(|r| !r.failures.is_empty()).count();
        let processing_count = selected
            .iter()
            .filter(|r| {
                r.formats
                    .iter()
                    .any(|f| matches!(f.state, SlotState::Processing))
            })
            .count();
        let any_output = selected.iter().any(|r| !r.done_output_paths.is_empty());
        let in_progress = locked || processing_count > 0;
        let heading_text = if in_progress {
            if run == Run::Stopping {
                "停止処理中です…".to_owned()
            } else if failed_count > 0 {
                format!(
                    "変換中…（完了 {done_count} / {} 曲、失敗 {failed_count} 曲）",
                    selected.len()
                )
            } else {
                format!("変換中…（完了 {done_count} / {} 曲）", selected.len())
            }
        } else if done_count == selected.len() {
            format!("{done_count} 曲の変換が完了しました")
        } else if failed_count > 0 && done_count > 0 {
            format!("成功 {done_count} 曲、失敗 {failed_count} 曲")
        } else if failed_count > 0 && any_output {
            "一部の変換に失敗しました".to_owned()
        } else if failed_count > 0 {
            format!("{failed_count} 曲の変換に失敗しました")
        } else {
            format!("完了 {done_count} / {} 曲", selected.len())
        };
        ui.label(theme::text_emphasis(heading_text, p.text_primary));
        small(
            ui,
            if in_progress {
                "変換が終わるか停止するまでタグは編集できません。"
            } else {
                "行を選ぶと、形式ごとの結果を確認できます。"
            },
            p.text_secondary,
        );
    }
}

#[derive(Clone)]
struct CachedField<T> {
    agg: AggregatedField<T>,
    changed: bool,
    layer: TagLayer,
}

#[derive(Clone)]
struct CachedArtworkSummary {
    active_patch: Option<PicturePatch>,
    any_changed: bool,
    layer_for_label: TagLayer,
    uniform_input_idx: Option<usize>,
    first_input_idx: Option<usize>,
    mixed_input_pics: bool,
    c2pa_count: usize,
}

#[derive(Clone)]
struct CachedCustomTag {
    key: String,
    value: String,
    mixed: bool,
    changed: bool,
    cleared: bool,
    layer: TagLayer,
}

#[derive(Clone)]
struct ConvertInspectorSummary {
    artwork: CachedArtworkSummary,
    title: CachedField<String>,
    artist: CachedField<String>,
    album: CachedField<String>,
    track_number: CachedField<u32>,
    track_total: CachedField<u32>,
    date: CachedField<String>,
    album_artist: CachedField<String>,
    genre: CachedField<String>,
    comment: CachedField<String>,
    disc_number: CachedField<u32>,
    disc_total: CachedField<u32>,
    composer: CachedField<String>,
    bpm: CachedField<u32>,
    initial_key: CachedField<String>,
    copyright: CachedField<String>,
    publisher: CachedField<String>,
    isrc: CachedField<String>,
    encoder: CachedField<String>,
    lyrics: CachedField<String>,
    custom: Vec<CachedCustomTag>,
}

#[derive(Clone, PartialEq, Eq)]
struct InspectorCacheKey {
    revision: u64,
    formats: FormatSet,
    copy_metadata: bool,
    keep_c2pa: bool,
    scope: EditScope,
}

fn get_or_compute_inspector_summary(
    ctx: &egui::Context,
    session: &Session,
    target_rows: &[&TrackRow<'_>],
    scope: &EditScope,
    settings: &Settings,
) -> Arc<ConvertInspectorSummary> {
    let cache_id = Id::unique("convert-inspector-summary");
    type Cached = (InspectorCacheKey, Arc<ConvertInspectorSummary>);
    let hit = ctx.data(|data| {
        data.get_temp::<Cached>(cache_id).and_then(|(k, v)| {
            (k.revision == session.revision()
                && k.formats == settings.formats
                && k.copy_metadata == settings.copy_metadata
                && k.keep_c2pa == settings.keep_c2pa
                && k.scope == *scope)
                .then_some(v)
        })
    });
    if let Some(summary) = hit {
        return summary;
    }

    let resolved_list: Vec<ResolvedTrackMetadata<'_>> = target_rows
        .iter()
        .map(|r| session.resolve_track(r, settings))
        .collect();
    let batch_patch = if matches!(scope, EditScope::Batch) {
        Some(&session.batch_metadata_patch)
    } else {
        None
    };

    let active_patch: Option<PicturePatch> = match batch_patch {
        Some(bp) if !bp.pictures.is_keep() => Some(bp.pictures.clone()),
        _ => {
            let first = resolved_list.first().map(|r| r.artwork.patch);
            if first.is_some_and(|fp| {
                !fp.is_keep() && resolved_list.iter().all(|r| r.artwork.patch == fp)
            }) {
                first.cloned()
            } else {
                None
            }
        }
    };
    let any_changed =
        active_patch.is_some() || resolved_list.iter().any(|r| r.artwork.is_changed());
    let layer_for_label = if matches!(scope, EditScope::Batch)
        && batch_patch.is_some_and(|b| !b.pictures.is_keep())
    {
        TagLayer::Batch
    } else {
        resolved_list
            .iter()
            .find(|r| r.artwork.is_changed())
            .map_or(TagLayer::Input, |r| r.artwork.layer)
    };
    let first_input_idx = resolved_list
        .first()
        .and_then(|r| r.artwork.input_picture.map(|_| 0));
    let uniform_input_idx = if active_patch.is_none() {
        let first = resolved_list.first().and_then(|r| r.artwork.input_picture);
        match first {
            Some(pic)
                if resolved_list.iter().all(|r| {
                    r.artwork
                        .input_picture
                        .is_some_and(|p2| p2.sha256 == pic.sha256)
                }) =>
            {
                Some(0)
            }
            _ => None,
        }
    } else {
        None
    };
    let mixed_input_pics = active_patch.is_none()
        && !resolved_list.is_empty()
        && uniform_input_idx.is_none()
        && resolved_list
            .iter()
            .any(|r| r.artwork.input_picture.is_some());
    let c2pa_count = target_rows
        .iter()
        .filter(|r| r.primary.input_metadata.has_c2pa())
        .count();

    macro_rules! agg {
        ($field:ident) => {{
            let (agg, changed, layer) =
                aggregate_resolved(&resolved_list, batch_patch.map(|b| &b.$field), |r| {
                    &r.$field
                });
            CachedField {
                agg,
                changed,
                layer,
            }
        }};
    }

    let mut custom_keys: BTreeSet<String> = BTreeSet::new();
    for r in &resolved_list {
        for k in r.custom.keys() {
            custom_keys.insert(k.clone());
        }
    }
    if let Some(bp) = batch_patch {
        for k in bp.custom.keys() {
            custom_keys.insert(TrackMetadata::normalize_custom_key(k));
        }
    }
    let mut custom = Vec::with_capacity(custom_keys.len());
    for key in custom_keys {
        let mut values: Vec<Option<String>> = Vec::new();
        let mut changed = false;
        let mut cleared = false;
        let mut layer = TagLayer::Input;
        if resolved_list.is_empty() {
            if let Some(bp) = batch_patch {
                match bp.custom.get(&key) {
                    Some(FieldPatch::Set(vs)) => {
                        values.push(Some(vs.join("; ")));
                        changed = true;
                        layer = TagLayer::Batch;
                    }
                    Some(FieldPatch::Clear) => {
                        cleared = true;
                        changed = true;
                        layer = TagLayer::Batch;
                    }
                    _ => {}
                }
            }
        } else {
            for r in &resolved_list {
                if let Some(rf) = r.custom.get(&key) {
                    values.push(rf.value.as_ref().map(|v| v.join("; ")));
                    if rf.is_changed() {
                        changed = true;
                        layer = rf.layer;
                    }
                    if rf.cleared {
                        cleared = true;
                    }
                } else {
                    values.push(None);
                }
            }
        }
        let first = values.first().cloned().unwrap_or(None);
        let mixed = values.iter().any(|v| v != &first);
        let value = if mixed {
            String::new()
        } else {
            first.unwrap_or_default()
        };
        custom.push(CachedCustomTag {
            key,
            value,
            mixed,
            changed,
            cleared,
            layer,
        });
    }

    let summary = Arc::new(ConvertInspectorSummary {
        artwork: CachedArtworkSummary {
            active_patch,
            any_changed,
            layer_for_label,
            uniform_input_idx,
            first_input_idx,
            mixed_input_pics,
            c2pa_count,
        },
        title: agg!(title),
        artist: agg!(artist),
        album: agg!(album),
        track_number: agg!(track_number),
        track_total: agg!(track_total),
        date: agg!(date),
        album_artist: agg!(album_artist),
        genre: agg!(genre),
        comment: agg!(comment),
        disc_number: agg!(disc_number),
        disc_total: agg!(disc_total),
        composer: agg!(composer),
        bpm: agg!(bpm),
        initial_key: agg!(initial_key),
        copyright: agg!(copyright),
        publisher: agg!(publisher),
        isrc: agg!(isrc),
        encoder: agg!(encoder),
        lyrics: agg!(lyrics),
        custom,
    });
    let key = InspectorCacheKey {
        revision: session.revision(),
        formats: settings.formats,
        copy_metadata: settings.copy_metadata,
        keep_c2pa: settings.keep_c2pa,
        scope: scope.clone(),
    };
    ctx.data_mut(|data| data.insert_temp(cache_id, (key, Arc::clone(&summary))));
    summary
}

// ---------------------------------------------------------------------------
// Artwork Section (§4.2 wireframe, §4.3.2, U10)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn convert_inspector_artwork(
    ui: &mut Ui,
    scope: &EditScope,
    target_rows: &[&TrackRow<'_>],
    summary: &CachedArtworkSummary,
    state: &mut InspectorState,
    artwork_previews: &ArtworkPreviewCache,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let picker_target = match scope {
        EditScope::Batch => ArtworkPickerTarget::ConvertBatch,
        EditScope::Tracks(ids) => ArtworkPickerTarget::ConvertTracks(ids.clone()),
    };

    let active_patch = summary.active_patch.as_ref();
    let any_changed = summary.any_changed;
    let layer_for_label = summary.layer_for_label;
    let slot_at = |idx: Option<usize>| -> Option<&PictureSlot> {
        let i = idx?;
        target_rows
            .get(i)?
            .primary
            .input_metadata
            .metadata()?
            .pictures
            .first()
    };
    let uniform_input_pic = slot_at(summary.uniform_input_idx);
    let first_input_pic = slot_at(summary.first_input_idx);
    let mixed_input_pics = summary.mixed_input_pics;

    // Section title row with change indicator dot
    field_header_row(
        ui,
        "ジャケット",
        any_changed,
        matches!(active_patch, Some(PicturePatch::ClearAll)),
        layer_for_label,
    );

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_3;

        // 72 × 72 thumbnail slot (RADIUS_ARTWORK = 2 px, 4 px grid multiple; B3)
        let (thumb_rect, thumb_resp) = ui.allocate_exact_size(vec2(72.0, 72.0), Sense::click());
        thumb_resp
            .widget_info(|| WidgetInfo::labeled(Role::Button, enabled, "ジャケット画像を選択"));
        if thumb_resp.clicked() && enabled {
            actions.push(Action::PickArtworkFile {
                target: picker_target.clone(),
            });
        }
        let border = if thumb_resp.hovered() && enabled {
            p.signal
        } else {
            p.line_control
        };
        ui.painter().rect(
            thumb_rect,
            theme::RADIUS_ARTWORK,
            p.bg_base,
            Stroke::new(theme::hair(ui.ctx()), border),
            egui::StrokeKind::Inside,
        );
        if thumb_resp.has_focus() {
            theme::focus_ring(ui, thumb_rect, theme::RADIUS_ARTWORK);
        }

        let mut dim_line = String::new();
        let mut format_line = String::new();

        match active_patch {
            Some(PicturePatch::ClearAll) => {
                paint_image(ui, thumb_rect.center(), p.danger);
                dim_line = "変換するときに消す".to_owned();
            }
            Some(PicturePatch::OptimizeExisting { optimize }) => {
                if let Some(slot) = uniform_input_pic.or(first_input_pic) {
                    if let Some(tex) = state.textures.get_or_load(ui.ctx(), slot) {
                        paint_fit_image(ui, thumb_rect.shrink(2.0), tex);
                    } else {
                        paint_image(ui, thumb_rect.center(), p.text_secondary);
                    }
                } else {
                    paint_image(ui, thumb_rect.center(), p.text_secondary);
                }
                dim_line = format!("最適化 {}px", optimize.max_dimension.unwrap_or(1000));
                format_line = match optimize.target_format {
                    ArtworkTargetFormat::Jpeg => "JPEG".to_owned(),
                    ArtworkTargetFormat::Png => "PNG".to_owned(),
                    ArtworkTargetFormat::Keep => "形式維持".to_owned(),
                };
            }
            Some(
                PicturePatch::ReplaceFront { image, .. }
                | PicturePatch::ReplaceAll { image, .. }
                | PicturePatch::Add { image, .. },
            ) => match image {
                ImageInput::Path { path } => {
                    if let Some(prev) = artwork_previews.get(path) {
                        if let Some(tex) =
                            state
                                .textures
                                .get_or_load_bytes(ui.ctx(), &prev.sha256, &prev.bytes)
                        {
                            paint_fit_image(ui, thumb_rect.shrink(2.0), tex);
                        } else {
                            paint_image(ui, thumb_rect.center(), p.signal);
                        }
                        if let (Some(w), Some(h)) = (prev.width, prev.height) {
                            dim_line = format!("{w}×{h}");
                        }
                        format_line = format!(
                            "{} {}",
                            short_mime(&prev.mime_type),
                            format_bytes(prev.byte_len as u64)
                        );
                    } else {
                        paint_image(ui, thumb_rect.center(), p.signal);
                        dim_line = middle_ellipsis(&filename_from_path(path), 18);
                        format_line = "差し替え予定".to_owned();
                    }
                }
                ImageInput::Bytes { bytes, mime_type } => {
                    let key = format!("convert-bytes-{}", bytes.len());
                    if let Some(tex) = state.textures.get_or_load_bytes(ui.ctx(), &key, bytes) {
                        let sz = tex.resolution();
                        dim_line = format!("{}×{}", sz[0], sz[1]);
                        paint_fit_image(ui, thumb_rect.shrink(2.0), tex);
                    } else {
                        paint_image(ui, thumb_rect.center(), p.signal);
                    }
                    format_line = format!(
                        "{} {}",
                        short_mime(mime_type.as_deref().unwrap_or("image/png")),
                        format_bytes(bytes.len() as u64)
                    );
                }
                ImageInput::Base64 { .. } => {
                    paint_image(ui, thumb_rect.center(), p.signal);
                    dim_line = "画像を設定中".to_owned();
                }
            },
            _ => {
                if let Some(slot) = uniform_input_pic {
                    if let Some(tex) = state.textures.get_or_load(ui.ctx(), slot) {
                        paint_fit_image(ui, thumb_rect.shrink(2.0), tex);
                    } else {
                        paint_image(ui, thumb_rect.center(), p.text_secondary);
                    }
                    if let (Some(w), Some(h)) = (slot.width, slot.height) {
                        dim_line = format!("{w}×{h}");
                    }
                    format_line = format!(
                        "{} {}",
                        short_mime(&slot.mime_type),
                        format_bytes(slot.byte_len as u64)
                    );
                } else if mixed_input_pics {
                    paint_image(ui, thumb_rect.center(), p.text_secondary);
                    dim_line = "（曲ごとに異なる）".to_owned();
                } else {
                    paint_image(ui, thumb_rect.center(), p.line_control);
                    dim_line = "ジャケットなし".to_owned();
                }
            }
        }

        // Right column next to thumbnail: metadata + compact buttons
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::SPACE_1;
            if !dim_line.is_empty() {
                let col = if matches!(active_patch, Some(PicturePatch::ClearAll)) {
                    p.danger
                } else if dim_line == "ジャケットなし" || dim_line == "（曲ごとに異なる）"
                {
                    p.text_tertiary
                } else {
                    p.text_primary
                };
                ui.label(theme::text_small(dim_line, col));
            }
            if !format_line.is_empty() {
                ui.label(theme::text_small(format_line, p.text_secondary));
            }
            ui.add_space(theme::SPACE_1);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                if button(ui, "選ぶ", Tone::Neutral, enabled).clicked() {
                    actions.push(Action::PickArtworkFile {
                        target: picker_target.clone(),
                    });
                }
                if button(ui, "貼り付け", Tone::Neutral, enabled).clicked() {
                    actions.push(Action::PasteClipboardArtwork {
                        target: picker_target,
                    });
                }
                let more_resp = icon_button(ui, "ジャケットの操作", enabled, paint_menu_dots);
                egui::Popup::menu(&more_resp).show(|ui| {
                    ui.set_min_width(180.0);
                    if menu_item_button(ui, "既存を最適化", enabled).clicked() {
                        let patch = TagPatch {
                            pictures: PicturePatch::OptimizeExisting {
                                optimize: state.optimize_spec.clone(),
                            },
                            ..TagPatch::default()
                        };
                        actions.push(Action::Session(Command::ApplyMetadataEdit {
                            scope: scope.clone(),
                            patch: Box::new(patch),
                        }));
                    }
                    if menu_item_button(ui, "このジャケットを消す", enabled).clicked() {
                        let patch = TagPatch {
                            pictures: PicturePatch::ClearAll,
                            ..TagPatch::default()
                        };
                        actions.push(Action::Session(Command::ApplyMetadataEdit {
                            scope: scope.clone(),
                            patch: Box::new(patch),
                        }));
                    }
                    let can_revert = enabled && any_changed;
                    let revert_btn = menu_item_button(ui, "元に戻す", can_revert);
                    if !can_revert {
                        let reason = if !enabled {
                            "変換中または OGG タグ無効時は編集できません"
                        } else {
                            "変更がないため元に戻せません"
                        };
                        describe(&revert_btn, reason);
                        theme::hover_text(revert_btn, reason);
                    } else if revert_btn.clicked() {
                        actions.push(Action::Session(Command::RevertMetadataField {
                            scope: scope.clone(),
                            field: MetadataFieldKey::Pictures,
                        }));
                    }
                });
            });
        });
    });
}

fn paint_fit_image(ui: &Ui, bounds: Rect, tex: &egui::TextureHandle) {
    let ts = tex.resolution_vec2();
    let scale = (bounds.width() / ts.x.max(1.0)).min(bounds.height() / ts.y.max(1.0));
    let draw_size = ts * scale;
    egui::Image::new((tex.id(), draw_size))
        .corner_radius(theme::RADIUS_ARTWORK)
        .paint_at(ui, Rect::from_center_size(bounds.center(), draw_size));
}

// ---------------------------------------------------------------------------
// Unified 3-State Fields (§4.5, G14, A7, A10, A16, C9)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum AggregatedField<T> {
    Empty,
    Uniform(T),
    Mixed,
    Cleared { original: Option<T> },
}

fn aggregate_resolved<T: Clone + PartialEq>(
    resolved_list: &[ResolvedTrackMetadata<'_>],
    batch_field: Option<&FieldPatch<T>>,
    get: impl for<'a> Fn(&'a ResolvedTrackMetadata<'_>) -> &'a ResolvedField<T>,
) -> (AggregatedField<T>, bool, TagLayer) {
    // When editing Batch with 0 tracks loaded, reflect `batch_field` directly.
    if resolved_list.is_empty() {
        return match batch_field {
            Some(FieldPatch::Set(v)) => {
                (AggregatedField::Uniform(v.clone()), true, TagLayer::Batch)
            }
            Some(FieldPatch::Clear) => (
                AggregatedField::Cleared { original: None },
                true,
                TagLayer::Batch,
            ),
            Some(FieldPatch::Keep) | None => (AggregatedField::Empty, false, TagLayer::Input),
        };
    }

    // If Batch explicitly set Clear, show Cleared even if some inputs were empty.
    if matches!(batch_field, Some(FieldPatch::Clear)) {
        let orig = uniform_option(resolved_list.iter().map(|r| get(r).input.as_ref()));
        return (
            AggregatedField::Cleared { original: orig },
            true,
            TagLayer::Batch,
        );
    }

    let any_changed = resolved_list.iter().any(|r| get(r).is_changed());
    let layer = resolved_list
        .iter()
        .find(|r| get(r).is_changed())
        .map_or(TagLayer::Input, |r| get(r).layer);

    let all_cleared = resolved_list.iter().all(|r| get(r).cleared);
    if all_cleared {
        let orig = uniform_option(resolved_list.iter().map(|r| get(r).input.as_ref()));
        return (AggregatedField::Cleared { original: orig }, true, layer);
    }

    let mut first: Option<Option<&T>> = None;
    for r in resolved_list {
        let val = get(r).value.as_ref();
        match first {
            None => first = Some(val),
            Some(prev) if prev != val => return (AggregatedField::Mixed, any_changed, layer),
            Some(_) => {}
        }
    }
    match first.flatten() {
        Some(v) => (AggregatedField::Uniform(v.clone()), any_changed, layer),
        None => (AggregatedField::Empty, any_changed, layer),
    }
}

fn uniform_option<'a, T: Clone + PartialEq + 'a>(
    mut iter: impl Iterator<Item = Option<&'a T>>,
) -> Option<T> {
    let first = iter.next()??;
    if iter.all(|v| v == Some(first)) {
        Some(first.clone())
    } else {
        None
    }
}

fn field_header_row(
    ui: &mut Ui,
    label: &str,
    changed: bool,
    cleared: bool,
    layer: TagLayer,
) -> egui::Id {
    let p = theme::palette(ui.ctx());
    let color = if cleared {
        p.danger
    } else if changed {
        p.edited
    } else {
        p.text_secondary
    };
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = theme::LINE_HEIGHT_SMALL;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
            // An extended tag's long name is cut with "…" before the marks after it (B1, B8).
            let gap = theme::GAP_INLINE;
            let short = layer.short_label();
            let marks_w = if cleared {
                theme::text_width(ui, theme::text_small("消去予定", p.danger)) + gap
            } else if changed && short.is_empty() {
                8.0 + gap
            } else if changed {
                8.0 + theme::text_width(ui, theme::text_small(short, p.text_tertiary)) + 2.0 * gap
            } else {
                0.0
            };
            let id = ui
                .scope(|ui| {
                    ui.set_max_width(ui.available_width() - marks_w);
                    theme::truncated_label(ui, theme::text_small(label, color)).id
                })
                .inner;
            if cleared {
                ui.label(theme::text_small("消去予定", p.danger));
            } else if changed {
                let (dot_rect, dot_resp) =
                    ui.allocate_exact_size(vec2(8.0, theme::LINE_HEIGHT_SMALL), Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), theme::CHANGE_DOT_RADIUS, p.edited);
                dot_resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, "変更あり"));
                if !short.is_empty() {
                    ui.label(theme::text_small(short, p.text_tertiary));
                }
            }
            id
        })
        .inner
    })
    .inner
}

#[allow(clippy::too_many_arguments)]
fn inspector_text_field<FSet>(
    ui: &mut Ui,
    label: &str,
    field_key: MetadataFieldKey,
    scope: &EditScope,
    cached: &CachedField<String>,
    set: FSet,
    enabled: bool,
    multiline: bool,
    actions: &mut Vec<Action>,
) where
    FSet: Fn(&mut TagPatch, FieldPatch<String>),
{
    let p = theme::palette(ui.ctx());
    let (agg, changed, layer) = (&cached.agg, cached.changed, cached.layer);
    let is_cleared = matches!(agg, AggregatedField::Cleared { .. });

    let mut text = match agg {
        AggregatedField::Uniform(v) => v.clone(),
        AggregatedField::Empty | AggregatedField::Mixed | AggregatedField::Cleared { .. } => {
            String::new()
        }
    };
    let hint = match agg {
        AggregatedField::Mixed => theme::text_small("（曲ごとに異なる）", p.text_tertiary),
        AggregatedField::Cleared { .. } => theme::text_small("変換するときに消す", p.danger),
        AggregatedField::Empty => theme::text_small("未入力", p.text_tertiary),
        AggregatedField::Uniform(_) => theme::text_small("", p.text_tertiary),
    };

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        let label_id = field_header_row(ui, label, changed, is_cleared, layer);

        if let AggregatedField::Cleared {
            original: Some(orig),
        } = agg
        {
            ui.label(
                RichText::new(orig)
                    .font(theme::font_small())
                    .color(p.text_tertiary)
                    .strikethrough(),
            );
        }

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
            let input_w =
                (ui.available_width() - theme::CONTROL_HEIGHT - theme::GAP_INLINE).max(60.0);
            let response = ui
                .add_enabled_ui(enabled, |ui| {
                    if multiline {
                        // Three 20 px rows + 12 px vertical padding = 72 px; every wrapped line adds 20 px (B3).
                        theme::with_grid_line_height(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut text)
                                    .desired_rows(3)
                                    .desired_width(input_w)
                                    .min_size(vec2(input_w, 72.0))
                                    .hint_text(hint),
                            )
                        })
                    } else {
                        ui.add(
                            egui::TextEdit::singleline(&mut text)
                                .desired_width(input_w)
                                .min_size(vec2(input_w, theme::CONTROL_HEIGHT))
                                .align(Align2::LEFT_CENTER)
                                .hint_text(hint),
                        )
                    }
                })
                .inner
                .labelled_by(label_id);

            let desc = if is_cleared {
                format!("{label}、変更あり、変換するときに消す")
            } else if changed {
                format!("{label}、変更あり、{}", layer.accessible_label())
            } else if matches!(agg, AggregatedField::Empty) {
                format!("{label}、空")
            } else if matches!(agg, AggregatedField::Mixed) {
                format!("{label}、曲ごとに異なる")
            } else {
                format!("{label}、入力タグ")
            };
            describe(&response, &desc);

            if response.changed() {
                let mut patch = TagPatch::default();
                if text.is_empty() {
                    set(&mut patch, FieldPatch::Clear);
                } else {
                    set(&mut patch, FieldPatch::Set(text));
                }
                actions.push(Action::Session(Command::ApplyMetadataEdit {
                    scope: scope.clone(),
                    patch: Box::new(patch),
                }));
            }

            let menu_resp = icon_button(ui, &format!("{label} の操作"), enabled, paint_menu_dots);
            egui::Popup::menu(&menu_resp).show(|ui| {
                ui.set_min_width(156.0);
                if menu_item_button(ui, "このタグを消す", enabled).clicked() {
                    let mut patch = TagPatch::default();
                    set(&mut patch, FieldPatch::Clear);
                    actions.push(Action::Session(Command::ApplyMetadataEdit {
                        scope: scope.clone(),
                        patch: Box::new(patch),
                    }));
                }
                let can_revert = enabled && (changed || is_cleared);
                let revert_btn = menu_item_button(ui, "元に戻す", can_revert);
                if !can_revert {
                    let reason = if !enabled {
                        "変換中または OGG タグ無効時は編集できません"
                    } else {
                        "変更がないため元に戻せません"
                    };
                    describe(&revert_btn, reason);
                    theme::hover_text(revert_btn, reason);
                } else if revert_btn.clicked() {
                    actions.push(Action::Session(Command::RevertMetadataField {
                        scope: scope.clone(),
                        field: field_key,
                    }));
                }
            });
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn inspector_u32_field<FSet>(
    ui: &mut Ui,
    label: &str,
    field_key: MetadataFieldKey,
    scope: &EditScope,
    cached: &CachedField<u32>,
    set: FSet,
    enabled: bool,
    actions: &mut Vec<Action>,
) where
    FSet: Fn(&mut TagPatch, FieldPatch<u32>),
{
    let p = theme::palette(ui.ctx());
    let (agg, changed, layer) = (&cached.agg, cached.changed, cached.layer);
    let is_cleared = matches!(agg, AggregatedField::Cleared { .. });

    let mut text = match agg {
        AggregatedField::Uniform(v) => v.to_string(),
        AggregatedField::Empty | AggregatedField::Mixed | AggregatedField::Cleared { .. } => {
            String::new()
        }
    };
    let hint = match agg {
        AggregatedField::Mixed => theme::text_small("（曲ごとに異なる）", p.text_tertiary),
        AggregatedField::Cleared { .. } => theme::text_small("変換するときに消す", p.danger),
        AggregatedField::Empty | AggregatedField::Uniform(_) => {
            theme::text_small("未入力", p.text_tertiary)
        }
    };

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        let label_id = field_header_row(ui, label, changed, is_cleared, layer);

        if let AggregatedField::Cleared {
            original: Some(orig),
        } = agg
        {
            ui.label(
                RichText::new(orig.to_string())
                    .font(theme::font_num_small())
                    .color(p.text_tertiary)
                    .strikethrough(),
            );
        }

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
            let input_w =
                (ui.available_width() - theme::CONTROL_HEIGHT - theme::GAP_INLINE).max(40.0);
            let response = ui
                .add_enabled(
                    enabled,
                    egui::TextEdit::singleline(&mut text)
                        .desired_width(input_w)
                        .min_size(vec2(input_w, theme::CONTROL_HEIGHT))
                        .align(Align2::LEFT_CENTER)
                        .hint_text(hint),
                )
                .labelled_by(label_id);

            if response.changed() {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    let mut patch = TagPatch::default();
                    set(&mut patch, FieldPatch::Clear);
                    actions.push(Action::Session(Command::ApplyMetadataEdit {
                        scope: scope.clone(),
                        patch: Box::new(patch),
                    }));
                } else if let Some(num) = parse_fullwidth_u32(trimmed) {
                    let mut patch = TagPatch::default();
                    set(&mut patch, FieldPatch::Set(num));
                    actions.push(Action::Session(Command::ApplyMetadataEdit {
                        scope: scope.clone(),
                        patch: Box::new(patch),
                    }));
                }
            }

            let menu_resp = icon_button(ui, &format!("{label} の操作"), enabled, paint_menu_dots);
            egui::Popup::menu(&menu_resp).show(|ui| {
                ui.set_min_width(156.0);
                if menu_item_button(ui, "このタグを消す", enabled).clicked() {
                    let mut patch = TagPatch::default();
                    set(&mut patch, FieldPatch::Clear);
                    actions.push(Action::Session(Command::ApplyMetadataEdit {
                        scope: scope.clone(),
                        patch: Box::new(patch),
                    }));
                }
                let can_revert = enabled && (changed || is_cleared);
                let revert_btn = menu_item_button(ui, "元に戻す", can_revert);
                if !can_revert {
                    let reason = if !enabled {
                        "変換中または OGG タグ無効時は編集できません"
                    } else {
                        "変更がないため元に戻せません"
                    };
                    describe(&revert_btn, reason);
                    theme::hover_text(revert_btn, reason);
                } else if revert_btn.clicked() {
                    actions.push(Action::Session(Command::RevertMetadataField {
                        scope: scope.clone(),
                        field: field_key,
                    }));
                }
            });
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn convert_custom_tags_editor(
    ui: &mut Ui,
    scope: &EditScope,
    custom_tags: &[CachedCustomTag],
    new_key: &mut String,
    new_val: &mut String,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;
        for entry in custom_tags {
            let key = &entry.key;
            let changed = entry.changed;
            let cleared = entry.cleared;
            let layer = entry.layer;
            let mut val = entry.value.clone();
            let hint = if entry.mixed {
                "（曲ごとに異なる）"
            } else if cleared {
                "変換するときに消す"
            } else {
                "未入力"
            };

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
                let label_id = field_header_row(ui, key, changed, cleared, layer);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
                    let input_w =
                        (ui.available_width() - theme::CONTROL_HEIGHT - theme::GAP_INLINE)
                            .max(60.0);
                    let resp = ui
                        .add_enabled(
                            enabled,
                            egui::TextEdit::singleline(&mut val)
                                .desired_width(input_w)
                                .min_size(vec2(input_w, theme::CONTROL_HEIGHT))
                                .align(Align2::LEFT_CENTER)
                                .hint_text(theme::text_small(hint, p.text_tertiary)),
                        )
                        .labelled_by(label_id);
                    if resp.changed() {
                        let parts: Vec<String> = val
                            .split(';')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .collect();
                        let mut patch = TagPatch::default();
                        let fp = if parts.is_empty() {
                            FieldPatch::Clear
                        } else {
                            FieldPatch::Set(parts)
                        };
                        patch.custom.insert(key.clone(), fp);
                        actions.push(Action::Session(Command::ApplyMetadataEdit {
                            scope: scope.clone(),
                            patch: Box::new(patch),
                        }));
                    }
                    let menu_resp =
                        icon_button(ui, &format!("{key} の操作"), enabled, paint_menu_dots);
                    egui::Popup::menu(&menu_resp).show(|ui| {
                        ui.set_min_width(156.0);
                        if menu_item_button(ui, "このタグを消す", enabled).clicked() {
                            let mut patch = TagPatch::default();
                            patch.custom.insert(key.clone(), FieldPatch::Clear);
                            actions.push(Action::Session(Command::ApplyMetadataEdit {
                                scope: scope.clone(),
                                patch: Box::new(patch),
                            }));
                        }
                        let can_revert = enabled && (changed || cleared);
                        let revert_btn = menu_item_button(ui, "元に戻す", can_revert);
                        if !can_revert {
                            let reason = if !enabled {
                                "変換中または OGG タグ無効時は編集できません"
                            } else {
                                "変更がないため元に戻せません"
                            };
                            describe(&revert_btn, reason);
                            theme::hover_text(revert_btn, reason);
                        } else if revert_btn.clicked() {
                            actions.push(Action::Session(Command::RevertCustomTag {
                                scope: scope.clone(),
                                key: key.clone(),
                            }));
                        }
                    });
                });
            });
        }
    });

    let add_lbl = ui
        .label(theme::text_small("拡張タグを追加", p.text_secondary))
        .id;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
        ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(new_key)
                .desired_width(80.0)
                .min_size(vec2(80.0, theme::CONTROL_HEIGHT))
                .align(Align2::LEFT_CENTER)
                .hint_text("キー"),
        )
        .labelled_by(add_lbl);
        let val_w = (ui.available_width() - 60.0).max(56.0);
        let resp = ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(new_val)
                .desired_width(val_w)
                .min_size(vec2(val_w, theme::CONTROL_HEIGHT))
                .align(Align2::LEFT_CENTER)
                .hint_text("値"),
        );
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_label("出力用拡張タグの値");
        });
        let can_add = enabled && !new_key.trim().is_empty() && !new_val.trim().is_empty();
        let add_btn = button(ui, "追加", Tone::Neutral, can_add);
        if !can_add {
            let reason = if !enabled {
                "変換中または OGG タグ無効時は編集できません"
            } else {
                "キーと値を入力すると追加できます"
            };
            describe(&add_btn, reason);
            theme::hover_text(add_btn, reason);
        } else if add_btn.clicked() {
            let norm = TrackMetadata::normalize_custom_key(new_key);
            let parts: Vec<String> = new_val
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if !norm.is_empty() && !parts.is_empty() {
                let mut patch = TagPatch::default();
                patch.custom.insert(norm, FieldPatch::Set(parts));
                actions.push(Action::Session(Command::ApplyMetadataEdit {
                    scope: scope.clone(),
                    patch: Box::new(patch),
                }));
                new_key.clear();
                new_val.clear();
            }
        }
    });
}

/// Explicit segmented switch at the top of the Convert tag adjustment panel:
/// `[ 全 N 曲に共通 ]` vs `[ 選択中の M 曲だけ ]` (v2 §2.6 #2, AC8c, B3, H9).
fn show_scope_segmented_switch(
    ui: &mut Ui,
    is_batch: bool,
    editable_total: usize,
    selected_editable_count: usize,
    first_editable_id: Option<EntryId>,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let avail_w = ui.available_width();
    let gap = theme::SPACE_1;
    let seg_w = theme::round_down_grid((avail_w - gap) * 0.5).max(theme::CONTROL_HEIGHT);
    let batch_label = format!("全 {editable_total} 曲に共通");
    let selected_label = if selected_editable_count > 0 {
        format!("選択中の {selected_editable_count} 曲だけ")
    } else {
        "選択中の曲だけ".to_owned()
    };

    let group = UiBuilder::new()
        .accessibility_role(Role::RadioGroup)
        .accessibility_label("編集対象の範囲");
    ui.scope_builder(group, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;

            let batch_resp = scope_segment_button(
                ui,
                seg_w,
                &batch_label,
                is_batch,
                true,
                p.edited,
                "すべての曲（あとから追加する曲にも適用）に切り替えます",
            );
            if batch_resp.clicked() && !is_batch {
                actions.push(Action::Session(Command::ClearSelection));
            }

            let can_select_track = selected_editable_count > 0 || first_editable_id.is_some();
            let sel_tip = if !can_select_track {
                "編集できる曲がありません"
            } else if is_batch {
                "1 曲を選んで個別編集に切り替えます（表のクリック・複数選択でも切り替えられます）"
            } else {
                "選択中の曲だけを編集しています"
            };
            let sel_resp = scope_segment_button(
                ui,
                seg_w,
                &selected_label,
                !is_batch,
                can_select_track,
                p.signal,
                sel_tip,
            );
            if sel_resp.clicked() && is_batch {
                if let Some(first_id) = first_editable_id {
                    actions.push(Action::Session(Command::SelectOnly(first_id)));
                }
            }
        });
    });
}

fn scope_segment_button(
    ui: &mut Ui,
    width: f32,
    label: &str,
    selected: bool,
    enabled: bool,
    accent: egui::Color32,
    tip: &str,
) -> egui::Response {
    let p = theme::palette(ui.ctx());
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
        response.widget_info(|| {
            WidgetInfo::selected(Role::RadioButton, ui.is_enabled(), selected, label)
        });
        describe(&response, tip);

        let (fill, stroke, text_color) = if !ui.is_enabled() {
            (
                p.bg_surface,
                Stroke::new(theme::hair(ui.ctx()), p.line_hair),
                p.text_disabled,
            )
        } else if selected {
            (
                p.bg_raised,
                Stroke::new(theme::STROKE_FOCUS, accent),
                p.text_primary,
            )
        } else if response.hovered() {
            (
                p.bg_raised,
                Stroke::new(theme::hair(ui.ctx()), accent),
                p.text_primary,
            )
        } else {
            (
                p.bg_surface,
                Stroke::new(theme::hair(ui.ctx()), p.line_control),
                p.text_secondary,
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

        let mut job = egui::text::LayoutJob::single_section(
            label.to_owned(),
            egui::TextFormat::simple(theme::font_small(), text_color),
        );
        job.wrap.max_width = (rect.width() - theme::SPACE_3).max(16.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        job.wrap.overflow_character = Some('…');
        let galley = painter.layout_job(job);
        painter.with_clip_rect(rect.shrink2(vec2(2.0, 0.0))).galley(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            text_color,
        );
        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, tip)
    })
    .inner
}

/// Borderless accent card (`bg.raised` + 3 px left bar; C1-compliant) highlighting
/// the active Convert tag editing scope (`edited` for batch, `signal` for selected).
fn scope_target_card(ui: &mut Ui, accent: egui::Color32, add: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui.ctx());
    let rect = Frame::new()
        .fill(p.bg_raised)
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(Margin {
            left: (theme::SPACE_3) as i8,
            right: (theme::SPACE_2) as i8,
            top: (theme::SPACE_1) as i8,
            bottom: (theme::SPACE_1) as i8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = theme::SPACE_1;
            add(ui);
        })
        .response
        .rect;
    ui.painter().rect_filled(
        Rect::from_min_max(rect.left_top(), pos2(rect.left() + 3.0, rect.bottom())),
        theme::RADIUS_NONE,
        accent,
    );
}
