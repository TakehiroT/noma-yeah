//! Tag Edit workspace: the save history panel in the inspector's place and the
//! execution bar (design doc §4.2, §4.6, §5.6). The batch tools live in [`super::tools`].

use egui::accesskit::Role;
use egui::{Align, Layout, Sense, Ui, UiBuilder};

use super::queue::{
    big_count_line, button, change_count, describe, execution_bar, icon_button, paint_check,
    paint_close, paint_cross, paint_warning, primary_action_for_metadata, MetadataPrimaryKind,
    Tone,
};
use super::settings::{heading, section_divider, small};
use super::theme;
use super::tools::ToolsState;
use super::Action;
use crate::session::metadata::{MetadataCommand, MetadataPhase, MetadataSession};

/// What the unsaved changes add up to, counted as the save confirmation counts
/// them, so the numbers stay the same when the confirmation opens (§5.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ChangeTotals {
    pub files: usize,
    pub fields: usize,
    pub artwork: usize,
    pub renames: usize,
    pub c2pa: usize,
}

impl ChangeTotals {
    pub(super) fn of(session: &MetadataSession) -> Self {
        let strip_c2pa = session.edit_settings.write.strip_c2pa;
        let mut totals = Self::default();
        for entry in session.items.iter().filter(|entry| entry.is_dirty()) {
            let (fields, artwork, renamed) = entry.change_counts();
            totals.files += 1;
            totals.fields += fields;
            totals.artwork += usize::from(artwork);
            totals.renames += usize::from(renamed);
            totals.c2pa += usize::from(strip_c2pa && entry.has_c2pa());
        }
        totals
    }

    fn show(self, ui: &mut Ui) {
        change_count(ui, "タグ変更", self.fields, true);
        change_count(ui, "ジャケット", self.artwork, false);
        change_count(ui, "名前の変更", self.renames, false);
        change_count(ui, "C2PA 除去", self.c2pa, false);
    }
}

/// The save history in the inspector's place (§4.6): recent saves, each one undone
/// as a whole. Named as a dialog like the tool panels (§6.4).
pub(super) fn show_history_panel(
    ui: &mut Ui,
    session: &MetadataSession,
    state: &mut ToolsState,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let enabled = !session.is_busy();
    let dialog = UiBuilder::new()
        .accessibility_role(Role::Dialog)
        .accessibility_label("上書き保存の履歴");
    ui.scope_builder(dialog, |ui| {
        ui.horizontal(|ui| {
            heading(ui, "上書き保存の履歴");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, "上書き保存の履歴を閉じる", true, paint_close).clicked()
                {
                    state.history_open = false;
                }
            });
        });
        small(
            ui,
            "直近の上書き保存を、1 回分まとめて元に戻せます。",
            p.text_secondary,
        );
        let refresh_btn = button(ui, "履歴を読み込み直す", Tone::Neutral, enabled);
        if !enabled {
            let reason = "処理中は履歴を読み込み直せません";
            describe(&refresh_btn, reason);
            theme::hover_text(refresh_btn, reason);
        } else if refresh_btn.clicked() {
            actions.push(Action::Metadata(MetadataCommand::RequestRefreshHistory));
        }
        section_divider(ui);
        if session.history.is_empty() {
            small(ui, "上書き保存の履歴はまだありません。", p.text_tertiary);
            return;
        }
        ui.spacing_mut().scroll = theme::scroll_style();
        let area = egui::ScrollArea::vertical()
            .id_salt("undo-history-scroll")
            .auto_shrink([false, true]);
        theme::show_following_focus(area, ui, |ui| {
            ui.set_width(ui.available_width());
            for (index, batch) in session.history.iter().enumerate() {
                if index > 0 {
                    section_divider(ui);
                }
                ui.label(theme::text_body(&batch.summary, p.text_primary));
                ui.horizontal(|ui| {
                    let state_text = if batch.undone {
                        "元に戻しました"
                    } else {
                        "元に戻せます"
                    };
                    ui.label(theme::text_small(
                        format!("{} ファイル、{state_text}", batch.file_count),
                        p.text_tertiary,
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Not 「元に戻す」: the bar's button of that name undoes an edit, not a save.
                        let can_undo_batch = enabled && batch.undoable && !batch.undone;
                        let undo_btn =
                            button(ui, "上書き保存前に戻す", Tone::Neutral, can_undo_batch);
                        if !can_undo_batch {
                            let reason = if !enabled {
                                "処理中は操作できません"
                            } else if batch.undone {
                                "この上書き保存はすでに元に戻しました"
                            } else {
                                "元のファイル状態が変更されたため戻せません"
                            };
                            describe(&undo_btn, reason);
                            theme::hover_text(undo_btn, reason);
                        } else if undo_btn.clicked() {
                            actions.push(Action::Metadata(MetadataCommand::RequestDiskUndo {
                                batch_id: batch.batch_id.clone(),
                            }));
                        }
                    });
                });
            }
        });
    });
}

/// The Tag Edit execution bar: Convert's bar with the same counts and buttons in the
/// same places, and the save as its one primary button (§4.2, §5.6, A9).
pub(super) fn show_action_bar(
    ui: &mut Ui,
    session: &MetadataSession,
    totals: ChangeTotals,
    wav_count: usize,
    convert_locked: bool,
    tool_open: bool,
    actions: &mut Vec<Action>,
) {
    let busy = session.is_busy();
    let retired_for_tool = tool_open && matches!(session.phase, MetadataPhase::Idle);
    let primary = primary_action_for_metadata(&session.phase, !busy && totals.files > 0);
    let primary_tone = if retired_for_tool {
        Tone::Neutral
    } else {
        primary.tone
    };
    let primary_enabled = !retired_for_tool && primary.enabled;

    let mut secondary: Vec<(&'static str, Action)> = Vec::new();
    match &session.phase {
        MetadataPhase::PreviewingSave(_) => {
            secondary.push((
                "戻って直す",
                Action::Metadata(MetadataCommand::CancelSavePreview),
            ));
        }
        MetadataPhase::Idle => {
            if session.can_redo() {
                secondary.push(("やり直す", Action::Metadata(MetadataCommand::Redo)));
            }
            if session.can_undo() {
                secondary.push(("元に戻す", Action::Metadata(MetadataCommand::Undo)));
            }
            if totals.files > 0 {
                secondary.push((
                    "変更を破棄",
                    Action::Metadata(MetadataCommand::DiscardChanges),
                ));
            }
            if session.can_retry_failed() {
                secondary.push((
                    "失敗だけ再試行",
                    Action::Metadata(MetadataCommand::RequestRetryFailedSave),
                ));
            }
            if let Some(batch_id) = session
                .last_batch
                .as_ref()
                .filter(|batch| batch.undoable && !batch.undone)
                .and_then(|batch| batch.batch_id.clone())
            {
                secondary.push((
                    "この上書き保存を元に戻す",
                    Action::Metadata(MetadataCommand::RequestDiskUndo { batch_id }),
                ));
            }
            if wav_count > 0 && !convert_locked {
                secondary.push(("変換へ送る", Action::SendMetadataToConvert));
            }
        }
        _ => {}
    }

    let primary_reason = if primary_enabled {
        None
    } else if retired_for_tool {
        Some("ツールの適用またはキャンセル後に実行できます")
    } else if busy {
        Some("処理が完了するまでお待ちください")
    } else {
        Some("タグまたはジャケットを変更すると上書き保存できます")
    };
    let (clicked, _) = execution_bar(
        ui,
        "tag-edit",
        theme::SPACE_3,
        |ui| action_bar_status(ui, session, totals, retired_for_tool),
        (
            &primary.label,
            primary_tone,
            primary_enabled,
            primary_reason,
        ),
        secondary,
        actions,
    );
    if clicked {
        match primary.kind {
            MetadataPrimaryKind::PreviewSave => {
                actions.push(Action::Metadata(MetadataCommand::RequestSavePreview));
            }
            MetadataPrimaryKind::ConfirmSave => {
                actions.push(Action::Metadata(MetadataCommand::ConfirmSave));
            }
            MetadataPrimaryKind::StopSave => {
                actions.push(Action::Metadata(MetadataCommand::StopSave));
            }
            MetadataPrimaryKind::Busy => {}
        }
    }
}

/// What the bar says in each phase: the 22 px count of files to save and the
/// change counts, the progress, or how the last save went (§5.2, §5.6).
fn action_bar_status(
    ui: &mut Ui,
    session: &MetadataSession,
    totals: ChangeTotals,
    retired_for_tool: bool,
) {
    let p = theme::palette(ui.ctx());
    if retired_for_tool {
        theme::truncated_label(
            ui,
            theme::text_small(
                "ツールの適用またはキャンセル後に実行できます",
                p.text_secondary,
            ),
        );
        return;
    }
    match &session.phase {
        MetadataPhase::PreviewingSave(plan) => {
            let files = plan.affected_count.to_string();
            big_count_line(ui, &[(&files, true), (" ファイル", false)], p.text_primary);
            ChangeTotals {
                files: plan.affected_count,
                fields: plan.items.iter().map(|i| i.diff.field_changes.len()).sum(),
                artwork: plan
                    .items
                    .iter()
                    .filter(|i| i.diff.pictures_changed)
                    .count(),
                renames: plan.rename_count,
                c2pa: plan.c2pa_removal_count,
            }
            .show(ui);
        }
        MetadataPhase::Scanning { done, total } => {
            let (done, total) = (done.to_string(), total.to_string());
            big_count_line(
                ui,
                &[(&done, true), (" / ", false), (&total, true)],
                p.text_primary,
            );
            ui.label(theme::text_body("曲を読み込み中", p.text_secondary));
        }
        MetadataPhase::Saving { done, total, .. } => {
            let (done, total) = (done.to_string(), total.to_string());
            big_count_line(
                ui,
                &[(&done, true), (" / ", false), (&total, true)],
                p.text_primary,
            );
            ui.label(theme::text_body("ファイルを上書き保存中", p.text_secondary));
        }
        MetadataPhase::PlanningSave => {
            ui.label(theme::text_body(
                "上書き保存する内容を確認しています…",
                p.text_secondary,
            ));
        }
        MetadataPhase::Undoing { .. } => {
            ui.label(theme::text_body(
                "上書き保存を元に戻しています…",
                p.text_secondary,
            ));
        }
        MetadataPhase::PreparingArtwork => {
            ui.label(theme::text_body("画像を処理しています…", p.text_secondary));
        }
        MetadataPhase::ExtractingArtwork => {
            ui.label(theme::text_body("画像を抽出しています…", p.text_secondary));
        }
        MetadataPhase::Idle if totals.files > 0 => {
            let files = totals.files.to_string();
            big_count_line(ui, &[(&files, true), (" ファイル", false)], p.text_primary);
            totals.show(ui);
        }
        MetadataPhase::Idle => match &session.last_batch {
            Some(batch) if batch.undone => {
                let (icon_r, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), Sense::hover());
                paint_check(ui, icon_r.center(), 8.0, p.success);
                ui.label(theme::text_body(
                    "直前の上書き保存を元に戻しました",
                    p.text_primary,
                ));
            }
            Some(batch) => {
                let (icon_r, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), Sense::hover());
                let (ok, failed) = (batch.succeeded.to_string(), batch.failed.to_string());
                if batch.failed == 0 {
                    paint_check(ui, icon_r.center(), 8.0, p.success);
                    big_count_line(
                        ui,
                        &[(&ok, true), (" ファイルを上書き保存しました", false)],
                        p.text_primary,
                    );
                    change_count(ui, "名前の変更", batch.renamed_files, false);
                    change_count(ui, "C2PA 除去", batch.c2pa_removed_files, false);
                } else if batch.succeeded == 0 {
                    paint_cross(ui, icon_r.center(), 7.5, p.danger);
                    big_count_line(
                        ui,
                        &[(&failed, true), (" 件すべて失敗しました", false)],
                        p.danger,
                    );
                } else {
                    paint_warning(ui, icon_r.center(), 8.0, p.warning);
                    big_count_line(
                        ui,
                        &[
                            ("成功 ", false),
                            (&ok, true),
                            ("、失敗 ", false),
                            (&failed, true),
                        ],
                        p.text_primary,
                    );
                }
            }
            None => {
                ui.label(theme::text_body(
                    "未保存の変更はありません",
                    p.text_secondary,
                ));
            }
        },
    }
}

pub(super) fn field_name_jp(field: &str) -> String {
    match field {
        "title" => "タイトル".to_owned(),
        "artist" => "アーティスト".to_owned(),
        "album" => "アルバム".to_owned(),
        "album_artist" => "アルバムアーティスト".to_owned(),
        "track_number" => "トラック番号".to_owned(),
        "track_total" => "総トラック数".to_owned(),
        "disc_number" => "ディスク番号".to_owned(),
        "disc_total" => "総ディスク数".to_owned(),
        "date" => "年 / 日付".to_owned(),
        "genre" => "ジャンル".to_owned(),
        "composer" => "作曲者".to_owned(),
        "comment" => "コメント".to_owned(),
        "lyrics" => "歌詞".to_owned(),
        "bpm" => "BPM".to_owned(),
        "initial_key" => "キー".to_owned(),
        "copyright" => "著作権".to_owned(),
        "publisher" => "レーベル".to_owned(),
        "isrc" => "ISRC".to_owned(),
        "encoder" => "エンコーダー".to_owned(),
        other if other.starts_with("custom.") => {
            format!("拡張タグ {}", &other["custom.".len()..])
        }
        other => other.to_owned(),
    }
}
