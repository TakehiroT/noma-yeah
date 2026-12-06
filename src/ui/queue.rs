//! Convert workspace track sheet (1 row = 1 track), empty state with thin-line
//! silence ruler, bottom execution bar, single primary-action resolver (A9),
//! and shared Quiet Instrument UI primitives (`button`, `icon_button`, icons).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use egui::accesskit::Role;
use egui::text::{LayoutJob, TextFormat};
use egui::{
    pos2, vec2, Align, Align2, Color32, Frame, Id, Key, Layout, Margin, Pos2, Rect, Response,
    Sense, Shape, Stroke, Ui, UiBuilder, WidgetInfo,
};

use super::grid::{self, GridKey, GridState};
use super::keyboard::{self, Region};
use super::metadata_inspector::{attention_line, ArtworkTextureCache};
use super::playback_bar::{row_play_button, RowPlayState};
use super::settings::{checkbox_with_sense, parse_fullwidth_u32, RulerScale};
use super::theme;
use super::tools::{
    exposed_sheet_width, paint_proposed_underline, show_row_note_line, tool_buttons,
    HiddenNamePreview, PreviewRow, SheetColumnSpans, ToolKind, ToolPreview, ToolsState, Workspace,
};
use super::{Action, ArtworkPreviewCache, Run};
use crate::format::{format_duration, format_duration_short_ms};
use crate::metadata::model::{FieldPatch, ImageInput, OggMetadataMode, PicturePatch, TagPatch};
use crate::pipeline::OutputFormatKind;
use crate::selection::filename_from_path;
use crate::session::metadata::MetadataPhase;
use crate::session::playback::{
    CompletedOutputTrack, CompletedTiming, PlaybackCommand, PlaybackSession, PlaybackTrackKey,
    PlaybackTrackRequest,
};
use crate::session::{
    rule_label_ja, Command, EditScope, EntryId, InputMetadata, OutputNameError, Phase,
    ResolvedField, ResolvedTrackMetadata, RunSummary, Session, Settings, SilenceChangeKind,
    SilenceEdgeResult, SilenceOutcome, SlotState, TrackFormatSlot, TrackRow, TrackSilenceResult,
};

/// Minimum viewport logical width to keep the 32 pt play column in `TagAdjust` (design §2.2).
/// Below this (`V3` 554 pt, `V4` 480 pt), the table omits the play column and exposes play via
/// the row `⋯` menu, `Ctrl+Space`/`P`, and the single-track inspector play button.
pub(super) const TAG_ADJUST_PLAY_COL_MIN_WIDTH: f32 = 620.0;

/// Builds a [`PlaybackTrackRequest`] for a Convert track row (queued, failed-with-path, or completed).
/// Returns `None` for selection-error rows with no valid input path.
pub(super) fn convert_track_playback_request(
    row: &TrackRow<'_>,
    settings: &Settings,
    last_run_settings: Option<&Settings>,
    initial_format: Option<OutputFormatKind>,
) -> Option<PlaybackTrackRequest> {
    if row.is_selection_error() {
        return None;
    }
    let input_path = row.primary.source.path.clone()?;
    let file_name = row.primary.source.name.clone();

    if !row.editable && !row.done_output_paths.is_empty() {
        let outputs: Vec<CompletedOutputTrack> = row
            .formats
            .iter()
            .filter_map(|slot| match slot.state {
                SlotState::Done(report) => Some(CompletedOutputTrack {
                    format: slot.format,
                    path: std::path::PathBuf::from(&report.output_path),
                }),
                _ => None,
            })
            .collect();
        let resolved_initial = initial_format
            .filter(|fmt| outputs.iter().any(|o| o.format == *fmt))
            .or_else(|| outputs.first().map(|o| o.format));
        let completed_entry = resolved_initial
            .and_then(|fmt| {
                row.entries.iter().find_map(|entry| match &entry.status {
                    crate::session::Status::Done(report) if entry.output_format == Some(fmt) => {
                        Some((*entry, report))
                    }
                    _ => None,
                })
            })
            .or_else(|| {
                row.entries.iter().find_map(|entry| match &entry.status {
                    crate::session::Status::Done(report) => Some((*entry, report)),
                    _ => None,
                })
            });

        // Restore this completed row's own conversion-time normalization/fade snapshot
        // rather than relying on global `last_run_settings`, which a subsequent batch
        // with different settings would overwrite (design §1.2).
        let (normalize, timing) = match completed_entry {
            Some((entry, report)) => {
                if report.normalize_applied {
                    let row_normalize = entry
                        .applied_normalize
                        .or_else(|| {
                            entry.applied_silence_target.map(|target| {
                                let mut base = last_run_settings
                                    .and_then(Settings::normalize_config)
                                    .or_else(|| Settings::default().normalize_config())
                                    .expect("default settings have normalization enabled");
                                base.head_ms = target.head_ms;
                                base.tail_ms = target.tail_ms;
                                base
                            })
                        })
                        .or_else(|| last_run_settings.and_then(Settings::normalize_config));
                    let fade_out_applied = report.fade_out_applied.unwrap_or(false);
                    let (target_head_ms, target_tail_ms, fade_len_ms) =
                        row_normalize.map_or((0, 0, 0), |cfg| {
                            (
                                u64::from(cfg.head_ms),
                                u64::from(cfg.tail_ms),
                                if fade_out_applied {
                                    cfg.fade_out.map_or(0, |f| u64::from(f.fade_len_ms))
                                } else {
                                    0
                                },
                            )
                        });
                    (
                        row_normalize,
                        Some(CompletedTiming {
                            original_duration_ms: report.original_duration_ms,
                            resulting_duration_ms: report.resulting_duration_ms,
                            detected_head_ms: report.detected_head_silence_ms.unwrap_or(0),
                            detected_tail_ms: report.detected_tail_silence_ms.unwrap_or(0),
                            target_head_ms,
                            target_tail_ms,
                            fade_out_applied,
                            fade_len_ms,
                        }),
                    )
                } else {
                    (
                        None,
                        Some(CompletedTiming {
                            original_duration_ms: report.original_duration_ms,
                            resulting_duration_ms: report.resulting_duration_ms,
                            detected_head_ms: 0,
                            detected_tail_ms: 0,
                            target_head_ms: 0,
                            target_tail_ms: 0,
                            fade_out_applied: false,
                            fade_len_ms: 0,
                        }),
                    )
                }
            }
            None => (None, None),
        };
        Some(PlaybackTrackRequest::ConvertCompleted {
            source_id: row.id,
            input_path,
            file_name,
            outputs,
            initial_format: resolved_initial,
            normalize,
            timing,
        })
    } else {
        Some(PlaybackTrackRequest::ConvertQueued {
            source_id: row.id,
            path: input_path,
            file_name,
            normalize: settings.normalize_config(),
            locked_settings: false,
        })
    }
}

// ---------------------------------------------------------------------------
// Single Primary Action Resolver (A9, §6.5, §8.2 #8)
// ---------------------------------------------------------------------------

/// Semantic kind of the single primary action in the Convert workspace (v2 §2.7, §3.2, A9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConvertPrimaryKind {
    StartDirectConvert,
    StartExport,
    Stop,
    RetryFailed,
    OpenFolder,
    ResetToNew,
}

/// Resolved primary button specification (strictly 1 per phase/state; A9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PrimaryButtonSpec {
    pub kind: ConvertPrimaryKind,
    pub label: &'static str,
    pub tone: Tone,
    pub enabled: bool,
}

/// Determines the single primary button for every Convert workspace state (v2 §2.7, A9).
#[must_use]
pub(super) fn primary_action_for_convert(
    run: Run,
    can_plan: bool,
    can_retry: bool,
    has_output_folder: bool,
    has_files: bool,
) -> PrimaryButtonSpec {
    match run {
        Run::Planning => PrimaryButtonSpec {
            kind: ConvertPrimaryKind::StartDirectConvert,
            label: "変換を準備中…",
            tone: Tone::Primary,
            enabled: false,
        },
        Run::Ready => PrimaryButtonSpec {
            kind: ConvertPrimaryKind::StartExport,
            label: "この内容で変換を開始",
            tone: Tone::Primary,
            enabled: true,
        },
        Run::Running => PrimaryButtonSpec {
            kind: ConvertPrimaryKind::Stop,
            label: "変換を停止",
            tone: Tone::Danger,
            enabled: true,
        },
        Run::Stopping => PrimaryButtonSpec {
            kind: ConvertPrimaryKind::Stop,
            label: "現在の処理後に停止します",
            tone: Tone::Danger,
            enabled: false,
        },
        Run::Idle => {
            if can_plan {
                PrimaryButtonSpec {
                    kind: ConvertPrimaryKind::StartDirectConvert,
                    label: "変換を開始",
                    tone: Tone::Primary,
                    enabled: true,
                }
            } else if can_retry {
                PrimaryButtonSpec {
                    kind: ConvertPrimaryKind::RetryFailed,
                    label: "失敗した曲だけ再変換",
                    tone: Tone::Primary,
                    enabled: true,
                }
            } else if has_output_folder {
                PrimaryButtonSpec {
                    kind: ConvertPrimaryKind::OpenFolder,
                    label: "出力先フォルダーを開く",
                    tone: Tone::Primary,
                    enabled: true,
                }
            } else if has_files {
                PrimaryButtonSpec {
                    kind: ConvertPrimaryKind::ResetToNew,
                    label: "新しい曲を変換",
                    tone: Tone::Primary,
                    enabled: true,
                }
            } else {
                PrimaryButtonSpec {
                    kind: ConvertPrimaryKind::StartDirectConvert,
                    label: "変換を開始",
                    tone: Tone::Primary,
                    enabled: false,
                }
            }
        }
    }
}

/// The Convert workspace's primary action in the current state: the one place the
/// bar and Ctrl+Enter ask (A9). Starting waits while an output name cannot be made.
pub(super) fn convert_primary(
    ctx: &egui::Context,
    session: &Session,
    settings: &Settings,
    run: Run,
) -> PrimaryButtonSpec {
    let has_output_folder = session
        .last_summary
        .as_ref()
        .is_some_and(|summary| summary.output_path.is_some());
    let mut primary = primary_action_for_convert(
        run,
        session.can_plan(),
        session.can_retry(),
        has_output_folder,
        !session.files.is_empty(),
    );
    if primary.kind == ConvertPrimaryKind::StartDirectConvert
        && run == Run::Idle
        && !output_name_problems(ctx, session, settings).is_empty()
    {
        primary.enabled = false;
    }
    primary
}

/// Tracks whose output name cannot be made, kept in egui's memory until the session or
/// the settings change: it renders the name format for every track (B9).
pub(super) fn output_name_problems(
    ctx: &egui::Context,
    session: &Session,
    settings: &Settings,
) -> Arc<Vec<(EntryId, OutputNameError)>> {
    if session.output_name_template().is_none() {
        return Arc::default();
    }
    let key = (session.revision(), settings.formats, settings.copy_metadata);
    let id = Id::unique("output-name-problems");
    type Cached = (
        (u64, crate::session::FormatSet, bool),
        Arc<Vec<(EntryId, OutputNameError)>>,
    );
    let cached = ctx.data(|data| data.get_temp::<Cached>(id));
    if let Some((_, problems)) = cached.filter(|(cached_key, _)| *cached_key == key) {
        return problems;
    }
    let problems = Arc::new(session.output_name_problems(settings));
    ctx.data_mut(|data| data.insert_temp(id, (key, Arc::clone(&problems))));
    problems
}

/// Primary action kind for the Tag Edit workspace (A9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetadataPrimaryKind {
    PreviewSave,
    ConfirmSave,
    StopSave,
    Busy,
}

/// Resolved single primary button for the Tag Edit workspace (A9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MetadataPrimaryAction {
    pub kind: MetadataPrimaryKind,
    pub label: String,
    pub tone: Tone,
    pub enabled: bool,
}

/// Determines the single primary button for every Tag Edit workspace state (A9).
#[must_use]
pub(super) fn primary_action_for_metadata(
    phase: &MetadataPhase,
    has_dirty: bool,
) -> MetadataPrimaryAction {
    match phase {
        MetadataPhase::Idle => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::PreviewSave,
            label: "変更を確認して上書き保存 (Ctrl+S)".to_owned(),
            tone: Tone::Primary,
            enabled: has_dirty,
        },
        MetadataPhase::Scanning { .. } => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::Busy,
            label: "読み込み中…".to_owned(),
            tone: Tone::Primary,
            enabled: false,
        },
        MetadataPhase::PlanningSave => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::Busy,
            label: "差分を計算中…".to_owned(),
            tone: Tone::Primary,
            enabled: false,
        },
        MetadataPhase::PreviewingSave(plan) => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::ConfirmSave,
            label: "上書き保存を実行".to_owned(),
            tone: Tone::Primary,
            enabled: plan.affected_count > 0,
        },
        MetadataPhase::Saving { stop_requested, .. } => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::StopSave,
            label: if *stop_requested {
                "停止中…".to_owned()
            } else {
                "現在の処理後に停止".to_owned()
            },
            tone: Tone::Danger,
            enabled: !*stop_requested,
        },
        MetadataPhase::Undoing { .. } => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::Busy,
            label: "元に戻しています…".to_owned(),
            tone: Tone::Neutral,
            enabled: false,
        },
        MetadataPhase::PreparingArtwork => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::Busy,
            label: "画像を処理中…".to_owned(),
            tone: Tone::Primary,
            enabled: false,
        },
        MetadataPhase::ExtractingArtwork => MetadataPrimaryAction {
            kind: MetadataPrimaryKind::Busy,
            label: "画像を抽出中…".to_owned(),
            tone: Tone::Primary,
            enabled: false,
        },
    }
}

// ---------------------------------------------------------------------------
// Convert Inline Cell Editing State (§4.4)
// ---------------------------------------------------------------------------

/// Columns that support inline cell editing in the Convert track sheet (§4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConvertInlineColumn {
    TrackNumber,
    Title,
    Artist,
    Album,
}

impl ConvertInlineColumn {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::TrackNumber => "トラック番号",
            Self::Title => "タイトル",
            Self::Artist => "アーティスト",
            Self::Album => "アルバム",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ConvertInlineEdit {
    pub track_id: EntryId,
    pub column: ConvertInlineColumn,
    pub buffer: String,
    pub just_started: bool,
}

#[derive(Default)]
pub(super) struct ConvertTableState {
    pub inline_edit: Option<ConvertInlineEdit>,
    /// The keyboard cell cursor (§6.3).
    pub grid: GridState<EntryId>,
    /// Measured row heights, so only the rows in view are laid out (B9).
    row_heights: HashMap<EntryId, f32>,
    /// What the measured heights depend on; they are dropped when it changes.
    heights_key: Option<(u32, bool, bool, bool, bool, bool, bool)>,
}

impl ConvertTableState {
    pub(super) fn start_inline_edit(
        &mut self,
        track_id: EntryId,
        column: ConvertInlineColumn,
        resolved: &ResolvedTrackMetadata<'_>,
    ) {
        let buffer = match column {
            ConvertInlineColumn::TrackNumber => resolved
                .track_number
                .value
                .map(|n| n.to_string())
                .unwrap_or_default(),
            ConvertInlineColumn::Title => resolved.title.value.clone().unwrap_or_default(),
            ConvertInlineColumn::Artist => resolved.artist.value.clone().unwrap_or_default(),
            ConvertInlineColumn::Album => resolved.album.value.clone().unwrap_or_default(),
        };
        self.inline_edit = Some(ConvertInlineEdit {
            track_id,
            column,
            buffer,
            just_started: true,
        });
    }

    pub(super) fn cancel_inline_edit(&mut self) {
        self.inline_edit = None;
    }
}

/// Returns `true` when OGG is the sole selected format and OGG tag output is off (§4.9).
pub(super) fn is_ogg_tags_disabled(settings: &Settings) -> bool {
    settings.formats.is_single()
        && settings.formats.contains(OutputFormatKind::Ogg)
        && settings.metadata_options.ogg_metadata_mode == OggMetadataMode::None
}

// ---------------------------------------------------------------------------
// Empty State (v2 §2.5, AC11, C6, C7, C10)
// ---------------------------------------------------------------------------

/// Minimum available height to render the full 2-row before -> after silence diagram;
/// shorter viewports (`V2`, `V3`, `V4`, `V8`) render the compact side-by-side diagram instead
/// so every viewport keeps the live visual diagram without omission (v2 §2.2, Matrix v2.0 SC-01).
const EMPTY_DIAGRAM_FULL_MIN_HEIGHT: f32 = 376.0;

/// Empty canvas with a 1-sentence factual purpose heading, live before -> after silence
/// normalization diagram, flat drop zone, file picker, local/non-destructive note, and
/// Tag Edit guide line. No marketing slogan (C6).
pub(super) fn show_empty_state(
    ui: &mut Ui,
    _session: &Session,
    settings: &Settings,
    run: Run,
    hovering: bool,
    actions: &mut Vec<Action>,
) {
    let avail = ui.available_size();
    ui.spacing_mut().scroll = theme::scroll_style();
    let area = egui::ScrollArea::vertical()
        .id_salt("convert-empty-state")
        .min_scrolled_height(avail.y.clamp(0.0, 64.0))
        .max_height(avail.y.max(0.0))
        .auto_shrink(false);
    theme::show_following_focus(area, ui, |ui| {
        empty_stack(ui, avail, settings, run, hovering, actions)
    });
}

fn empty_stack(
    ui: &mut Ui,
    avail: egui::Vec2,
    settings: &Settings,
    run: Run,
    hovering: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let active_hover = hovering && !run.locked();
    let full_diagram = avail.y >= EMPTY_DIAGRAM_FULL_MIN_HEIGHT;
    let ultra_short = !full_diagram && avail.y < 248.0;
    let diagram_w = if full_diagram {
        theme::round_down_grid((avail.x - 64.0).clamp(280.0, 560.0))
    } else {
        theme::round_down_grid((avail.x - 48.0).clamp(280.0, 520.0))
    };
    let box_w = theme::round_down_grid((avail.x - 48.0).clamp(280.0, 520.0));
    let box_h = if ultra_short {
        108.0
    } else if !full_diagram {
        116.0
    } else if avail.y < 440.0 {
        124.0
    } else {
        132.0
    };
    let gap = if ultra_short {
        theme::SPACE_1
    } else if !full_diagram || avail.y < 440.0 {
        theme::SPACE_2
    } else {
        theme::SPACE_4
    };
    let diagram_h = if full_diagram {
        128.0
    } else if ultra_short {
        44.0
    } else {
        48.0
    };
    let content_h = 24.0 + gap + diagram_h + gap + box_h + gap + 20.0;
    let top_pad =
        ((avail.y - content_h - gap) * 0.36).max(if ultra_short { 0.0 } else { theme::SPACE_2 });
    let bottom = ui.cursor().top() + avail.y;

    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = gap;
        if top_pad > 0.5 {
            ui.add_space(top_pad);
        }

        // 1. Factual 1-sentence purpose heading (C6)
        ui.scope(|ui| {
            ui.set_max_width(box_w);
            ui.add(
                egui::Label::new(theme::text_heading(
                    "WAV の前後の無音をそろえて、選んだ形式に変換します",
                    p.text_primary,
                ))
                .wrap(),
            );
        });

        // 2. Live before -> after silence normalization diagram (rendered on all 10 viewports)
        if full_diagram {
            paint_empty_before_after_diagram(ui, diagram_w, settings, active_hover);
        } else {
            paint_empty_before_after_diagram_compact(
                ui,
                diagram_w,
                diagram_h,
                settings,
                active_hover,
            );
        }

        // 3. Flat drop-zone surface (exact 4 px grid width & height; B3/H2)
        let (box_rect, _) = ui.allocate_exact_size(vec2(box_w, box_h), Sense::hover());
        let (box_border, box_stroke_w) = if active_hover {
            (p.signal, theme::STROKE_FOCUS)
        } else {
            (p.line_control, theme::hair(ui.ctx()))
        };
        ui.painter().rect(
            box_rect,
            theme::RADIUS_SURFACE,
            p.bg_surface,
            Stroke::new(box_stroke_w, box_border),
            egui::StrokeKind::Inside,
        );
        let box_pad_y = if ultra_short {
            theme::SPACE_1
        } else if !full_diagram {
            theme::SPACE_2
        } else {
            theme::SPACE_3
        };
        let inner = box_rect.shrink2(vec2(theme::SPACE_4, box_pad_y));
        let mut box_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::top_down(Align::Center)),
        );
        box_ui.spacing_mut().item_spacing.y = if ultra_short {
            theme::SPACE_1
        } else {
            theme::SPACE_2
        };
        let prompt = if active_hover {
            "ここにドロップして WAV を追加"
        } else {
            "ここに WAV ファイルをドロップ"
        };
        box_ui.label(theme::text_emphasis(
            prompt,
            if active_hover {
                p.signal
            } else {
                p.text_primary
            },
        ));
        let pick_enabled = !run.locked();
        let pick_btn = button(&mut box_ui, "WAV ファイルを選ぶ", Tone::Primary, pick_enabled);
        if !pick_enabled {
            let reason = "変換が終わるか停止するまで追加できません";
            describe(&pick_btn, reason);
            theme::hover_text(pick_btn, reason);
        } else if pick_btn.clicked() {
            actions.push(Action::Pick);
        }
        box_ui.add(
            egui::Label::new(theme::text_body(
                "処理はこの PC の中だけで行います。元のファイルは変更しません。",
                p.text_secondary,
            ))
            .wrap(),
        );

        // 4. Quiet guide to Tag Edit workspace
        ui.scope(|ui| {
            ui.set_max_width(box_w);
            ui.add(
                egui::Label::new(theme::text_body_wrap(
                    "既存ファイルの曲名・ジャケットだけを書き換えたい場合は、上部の「タグ編集」を使います。",
                    p.text_tertiary,
                ))
                .wrap(),
            );
        });
        add_end_air(ui, bottom);
    });
}

/// The air under an empty state's note, whose sheet ends at `bottom`: a step above the
/// execution bar once the sheet scrolls to its end, and no more than the room left while
/// it fits, so no bar appears just for the air.
pub(super) fn add_end_air(ui: &mut Ui, bottom: f32) {
    let room = bottom - ui.cursor().top();
    ui.add_space(if room < 0.0 {
        theme::SPACE_4
    } else {
        room.min(theme::SPACE_4)
    });
}

/// Live before -> after silence normalization diagram in the empty state (v2 §2.5, AC11).
/// Reacts immediately to Left Panel silence settings and format selection; uses only filled
/// rects, hairlines, and dashed lines (zero non-4px stroked rects; B3/H2).
fn paint_empty_before_after_diagram(ui: &mut Ui, width: f32, settings: &Settings, hovering: bool) {
    let p = theme::palette(ui.ctx());
    let height = 128.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let fmts = super::settings::format_list_label(settings.formats);
    let desc = if settings.normalize_enabled {
        format!(
            "無音正規化の仕上がりイメージ: 冒頭 {} ミリ秒、末尾 {} ミリ秒、出力形式 {fmts}",
            settings.head_ms.get(),
            settings.tail_ms.get()
        )
    } else {
        format!("変換の仕上がりイメージ: 無音はそのまま、出力形式 {fmts}")
    };
    response.widget_info(|| WidgetInfo::labeled(Role::Image, true, desc.clone()));

    let painter = ui.painter();
    let accent = if hovering { p.signal } else { p.line_control };
    let hair_w = theme::hair(ui.ctx());
    let label_w = 56.0;
    let bar_left = rect.left() + label_w;
    let bar_right = rect.right() - 8.0;

    // Top track ("処理前": uneven silences before normalization)
    let before_top = rect.top() + 8.0;
    let before_bot = before_top + 28.0;
    let before_mid = theme::snap_hairline(ui, (before_top + before_bot) * 0.5);
    painter.text(
        pos2(rect.left() + 4.0, before_mid),
        Align2::LEFT_CENTER,
        "処理前",
        theme::font_small(),
        p.text_tertiary,
    );
    let before_span = (bar_right - bar_left).max(40.0);
    let before_sound_l = bar_left + before_span * 0.28;
    let before_sound_r = bar_right - before_span * 0.08;
    for (x0, x1) in [(bar_left, before_sound_l), (before_sound_r, bar_right)] {
        let z = Rect::from_x_y_ranges(x0..=x1, before_top..=before_bot);
        painter.rect_filled(z, theme::RADIUS_NONE, p.bg_surface);
        painter.extend(Shape::dashed_line(
            &[pos2(x0, before_mid), pos2(x1, before_mid)],
            Stroke::new(hair_w, p.line_control),
            3.0,
            3.0,
        ));
    }
    let before_body =
        Rect::from_x_y_ranges(before_sound_l..=before_sound_r, before_top..=before_bot);
    painter.rect_filled(before_body, theme::RADIUS_NONE, p.bg_raised);
    let segs = 20;
    let seg_w = before_body.width() / segs as f32;
    for idx in 0..segs {
        let t = idx as f32 / (segs - 1) as f32;
        let x = theme::snap_hairline(ui, before_body.left() + (idx as f32 + 0.5) * seg_w);
        let env = (t * std::f32::consts::PI).sin().powf(0.65);
        let micro = 0.6 + 0.4 * ((idx as f32 * 1.9).sin().abs());
        let half_h = (9.0 * env * micro).max(2.0);
        painter.vline(
            x,
            egui::Rangef::new(before_mid - half_h, before_mid + half_h),
            Stroke::new(hair_w, p.text_tertiary),
        );
    }
    for x in [bar_left, bar_right] {
        let sx = theme::snap_hairline(ui, x);
        painter.vline(
            sx,
            egui::Rangef::new(before_top, before_bot),
            Stroke::new(hair_w, p.line_control),
        );
    }

    // Middle connector (vector down arrow + live settings summary, centered inside diagram)
    let conn_y = rect.top() + 54.0;
    let summary_raw = if settings.normalize_enabled {
        format!(
            "無音正規化（冒頭 {} ms ／ 末尾 {} ms）＋ {fmts} 出力",
            settings.head_ms.get(),
            settings.tail_ms.get()
        )
    } else {
        format!("無音はそのまま ＋ {fmts} 出力")
    };
    let text_budget = (bar_right - bar_left - 24.0).max(60.0);
    let summary_text =
        super::confirm::truncate_to_width(ui, &summary_raw, theme::font_small(), text_budget);
    let text_galley = painter.layout_no_wrap(
        summary_text,
        theme::font_small(),
        if hovering { p.signal } else { p.text_secondary },
    );
    let pair_w = 14.0 + text_galley.size().x;
    let pair_left = (bar_left + (before_span - pair_w) * 0.5).max(bar_left);
    let arrow_x = theme::snap_hairline(ui, pair_left + 4.0);
    let arrow_color = if hovering { p.signal } else { p.text_tertiary };
    let arrow_stroke = Stroke::new(theme::STROKE_ICON, arrow_color);
    painter.line_segment(
        [pos2(arrow_x, conn_y - 7.0), pos2(arrow_x, conn_y + 5.0)],
        arrow_stroke,
    );
    painter.add(Shape::line(
        vec![
            pos2(arrow_x - 3.5, conn_y + 1.5),
            pos2(arrow_x, conn_y + 5.5),
            pos2(arrow_x + 3.5, conn_y + 1.5),
        ],
        arrow_stroke,
    ));
    let clipped = painter.with_clip_rect(rect);
    clipped.galley(
        pos2(pair_left + 14.0, conn_y - text_galley.size().y * 0.5),
        text_galley,
        if hovering { p.signal } else { p.text_secondary },
    );

    // Bottom track ("処理後": normalized head/tail + brand-gradient sound region)
    let after_top = rect.top() + 72.0;
    let after_bot = after_top + 28.0;
    let after_mid = theme::snap_hairline(ui, (after_top + after_bot) * 0.5);
    painter.text(
        pos2(rect.left() + 4.0, after_mid),
        Align2::LEFT_CENTER,
        "処理後",
        theme::font_emphasis(),
        if hovering { p.signal } else { p.text_primary },
    );

    let scale = RulerScale::new(bar_left, bar_right);
    let (head_x, tail_x) = if settings.normalize_enabled {
        (
            scale.head_x(settings.head_ms.get()),
            scale.tail_x(settings.tail_ms.get()),
        )
    } else {
        (before_sound_l, before_sound_r)
    };

    for (x0, x1) in [(bar_left, head_x), (tail_x, bar_right)] {
        if x1 - x0 > 1.0 {
            let z = Rect::from_x_y_ranges(x0..=x1, after_top..=after_bot);
            painter.rect_filled(z, theme::RADIUS_NONE, p.bg_surface);
            painter.extend(Shape::dashed_line(
                &[pos2(x0, after_mid), pos2(x1, after_mid)],
                Stroke::new(hair_w, accent),
                3.0,
                3.0,
            ));
        }
    }

    let after_body = Rect::from_x_y_ranges(head_x..=tail_x, after_top..=after_bot);
    if after_body.width() > 0.0 {
        let mut mesh = egui::Mesh::default();
        let (c_from, c_to) = if settings.normalize_enabled {
            (p.brand_from, p.brand_to)
        } else {
            (p.bg_raised, p.bg_raised)
        };
        mesh.colored_vertex(after_body.left_top(), c_from);
        mesh.colored_vertex(after_body.right_top(), c_to);
        mesh.colored_vertex(after_body.right_bottom(), c_to);
        mesh.colored_vertex(after_body.left_bottom(), c_from);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(Shape::mesh(mesh));

        let a_segs = 22;
        let a_seg_w = after_body.width() / a_segs as f32;
        let bar_col = if settings.normalize_enabled {
            p.bg_base
        } else {
            p.text_secondary
        };
        for idx in 0..a_segs {
            let t = idx as f32 / (a_segs - 1) as f32;
            let x = theme::snap_hairline(ui, after_body.left() + (idx as f32 + 0.5) * a_seg_w);
            let env = (t * std::f32::consts::PI).sin().powf(0.65);
            let micro = 0.65 + 0.35 * ((idx as f32 * 1.9).sin().abs());
            let half_h = (9.5 * env * micro).max(2.0);
            painter.vline(
                x,
                egui::Rangef::new(after_mid - half_h, after_mid + half_h),
                Stroke::new(hair_w, bar_col),
            );
        }
    }

    for x in [bar_left, head_x, tail_x, bar_right] {
        let sx = theme::snap_hairline(ui, x);
        painter.vline(
            sx,
            egui::Rangef::new(after_top, after_bot),
            Stroke::new(hair_w, accent),
        );
    }

    // Bottom real-value labels aligned to the after track
    let caption_y = rect.top() + 114.0;
    if settings.normalize_enabled {
        painter.text(
            pos2(bar_left, caption_y),
            Align2::LEFT_CENTER,
            format!("冒頭 {} ms", settings.head_ms.get()),
            theme::font_num_small(),
            if hovering { p.signal } else { p.text_secondary },
        );
        painter.text(
            pos2(bar_right, caption_y),
            Align2::RIGHT_CENTER,
            format!("末尾 {} ms", settings.tail_ms.get()),
            theme::font_num_small(),
            if hovering { p.signal } else { p.text_secondary },
        );
    } else {
        painter.text(
            pos2((bar_left + bar_right) * 0.5, caption_y),
            Align2::CENTER_CENTER,
            "無音の長さは変えず、形式のみ変換します",
            theme::font_small(),
            p.text_secondary,
        );
    }
}

/// Compact side-by-side before -> after silence normalization diagram (44–48 pt tall, 4 px grid)
/// shown on short viewports (`avail.y < 376 pt`: `V2`, `V3`, `V4`, `V8`) so the live visual
/// diagram stays present on all 10 viewports while keeping the drop zone and Tag Edit guide
/// cleanly above the fold.
fn paint_empty_before_after_diagram_compact(
    ui: &mut Ui,
    width: f32,
    height: f32,
    settings: &Settings,
    hovering: bool,
) {
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let fmts = super::settings::format_list_label(settings.formats);
    let desc = if settings.normalize_enabled {
        format!(
            "無音正規化の仕上がりイメージ: 冒頭 {} ミリ秒、末尾 {} ミリ秒、出力形式 {fmts}",
            settings.head_ms.get(),
            settings.tail_ms.get()
        )
    } else {
        format!("変換の仕上がりイメージ: 無音はそのまま、出力形式 {fmts}")
    };
    response.widget_info(|| WidgetInfo::labeled(Role::Image, true, desc.clone()));

    let painter = ui.painter().with_clip_rect(rect);
    let accent = if hovering { p.signal } else { p.line_control };
    let hair_w = theme::hair(ui.ctx());

    let arrow_gap = 28.0;
    let pad_x = 4.0;
    let half_w = ((width - arrow_gap - 2.0 * pad_x) * 0.5).max(80.0);
    let left_x0 = rect.left() + pad_x;
    let left_x1 = left_x0 + half_w;
    let right_x0 = left_x1 + arrow_gap;
    let right_x1 = (rect.right() - pad_x).max(right_x0 + 80.0);

    // Top labels row: left "処理前", right "処理後" + live silence/format readout
    let label_y = rect.top() + 8.0;
    painter.text(
        pos2(left_x0, label_y),
        Align2::LEFT_CENTER,
        "処理前",
        theme::font_small(),
        p.text_tertiary,
    );
    painter.text(
        pos2(right_x0, label_y),
        Align2::LEFT_CENTER,
        "処理後",
        theme::font_small(),
        if hovering { p.signal } else { p.text_primary },
    );
    let readout_raw = if settings.normalize_enabled {
        format!(
            "{}/{} ms ／ {fmts}",
            settings.head_ms.get(),
            settings.tail_ms.get()
        )
    } else {
        format!("無音そのまま ／ {fmts}")
    };
    let readout_budget = (right_x1 - right_x0 - 48.0).max(36.0);
    let readout = super::confirm::truncate_to_width(
        ui,
        &readout_raw,
        theme::font_num_small(),
        readout_budget,
    );
    painter.text(
        pos2(right_x1, label_y),
        Align2::RIGHT_CENTER,
        readout,
        theme::font_num_small(),
        if hovering { p.signal } else { p.text_secondary },
    );

    // Side-by-side waveform bars
    let bar_top = rect.top() + 18.0;
    let bar_bot = (rect.bottom() - 2.0).max(bar_top + 18.0);
    let bar_mid = theme::snap_hairline(ui, (bar_top + bar_bot) * 0.5);

    // Left bar ("処理前": uneven head/tail silences)
    let before_span = (left_x1 - left_x0).max(40.0);
    let before_sound_l = left_x0 + before_span * 0.28;
    let before_sound_r = left_x1 - before_span * 0.08;
    for (x0, x1) in [(left_x0, before_sound_l), (before_sound_r, left_x1)] {
        let z = Rect::from_x_y_ranges(x0..=x1, bar_top..=bar_bot);
        painter.rect_filled(z, theme::RADIUS_NONE, p.bg_surface);
        painter.extend(Shape::dashed_line(
            &[pos2(x0, bar_mid), pos2(x1, bar_mid)],
            Stroke::new(hair_w, p.line_control),
            3.0,
            3.0,
        ));
    }
    let before_body = Rect::from_x_y_ranges(before_sound_l..=before_sound_r, bar_top..=bar_bot);
    painter.rect_filled(before_body, theme::RADIUS_NONE, p.bg_raised);
    let b_segs = 12;
    let b_seg_w = before_body.width() / b_segs as f32;
    for idx in 0..b_segs {
        let t = idx as f32 / (b_segs - 1) as f32;
        let x = theme::snap_hairline(ui, before_body.left() + (idx as f32 + 0.5) * b_seg_w);
        let env = (t * std::f32::consts::PI).sin().powf(0.65);
        let micro = 0.6 + 0.4 * ((idx as f32 * 1.9).sin().abs());
        let half_h = (8.0 * env * micro).max(2.0);
        painter.vline(
            x,
            egui::Rangef::new(bar_mid - half_h, bar_mid + half_h),
            Stroke::new(hair_w, p.text_tertiary),
        );
    }
    for x in [left_x0, left_x1] {
        let sx = theme::snap_hairline(ui, x);
        painter.vline(
            sx,
            egui::Rangef::new(bar_top, bar_bot),
            Stroke::new(hair_w, p.line_control),
        );
    }

    // Center right-pointing vector arrow
    let arrow_cx = (left_x1 + right_x0) * 0.5;
    let arrow_color = if hovering { p.signal } else { p.text_tertiary };
    let arrow_stroke = Stroke::new(theme::STROKE_ICON, arrow_color);
    painter.line_segment(
        [pos2(arrow_cx - 7.0, bar_mid), pos2(arrow_cx + 5.0, bar_mid)],
        arrow_stroke,
    );
    painter.add(Shape::line(
        vec![
            pos2(arrow_cx + 1.5, bar_mid - 3.5),
            pos2(arrow_cx + 5.5, bar_mid),
            pos2(arrow_cx + 1.5, bar_mid + 3.5),
        ],
        arrow_stroke,
    ));

    // Right bar ("処理後": live normalized silence boundaries + brand gradient)
    let after_span = (right_x1 - right_x0).max(40.0);
    let scale = RulerScale::new(right_x0, right_x1);
    let (head_x, tail_x) = if settings.normalize_enabled {
        (
            scale.head_x(settings.head_ms.get()),
            scale.tail_x(settings.tail_ms.get()),
        )
    } else {
        (right_x0 + after_span * 0.28, right_x1 - after_span * 0.08)
    };
    for (x0, x1) in [(right_x0, head_x), (tail_x, right_x1)] {
        if x1 - x0 > 1.0 {
            let z = Rect::from_x_y_ranges(x0..=x1, bar_top..=bar_bot);
            painter.rect_filled(z, theme::RADIUS_NONE, p.bg_surface);
            painter.extend(Shape::dashed_line(
                &[pos2(x0, bar_mid), pos2(x1, bar_mid)],
                Stroke::new(hair_w, accent),
                3.0,
                3.0,
            ));
        }
    }
    let after_body = Rect::from_x_y_ranges(head_x..=tail_x, bar_top..=bar_bot);
    if after_body.width() > 0.0 {
        let mut mesh = egui::Mesh::default();
        let (c_from, c_to) = if settings.normalize_enabled {
            (p.brand_from, p.brand_to)
        } else {
            (p.bg_raised, p.bg_raised)
        };
        mesh.colored_vertex(after_body.left_top(), c_from);
        mesh.colored_vertex(after_body.right_top(), c_to);
        mesh.colored_vertex(after_body.right_bottom(), c_to);
        mesh.colored_vertex(after_body.left_bottom(), c_from);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(Shape::mesh(mesh));

        let a_segs = 14;
        let a_seg_w = after_body.width() / a_segs as f32;
        let bar_col = if settings.normalize_enabled {
            p.bg_base
        } else {
            p.text_secondary
        };
        for idx in 0..a_segs {
            let t = idx as f32 / (a_segs - 1) as f32;
            let x = theme::snap_hairline(ui, after_body.left() + (idx as f32 + 0.5) * a_seg_w);
            let env = (t * std::f32::consts::PI).sin().powf(0.65);
            let micro = 0.65 + 0.35 * ((idx as f32 * 1.9).sin().abs());
            let half_h = (8.5 * env * micro).max(2.0);
            painter.vline(
                x,
                egui::Rangef::new(bar_mid - half_h, bar_mid + half_h),
                Stroke::new(hair_w, bar_col),
            );
        }
    }
    for x in [right_x0, head_x, tail_x, right_x1] {
        let sx = theme::snap_hairline(ui, x);
        painter.vline(
            sx,
            egui::Rangef::new(bar_top, bar_bot),
            Stroke::new(hair_w, accent),
        );
    }
}

// ---------------------------------------------------------------------------
// Convert Track Sheet (1 Row = 1 Track; §4.1, §4.2, §4.4, §5.6)
// ---------------------------------------------------------------------------

/// Renders the Convert track sheet (toolbar, optional OGG/Ready notice, header, rows).
#[allow(clippy::too_many_arguments)]
/// What the track sheet shows besides the tracks: a tool's proposed results and
/// tracks whose output name cannot be made (§4.6, §4.9).
pub(super) struct SheetExtras<'a> {
    pub preview: Option<&'a ToolPreview<EntryId>>,
    pub name_problems: &'a HashMap<EntryId, OutputNameError>,
    pub convert_notice: Option<(NoticeTone, &'a str)>,
    pub preset_notice: Option<&'a str>,
}

/// Returns `true` when the top run-summary band should render above the track table:
/// either after a finished run (no queued items remain) or immediately after a user-requested
/// stop while queued items remain.
pub(super) fn shows_run_summary_band(session: &Session, run: Run) -> bool {
    run == Run::Idle
        && session
            .last_summary
            .as_ref()
            .is_some_and(|summary| summary.stopped || !session.can_plan())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show_track_sheet(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &mut Settings,
    playback: &PlaybackSession,
    run: Run,
    wide: bool,
    convert_mode: super::ConvertViewMode,
    narrow_inspector_open: &mut bool,
    hovering: bool,
    state: &mut ConvertTableState,
    tools: &mut ToolsState,
    extras: &SheetExtras<'_>,
    textures: &mut ArtworkTextureCache,
    artwork_previews: &ArtworkPreviewCache,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let locked = run.locked();
    let convert_focus = convert_mode == super::ConvertViewMode::ConvertFocus;
    let ogg_tags_disabled = is_ogg_tags_disabled(settings);
    ui.spacing_mut().item_spacing.y = 0.0;
    let tool_buttons_width = ui.available_width();
    let has_tag_edits = !session.batch_metadata_patch.is_empty()
        || !session.metadata_overrides.is_empty()
        || !session.rules().is_empty()
        || session.output_name_template().is_some();

    // 1. Toolbar (40 px tall, flat surface + bottom hairline), the F6 "ツール" region
    let toolbar_rect = keyboard::region(ui, Region::Tools, |ui| {
        Frame::new()
            .fill(p.bg_surface)
            .inner_margin(Margin::symmetric(
                theme::SPACE_3 as i8,
                theme::SPACE_1 as i8,
            ))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let add_text = if convert_focus && tool_buttons_width >= 400.0 {
                        "WAV を追加"
                    } else {
                        "追加"
                    };
                    let add_resp =
                        icon_text_button(ui, add_text, Tone::Neutral, !locked, paint_plus);
                    ui.ctx().accesskit_node_builder(add_resp.id, |node| {
                        node.set_label("WAV を追加");
                    });
                    let add_tip = if locked {
                        "変換が終わるか停止するまで曲を追加できません"
                    } else {
                        "WAV ファイルを追加 (Ctrl+O)"
                    };
                    describe(&add_resp, add_tip);
                    if theme::hover_text(add_resp, add_tip).clicked() {
                        actions.push(Action::Pick);
                    }
                    let clear_resp =
                        icon_text_button(ui, "クリア", Tone::Neutral, !locked, paint_clear);
                    if locked {
                        let tip = "変換が終わるか停止するまで一覧をクリアできません";
                        describe(&clear_resp, tip);
                        theme::hover_text(clear_resp, tip);
                    } else if clear_resp.clicked() {
                        actions.push(Action::Session(Command::Reset));
                    }

                    // Tag tools only appear inside TagAdjust mode (v2 §2.1, §2.6, A22).
                    if !convert_focus {
                        let editable = !locked && !ogg_tags_disabled;
                        if wide && tool_buttons_width >= TOOLBAR_FULL_WIDTH {
                            tool_buttons(
                                ui,
                                tools,
                                Workspace::Convert,
                                &[
                                    ToolKind::FilenameToTag,
                                    ToolKind::TextList,
                                    ToolKind::AutoNumber,
                                ],
                                &[
                                    (ToolKind::TagToTag, ""),
                                    (ToolKind::TagToFilename, ""),
                                    (ToolKind::ReplaceClean, ""),
                                ],
                                "ほかのツール…",
                                editable,
                            );
                        } else {
                            tool_buttons(
                                ui,
                                tools,
                                Workspace::Convert,
                                &[],
                                &[
                                    (ToolKind::FilenameToTag, ""),
                                    (ToolKind::TextList, ""),
                                    (ToolKind::AutoNumber, "Ctrl+K"),
                                    (ToolKind::TagToTag, ""),
                                    (ToolKind::TagToFilename, ""),
                                    (ToolKind::ReplaceClean, ""),
                                ],
                                "ツール…",
                                editable,
                            );
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        if convert_focus {
                            let pending_tag_changes = if has_tag_edits {
                                let editable: Vec<&TrackRow<'_>> =
                                    rows.iter().filter(|r| r.editable).collect();
                                let (tag_fields, art_changes, _) =
                                    convert_change_counts(ui, session, &editable, settings);
                                let total = tag_fields + art_changes;
                                if total > 0 {
                                    total
                                } else {
                                    session.rules().len()
                                        + usize::from(session.output_name_template().is_some())
                                }
                            } else {
                                0
                            };
                            let show_inline_badge =
                                pending_tag_changes > 0 && tool_buttons_width >= 460.0;
                            let tag_btn = tag_adjust_trigger_button(
                                ui,
                                has_tag_edits && !show_inline_badge,
                                has_tag_edits,
                                !locked,
                            );
                            if tag_btn.clicked() {
                                actions.push(Action::SetConvertMode(
                                    super::ConvertViewMode::TagAdjust,
                                ));
                            }
                            if show_inline_badge {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                                    let (dot_r, dot_resp) =
                                        ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                                    ui.painter().circle_filled(
                                        dot_r.center(),
                                        theme::CHANGE_DOT_RADIUS,
                                        p.edited,
                                    );
                                    dot_resp.widget_info(|| {
                                        WidgetInfo::labeled(Role::Image, true, "タグ変更あり")
                                    });
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "タグ変更 {pending_tag_changes}"
                                        ))
                                        .font(theme::font_num_small())
                                        .color(p.text_secondary),
                                    );
                                });
                            }
                        } else if !wide {
                            let lbl = if *narrow_inspector_open {
                                "編集を閉じる"
                            } else {
                                "編集"
                            };
                            if toggle_button(ui, lbl, *narrow_inspector_open, true).clicked() {
                                *narrow_inspector_open = !*narrow_inspector_open;
                            }
                        }

                        let total_ms: u64 =
                            rows.iter().filter_map(TrackRow::display_duration_ms).sum();
                        let has_dur = rows.iter().any(|r| r.display_duration_ms().is_some());
                        if has_dur && tool_buttons_width >= 380.0 {
                            ui.label(
                                egui::RichText::new(format_duration_short_ms(total_ms))
                                    .font(theme::font_num_table())
                                    .color(p.text_secondary),
                            );
                        }
                        ui.label(
                            egui::RichText::new(format!("{} 曲", rows.len()))
                                .font(theme::font_num_table())
                                .color(p.text_primary),
                        );
                    });
                });
            })
            .response
            .rect
    });
    theme::hline_hair(
        ui,
        toolbar_rect.x_range(),
        toolbar_rect.bottom(),
        p.line_hair,
    );

    // 2. Active rules, optional OGG tag notice (TagAdjust only), and folded notices.
    // Output destination lives in the Left Panel / narrow top bar (v2 §2.4 #2).
    let show_ogg_notice = !convert_focus && ogg_tags_disabled;
    let has_rules = !session.rules().is_empty() || session.output_name_template().is_some();
    let has_folded_notices = extras.convert_notice.is_some() || extras.preset_notice.is_some();
    let has_scroll_bands = has_folded_notices || show_ogg_notice || has_rules;
    if has_scroll_bands {
        let room = ui.available_height()
            - theme::TABLE_HEADER_HEIGHT
            - theme::table_header_body_gap(ui.ctx())
            - theme::TABLE_ROW_HEIGHT;
        let band_height = theme::CONTROL_HEIGHT + 2.0 * theme::SPACE_1;
        let max_h = theme::round_down_grid(room).max(band_height.min(room.max(0.0)));
        ui.scope(|ui| {
            ui.spacing_mut().scroll = theme::sheet_scroll_style();
            let area = egui::ScrollArea::vertical()
                .id_salt("sheet-bands")
                .auto_shrink([false, true])
                .min_scrolled_height(band_height.min(max_h))
                .max_height(max_h);
            theme::show_following_focus(area, ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if let Some((tone, msg)) = extras.convert_notice {
                    if notice_band(ui, msg, tone, Some("通知を閉じる")) {
                        actions.push(Action::DismissConvertNotice);
                    }
                }
                if let Some(msg) = extras.preset_notice {
                    if notice_band(ui, msg, NoticeTone::Info, Some("プリセット通知を閉じる"))
                    {
                        actions.push(Action::DismissPresetNotice);
                    }
                }
                if show_ogg_notice {
                    show_ogg_tag_notice(ui, settings, locked);
                }
                if has_rules {
                    show_rule_chips(ui, session, locked, actions);
                }
            });
        });
    }

    // 2.5. Completion or stop summary band directly above the table (v2 §2.1 (3), §2.7 #1, AC11).
    if shows_run_summary_band(session, run) {
        if let Some(summary) = session.last_summary.as_ref() {
            show_completion_summary_band(ui, session, rows, summary, locked, actions);
        }
    }

    // 3. Column layout calculation (ConvertFocus: conversion columns + optional completion silence
    // columns; TagAdjust: tag columns)
    let table_w = ui.available_width();
    let max_formats = rows
        .iter()
        .map(|r| r.formats.len())
        .max()
        .unwrap_or_else(|| settings.formats.iter().count())
        .max(1);
    let cb_w = theme::CONTROL_HEIGHT; // 32
    let base_num_w = 36.0;
    let art_w = if convert_focus { 0.0 } else { 32.0 };
    let base_dur_w = 52.0;
    let menu_w = theme::CONTROL_HEIGHT; // 32
    let h_pad = theme::SPACE_2 * 2.0; // 16
    let gap = theme::SPACE_1; // 4
    let last_run = session.last_run_settings.as_ref();
    let has_silence_results = convert_focus
        && run == Run::Idle
        && rows.iter().any(|r| r.silence_result(last_run).is_some());

    let output_width = |stamp_w| max_formats as f32 * stamp_w + (max_formats - 1) as f32 * gap;
    let cols = if convert_focus && has_silence_results {
        let play_w = theme::CONTROL_HEIGHT;
        let measure_num_small = |sample: &str| {
            ui.painter()
                .layout_no_wrap(
                    sample.to_owned(),
                    theme::font_num_small(),
                    Color32::PLACEHOLDER,
                )
                .size()
                .x
        };
        let dur_sample_arrow = format!("{} → {}", "00:00", "00:00");
        let sil_sample_arrow = format!("{} → {}", "36200", "1000 ms");
        let dur_col_w = theme::round_up_grid(
            measure_num_small("00:00（変化なし）").max(measure_num_small(&dur_sample_arrow)) + 12.0,
        )
        .max(104.0);
        let sil_col_w = theme::round_up_grid(
            measure_num_small(&sil_sample_arrow).max(measure_num_small("1000 ms（変更なし）"))
                + 12.0,
        )
        .max(120.0);

        // Wide viewports (>= 900 pt) prefer dedicated Head/Tail silence columns (v2 §2.7 #2);
        // narrow viewports (< 900 pt) or multi-format sheets where dedicated columns would
        // starve the filename column fall back cleanly to an aligned sub-row below the filename.
        let fixed_wide =
            cb_w + base_num_w + play_w + dur_col_w + sil_col_w * 2.0 + menu_w + h_pad + gap * 8.0;
        let room_wide = |stamp_w| table_w - fixed_wide - output_width(stamp_w);
        let wide_stamp_w = if max_formats > 1 && room_wide(FORMAT_STAMP_WIDTH) < 120.0 {
            COMPACT_STAMP_WIDTH
        } else {
            FORMAT_STAMP_WIDTH
        };
        let use_silence_cols = wide && room_wide(wide_stamp_w) >= 96.0;

        if use_silence_cols {
            let file_w = theme::round_down_grid(room_wide(wide_stamp_w).max(64.0));
            SheetColumns {
                convert_focus: true,
                completion_view: true,
                silence_cols: true,
                silence_subrow: false,
                dur_before_after: true,
                show_num: true,
                show_play: true,
                cb_w,
                num_w: base_num_w,
                play_w,
                art_w: 0.0,
                file_w,
                title_w: 0.0,
                artist_w: 0.0,
                album_w: 0.0,
                tags: 0,
                dur_w: dur_col_w,
                head_w: sil_col_w,
                tail_w: sil_col_w,
                out_w: output_width(wide_stamp_w),
                stamp_w: wide_stamp_w,
                menu_w,
            }
        } else {
            // Design §2.2: on narrow multi-format sheets (< 560 pt && max_formats > 1), omit `#`
            // so the filename keeps >= 108 pt alongside the 32 pt play button.
            let show_num = !(table_w < 560.0 && max_formats > 1);
            let num_w = if show_num { base_num_w } else { 0.0 };
            let gaps = if show_num { 6.0 } else { 5.0 };
            let fixed_no_dur = cb_w + num_w + play_w + menu_w + h_pad + gap * gaps;
            let room_with_dur =
                |dur_w, stamp_w| table_w - fixed_no_dur - dur_w - output_width(stamp_w);
            let stamp_w =
                if max_formats > 1 && room_with_dur(base_dur_w, FORMAT_STAMP_WIDTH) < 120.0 {
                    COMPACT_STAMP_WIDTH
                } else {
                    FORMAT_STAMP_WIDTH
                };
            let (dur_w, dur_before_after) = if room_with_dur(dur_col_w, stamp_w) >= 112.0 {
                (dur_col_w, true)
            } else {
                (base_dur_w, false)
            };
            let file_w = theme::round_down_grid(room_with_dur(dur_w, stamp_w).max(64.0));
            SheetColumns {
                convert_focus: true,
                completion_view: true,
                silence_cols: false,
                silence_subrow: true,
                dur_before_after,
                show_num,
                show_play: true,
                cb_w,
                num_w,
                play_w,
                art_w: 0.0,
                file_w,
                title_w: 0.0,
                artist_w: 0.0,
                album_w: 0.0,
                tags: 0,
                dur_w,
                head_w: 0.0,
                tail_w: 0.0,
                out_w: output_width(stamp_w),
                stamp_w,
                menu_w,
            }
        }
    } else if convert_focus {
        let play_w = theme::CONTROL_HEIGHT;
        // Design §2.2: omit `#` only on narrow multi-format sheets (< 560 pt && max_formats > 1)
        // so 4-format V4 still gives the filename 108 pt alongside the 32 pt play button.
        let show_num = !(table_w < 560.0 && max_formats > 1);
        let num_w = if show_num { base_num_w } else { 0.0 };
        let gaps = if show_num { 6.0 } else { 5.0 };
        let fixed_w = cb_w + num_w + play_w + base_dur_w + menu_w + h_pad;
        let room_for_file = |stamp_w| table_w - fixed_w - output_width(stamp_w) - gap * gaps;
        let stamp_w = if max_formats > 1 && room_for_file(FORMAT_STAMP_WIDTH) < 120.0 {
            COMPACT_STAMP_WIDTH
        } else {
            FORMAT_STAMP_WIDTH
        };
        let file_w = theme::round_down_grid(room_for_file(stamp_w).max(64.0));
        SheetColumns {
            convert_focus: true,
            completion_view: false,
            silence_cols: false,
            silence_subrow: false,
            dur_before_after: false,
            show_num,
            show_play: true,
            cb_w,
            num_w,
            play_w,
            art_w: 0.0,
            file_w,
            title_w: 0.0,
            artist_w: 0.0,
            album_w: 0.0,
            tags: 0,
            dur_w: base_dur_w,
            head_w: 0.0,
            tail_w: 0.0,
            out_w: output_width(stamp_w),
            stamp_w,
            menu_w,
        }
    } else {
        // Design §2.2: TagAdjust keeps the 32 pt play column from >= 620 pt logical width up;
        // narrower viewports (V3/V4) fold it into the row menu, keyboard P/Ctrl+Space, and inspector.
        let show_play = ui.ctx().content_rect().width() >= TAG_ADJUST_PLAY_COL_MIN_WIDTH;
        let play_w = if show_play {
            theme::CONTROL_HEIGHT
        } else {
            0.0
        };
        let fixed_w = cb_w + base_num_w + play_w + art_w + base_dur_w + menu_w + h_pad;
        let extra_gap = usize::from(show_play);
        let names_room = |tags: usize, stamp_w| {
            table_w - fixed_w - output_width(stamp_w) - gap * (6 + extra_gap + tags) as f32
        };
        let stamp_w = if max_formats > 1 && names_room(1, FORMAT_STAMP_WIDTH) < 128.0 {
            COMPACT_STAMP_WIDTH
        } else {
            FORMAT_STAMP_WIDTH
        };
        let names_room = |tags| names_room(tags, stamp_w);
        let tags = if names_room(3) >= 340.0 {
            3
        } else if names_room(2) >= 192.0 {
            2
        } else {
            usize::from(names_room(1) >= 2.0 * theme::CONTROL_HEIGHT)
        };
        let flex = names_room(tags).max(0.0);
        let (file_w, title_w, artist_w, album_w) = name_column_widths(flex, tags);
        SheetColumns {
            convert_focus: false,
            completion_view: false,
            silence_cols: false,
            silence_subrow: false,
            dur_before_after: false,
            show_num: true,
            show_play,
            cb_w,
            num_w: base_num_w,
            play_w,
            art_w,
            file_w,
            title_w,
            artist_w,
            album_w,
            tags,
            dur_w: base_dur_w,
            head_w: 0.0,
            tail_w: 0.0,
            out_w: output_width(stamp_w),
            stamp_w,
            menu_w,
        }
    };
    // Drop any inline edit if its column is hidden or we are in ConvertFocus (A22).
    if convert_focus
        || state.inline_edit.as_ref().is_some_and(|edit| {
            !cols
                .nav()
                .iter()
                .any(|col| col.inline_column() == Some(edit.column))
        })
    {
        state.inline_edit = None;
    }

    // 5–6. The header row and the track rows are one table for assistive tech:
    // Table, Row, ColumnHeader and Cell with their indices (§6.4).
    let all_selected = !rows.is_empty() && rows.iter().all(|r| session.selection.contains(r.id));
    let mut body_top = ui.cursor().top();
    let mut table_rect_start = ui.available_rect_before_wrap();
    let table = UiBuilder::new()
        .accessibility_role(Role::Table)
        .accessibility_label("変換トラック一覧");
    keyboard::region(ui, Region::Table, |ui| {
        ui.scope_builder(table, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
                node.set_row_count(rows.len() + 1);
                node.set_column_count(cols.nav().len() + 1);
            });
            // Header (32 px tall, bg.base + bottom hairline)
            let header_rect = Frame::new()
                .fill(p.bg_base)
                .inner_margin(Margin::symmetric(theme::SPACE_2 as i8, 0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(theme::TABLE_HEADER_HEIGHT);
                    let header_row = UiBuilder::new()
                        .accessibility_role(Role::Row)
                        .accessibility_label(HEADER_ROW_LABEL);
                    ui.scope_builder(header_row, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            // Not a Tab stop: Ctrl+A and Esc select and clear from the cells (§6.3).
                            let mut select_all = all_selected;
                            let cb = checkbox_with_sense(
                                ui,
                                &mut select_all,
                                None,
                                !rows.is_empty(),
                                Sense::CLICK,
                            );
                            ui.ctx().accesskit_node_builder(cb.id, |node| {
                                node.set_label("すべての曲を選択");
                            });
                            set_cell_column(ui, &cb, 0);
                            if cb.changed() {
                                if select_all {
                                    actions.push(Action::Session(Command::SelectAll));
                                } else {
                                    actions.push(Action::Session(Command::ClearSelection));
                                }
                            }
                            for col in cols.nav() {
                                let (text, name, width, align) = match col {
                                    SheetCol::Number => {
                                        ("#", "番号列", cols.num_w, Align2::RIGHT_CENTER)
                                    }
                                    SheetCol::Play => {
                                        ("", "試聴列", cols.play_w, Align2::CENTER_CENTER)
                                    }
                                    SheetCol::Artwork => {
                                        ("画", "ジャケット列", cols.art_w, Align2::CENTER_CENTER)
                                    }
                                    SheetCol::FileName => (
                                        "ファイル名",
                                        "ファイル名列",
                                        cols.file_w,
                                        Align2::LEFT_CENTER,
                                    ),
                                    SheetCol::Title => (
                                        "タイトル",
                                        "タイトル列",
                                        cols.title_w,
                                        Align2::LEFT_CENTER,
                                    ),
                                    SheetCol::Artist => (
                                        "アーティスト",
                                        "アーティスト列",
                                        cols.artist_w,
                                        Align2::LEFT_CENTER,
                                    ),
                                    SheetCol::Album => (
                                        "アルバム",
                                        "アルバム列",
                                        cols.album_w,
                                        Align2::LEFT_CENTER,
                                    ),
                                    SheetCol::Duration => {
                                        ("長さ", "長さ列", cols.dur_w, Align2::RIGHT_CENTER)
                                    }
                                    SheetCol::HeadSilence => (
                                        "冒頭無音",
                                        "冒頭無音列",
                                        cols.head_w,
                                        Align2::RIGHT_CENTER,
                                    ),
                                    SheetCol::TailSilence => (
                                        "末尾無音",
                                        "末尾無音列",
                                        cols.tail_w,
                                        Align2::RIGHT_CENTER,
                                    ),
                                    SheetCol::Output => {
                                        if cols.completion_view {
                                            ("結果", "結果列", cols.out_w, Align2::LEFT_CENTER)
                                        } else {
                                            ("出力", "出力列", cols.out_w, Align2::LEFT_CENTER)
                                        }
                                    }
                                    SheetCol::Menu => {
                                        ("", "操作列", cols.menu_w, Align2::CENTER_CENTER)
                                    }
                                };
                                header_label(ui, text, name, cols.index(*col) + 1, width, align);
                            }
                        });
                    });
                })
                .response
                .rect;
            theme::hline_hair(ui, header_rect.x_range(), header_rect.bottom(), p.line_hair);
            // Keep 4 px separation below the 32 px header controls at every scroll position (B3/H9).
            let header_gap = theme::table_header_body_gap(ui.ctx());
            if header_gap > 0.0 {
                ui.add_space(header_gap);
            }

            // 6. Scrollable body (1 row = 1 track, line.hair dividers, no striping; §5.6)
            body_top = ui.cursor().top();
            table_rect_start = ui.available_rect_before_wrap();
            let body = SheetBody {
                session,
                rows,
                settings,
                playback,
                run,
                ogg_tags_disabled,
                cols,
                extras,
            };
            show_sheet_body(ui, &body, state, textures, artwork_previews, actions);
        })
    });

    // 7. Drag-hover acceptance overlay over the table (§4.2)
    if hovering {
        let overlay_rect = Rect::from_min_max(
            pos2(table_rect_start.left(), body_top),
            table_rect_start.right_bottom(),
        );
        let (border_color, label) = if locked {
            (p.warning, "実行中はファイルを追加できません")
        } else {
            (p.signal, "ここへドロップして WAV を追加")
        };
        paint_drop_outline(ui, overlay_rect, border_color);
        let painter = ui.painter();
        let pill = Rect::from_center_size(overlay_rect.center(), vec2(280.0, 44.0));
        painter.rect(
            pill,
            theme::RADIUS_SURFACE,
            p.bg_overlay,
            Stroke::new(theme::hair(ui.ctx()), border_color),
            egui::StrokeKind::Inside,
        );
        painter.text(
            pill.center(),
            Align2::CENTER_CENTER,
            label,
            theme::font_emphasis(),
            p.text_primary,
        );
    }
}

/// The 4 px inset leaves the drop outline clear of the table dividers (B3).
pub(super) fn paint_drop_outline(ui: &Ui, rect: Rect, color: Color32) {
    let rect = rect.shrink(theme::SPACE_1);
    let size = vec2(
        theme::round_down_grid(rect.width()),
        theme::round_down_grid(rect.height()),
    );
    if size.x <= 0.0 || size.y <= 0.0 {
        return;
    }
    ui.painter().rect_stroke(
        Rect::from_min_size(rect.min, size),
        theme::RADIUS_NONE,
        Stroke::new(theme::STROKE_FOCUS, color),
        egui::StrokeKind::Inside,
    );
}

/// What every row of the sheet reads.
struct SheetBody<'a> {
    session: &'a Session,
    rows: &'a [TrackRow<'a>],
    settings: &'a Settings,
    playback: &'a PlaybackSession,
    run: Run,
    ogg_tags_disabled: bool,
    cols: SheetColumns,
    extras: &'a SheetExtras<'a>,
}

/// A row's height before it has been drawn: the 36 px line, optional narrow silence sub-row,
/// and one line per failure.
fn estimated_row_height(row: &TrackRow<'_>, silence_subrow: bool) -> f32 {
    let read_failed = matches!(row.primary.input_metadata, InputMetadata::Failed(_));
    let notes = row.failures.len() + usize::from(read_failed && row.failures.is_empty());
    let silence_extra = if silence_subrow && !row.done_output_paths.is_empty() {
        20.0
    } else {
        0.0
    };
    theme::TABLE_ROW_HEIGHT + silence_extra + notes as f32 * 24.0
}

/// The rows of the sheet, only those in view laid out (B9). The focused cell's
/// keys are read before the rows are drawn (§6.3).
fn show_sheet_body(
    ui: &mut Ui,
    body: &SheetBody<'_>,
    state: &mut ConvertTableState,
    textures: &mut ArtworkTextureCache,
    artwork_previews: &ArtworkPreviewCache,
    actions: &mut Vec<Action>,
) {
    let rows = body.rows;
    let nav = body.cols.nav();
    let ids: Vec<EntryId> = rows.iter().map(|row| row.id).collect();
    state.grid.retain(&ids, ui.ctx());
    if let Some((row_id, col)) = state.grid.focused(ui) {
        let native_enter = matches!(nav.get(col), Some(SheetCol::Menu | SheetCol::Play));
        let keys = state.grid.read_keys(ui, native_enter);
        apply_sheet_keys(body, state, (row_id, col), &keys, actions);
    }

    // Measured heights hold while width, open tool, lock, convert_focus, silence sub-row, and column toggles stay the same.
    let key = (
        ui.available_width().round() as u32,
        body.extras.preview.is_some(),
        body.run.locked(),
        body.cols.convert_focus,
        body.cols.silence_subrow,
        body.cols.show_num,
        body.cols.show_play,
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
    let min_body_h = if body.playback.is_dock_visible() {
        20.0
    } else {
        theme::TABLE_ROW_HEIGHT
    };
    let body_avail = ui.available_height().max(min_body_h);
    let window_width = ui.ctx().content_rect().width();
    let (shown_preview_cols, file_preview_hidden) = body
        .cols
        .column_spans()
        .visible_preview_columns(window_width);
    let under_overlay = exposed_sheet_width(window_width).is_some();
    grid::show_measured_rows(
        ui,
        Some(
            egui::ScrollArea::vertical()
                .id_salt("convert-tracksheet-rows")
                .min_scrolled_height(body_avail.min(theme::TABLE_ROW_HEIGHT))
                .max_height(body_avail)
                .auto_shrink([false, false]),
        ),
        &ids,
        &mut heights,
        |index| {
            let row = &rows[index];
            let preview_extra = body
                .extras
                .preview
                .filter(|_| row.editable)
                .and_then(|preview| preview.row(row.id))
                .map_or(0.0, |preview| {
                    preview.estimated_extra_height(
                        &shown_preview_cols,
                        file_preview_hidden,
                        true,
                        under_overlay,
                        true,
                    )
                });
            estimated_row_height(row, body.cols.silence_subrow) + preview_extra
        },
        follow,
        still,
        |row_ui, visible, index| {
            if !begun {
                state
                    .grid
                    .begin_frame(ids[visible.clone()].iter().copied(), nav.len());
                begun = true;
            }
            let row = &rows[index];
            let resolved = body.session.resolve_track(row, body.settings);
            let preview_row = body.extras.preview.and_then(|preview| preview.row(row.id));
            let notes = row_notes(body.session, row, preview_row, body.extras.name_problems);
            track_sheet_row(
                row_ui,
                index,
                row,
                &resolved,
                body,
                RowExtras {
                    preview_row,
                    notes: &notes,
                },
                state,
                textures,
                artwork_previews,
                actions,
            );
        },
    );
    state.row_heights = heights;
}

/// Moves the cell cursor, toggles or extends the selection, or starts editing (§6.3).
fn apply_sheet_keys(
    body: &SheetBody<'_>,
    state: &mut ConvertTableState,
    (row_id, col): (EntryId, usize),
    keys: &[GridKey],
    actions: &mut Vec<Action>,
) {
    let rows = body.rows;
    let nav = body.cols.nav();
    let Some(row_index) = rows.iter().position(|row| row.id == row_id) else {
        return;
    };
    let mut at = (row_index, col);
    let mut selected_any = !body.session.selection.is_empty();
    for key in keys {
        match *key {
            GridKey::Move(step) => {
                at = grid::step(at, step, rows.len(), nav.len());
                // Skip disabled Play cell on horizontal arrow steps so focus never stalls while Running.
                if let grid::Step::Cols(dir) = step {
                    let row = &rows[at.0];
                    let play_disabled = matches!(body.run, Run::Running | Run::Stopping)
                        || row.is_selection_error()
                        || row.primary.source.path.is_none();
                    if nav.get(at.1) == Some(&SheetCol::Play) && play_disabled {
                        at = grid::step(at, grid::Step::Cols(dir.signum()), rows.len(), nav.len());
                    }
                }
                state.grid.move_to((rows[at.0].id, at.1));
            }
            GridKey::Extend(by) => {
                if !selected_any {
                    actions.push(Action::Session(Command::SelectOnly(rows[at.0].id)));
                    selected_any = true;
                }
                at = grid::step(at, grid::Step::Rows(by), rows.len(), nav.len());
                actions.push(Action::Session(Command::SelectRange(rows[at.0].id)));
                state.grid.move_to((rows[at.0].id, at.1));
            }
            GridKey::Toggle => {
                actions.push(Action::Session(Command::ToggleSelect(rows[at.0].id)));
                selected_any = true;
            }
            GridKey::Edit => {
                let row = &rows[at.0];
                let editable = !body.cols.convert_focus
                    && !body.run.locked()
                    && row.editable
                    && !body.ogg_tags_disabled;
                if let Some(column) = nav[at.1].inline_column().filter(|_| editable) {
                    actions.push(Action::Session(Command::SelectOnly(row.id)));
                    let resolved = body.session.resolve_track(row, body.settings);
                    state.start_inline_edit(row.id, column, &resolved);
                    // Focus comes back to the cell once the edit ends.
                    state.grid.move_to((row.id, at.1));
                }
            }
        }
    }
}

/// A row's name for assistive tech: number, title, artist, length and each output's
/// state, e.g. "01、Opening、Nayu、3 分 42 秒、WAV 完了、MP3 処理中" (§6.4).
fn row_summary(
    index: usize,
    row: &TrackRow<'_>,
    resolved: &ResolvedTrackMetadata<'_>,
    silence: Option<TrackSilenceResult>,
    selected: bool,
) -> String {
    let number = resolved.track_number.value.unwrap_or((index + 1) as u32);
    let title = resolved
        .title
        .value
        .as_deref()
        .unwrap_or(&row.primary.source.name);
    let mut parts = vec![format!("{number:02}"), title.to_owned()];
    if let Some(artist) = resolved.artist.value.as_deref() {
        parts.push(artist.to_owned());
    }
    if let Some(res) = silence {
        let (dur_text, _) =
            format_duration_change(res.original_duration_ms, res.resulting_duration_ms);
        parts.push(format!("長さ {dur_text}"));
        match res.outcome {
            SilenceOutcome::Normalized { head, tail, .. } => {
                let (h, _) = format_silence_edge(head);
                let (t, _) = format_silence_edge(tail);
                parts.push(format!("冒頭無音 {h}"));
                parts.push(format!("末尾無音 {t}"));
            }
            SilenceOutcome::Skipped => {
                parts.push("無音正規化オフ".to_owned());
            }
        }
    } else if let Some(ms) = row.display_duration_ms() {
        parts.push(spoken_duration(ms));
    }
    for slot in &row.formats {
        parts.push(format!(
            "{} {}",
            slot.format.extension().to_uppercase(),
            slot_state_word(&slot.state)
        ));
    }
    if selected {
        parts.push("選択済み".to_owned());
    }
    parts.join("、")
}

/// "3 分 42 秒": the length as it is read aloud, rounded like the `m:ss` column.
fn spoken_duration(ms: u64) -> String {
    let total = (ms + 500) / 1000;
    match (total / 60, total % 60) {
        (0, secs) => format!("{secs} 秒"),
        (minutes, secs) => format!("{minutes} 分 {secs} 秒"),
    }
}

/// The word for one output's state (§6.1).
const fn slot_state_word(state: &SlotState<'_>) -> &'static str {
    match state {
        SlotState::Queued => "待機中",
        SlotState::Processing => "処理中",
        SlotState::Done(_) => "完了",
        SlotState::Failed(_) => "失敗",
    }
}

/// What one row shows besides its tags.
struct RowExtras<'a> {
    preview_row: Option<&'a PreviewRow>,
    notes: &'a [String],
}

/// Minimum sheet width that shows the main tools as separate buttons.
const TOOLBAR_FULL_WIDTH: f32 = 680.0;

/// Notes under one track: why the open tool cannot use it, why its output name
/// cannot be made, and which rules did not apply (§4.6, U9: readable without hovering).
fn row_notes(
    session: &Session,
    row: &TrackRow<'_>,
    preview_row: Option<&PreviewRow>,
    name_problems: &HashMap<EntryId, OutputNameError>,
) -> Vec<String> {
    if !row.editable {
        return Vec::new();
    }
    let mut notes: Vec<String> = preview_row
        .and_then(|preview| preview.reason.clone())
        .into_iter()
        .collect();
    if let Some(problem) = name_problems.get(&row.id) {
        notes.push(format!(
            "{}。書式かタグを直してください。",
            problem.message()
        ));
    }
    notes.extend(session.rule_skip_messages(row.id));
    notes
}

pub(super) fn default_destination_tooltip(session: &Session) -> String {
    let mut common: Option<&std::path::Path> = None;
    for file in &session.files {
        let Some(parent) = file
            .source
            .path
            .as_deref()
            .and_then(std::path::Path::parent)
        else {
            continue;
        };
        match common {
            None => common = Some(parent),
            Some(prev)
                if crate::pipeline::plan::windows_path_key(prev)
                    == crate::pipeline::plan::windows_path_key(parent) => {}
            Some(_) => return "入力ファイルそれぞれのフォルダーに出力します".to_owned(),
        }
    }
    match common {
        Some(dir) => format!("現在の出力先: {}（入力と同じフォルダー）", dir.display()),
        None => "入力ファイルと同じフォルダーに出力します".to_owned(),
    }
}

/// Formats a completed track's before/after duration for table cells (v2 §2.7 #2).
/// Returns `(display_text, changed)` where `changed` indicates the rounded second display changed.
pub(super) fn format_duration_change(original_ms: u64, resulting_ms: u64) -> (String, bool) {
    let before = format_duration_short_ms(original_ms);
    let after = format_duration_short_ms(resulting_ms);
    if before == after {
        (format!("{after}（変化なし）"), false)
    } else {
        (format!("{before} → {after}"), true)
    }
}

/// Formats one edge (head or tail) of a normalized track's silence change (v2 §2.7 #2).
/// Returns `(display_text, changed)` where `changed == false` uses calmer secondary tone.
pub(super) fn format_silence_edge(edge: SilenceEdgeResult) -> (String, bool) {
    match edge.kind() {
        SilenceChangeKind::Unchanged => (format!("{} ms（変更なし）", edge.target_ms), false),
        SilenceChangeKind::Trimmed | SilenceChangeKind::Padded => {
            let after = format!("{} ms", edge.target_ms);
            (format!("{} → {}", edge.detected_ms, after), true)
        }
    }
}

/// Formats one silence edge with directional delta (短縮 / 補完 / 変更なし) for tooltips & detail drawer.
pub(super) fn format_silence_edge_detail(edge: SilenceEdgeResult) -> String {
    match edge.kind() {
        SilenceChangeKind::Trimmed => {
            let delta = edge.detected_ms - u64::from(edge.target_ms);
            let after = format!("{} ms（{delta} ms 短縮）", edge.target_ms);
            format!("{} → {}", edge.detected_ms, after)
        }
        SilenceChangeKind::Padded => {
            let delta = u64::from(edge.target_ms) - edge.detected_ms;
            let after = format!("{} ms（{delta} ms 補完）", edge.target_ms);
            format!("{} → {}", edge.detected_ms, after)
        }
        SilenceChangeKind::Unchanged => format!("{} ms（変更なし）", edge.target_ms),
    }
}

/// Aggregated completion telemetry rendered in the summary band above the track table (v2 §2.7 #1).
struct CompletionFeedbackStats {
    completed_tracks: usize,
    failed_tracks: usize,
    done_tracks: usize,
    normalized_tracks: usize,
    skipped_norm_tracks: usize,
    fade_applied_tracks: usize,
    uniform_target: Option<(u32, u32)>,
    has_requeueable: bool,
}

impl CompletionFeedbackStats {
    fn collect(rows: &[TrackRow<'_>], last_run: Option<&Settings>) -> Self {
        let mut completed_tracks = 0usize;
        let mut failed_tracks = 0usize;
        let mut done_tracks = 0usize;
        let mut normalized_tracks = 0usize;
        let mut skipped_norm_tracks = 0usize;
        let mut fade_applied_tracks = 0usize;
        let mut target_seen: Option<(u32, u32)> = None;
        let mut target_mixed = false;
        let mut has_requeueable = false;

        for row in rows {
            if row.can_requeue() {
                has_requeueable = true;
            }
            if row.is_selection_error() || row.editable {
                continue;
            }
            if row.is_completed {
                completed_tracks += 1;
            }
            if !row.failures.is_empty() {
                failed_tracks += 1;
            }
            if let Some(res) = row.silence_result(last_run) {
                done_tracks += 1;
                match res.outcome {
                    SilenceOutcome::Normalized {
                        head,
                        tail,
                        fade_out_applied,
                    } => {
                        normalized_tracks += 1;
                        if fade_out_applied {
                            fade_applied_tracks += 1;
                        }
                        let pair = (head.target_ms, tail.target_ms);
                        match target_seen {
                            None => target_seen = Some(pair),
                            Some(prev) if prev != pair => target_mixed = true,
                            Some(_) => {}
                        }
                    }
                    SilenceOutcome::Skipped => {
                        skipped_norm_tracks += 1;
                    }
                }
            }
        }

        Self {
            completed_tracks,
            failed_tracks,
            done_tracks,
            normalized_tracks,
            skipped_norm_tracks,
            fade_applied_tracks,
            uniform_target: (!target_mixed).then_some(target_seen).flatten(),
            has_requeueable,
        }
    }
}

/// Renders the flat completion or mid-run stop summary band directly above the table
/// (v2 §2.1 (3), §2.7 #1, AC11).
fn show_completion_summary_band(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    summary: &RunSummary,
    locked: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let stats = CompletionFeedbackStats::collect(rows, session.last_run_settings.as_ref());
    let stopped = summary.stopped;
    let all_ok = !stopped && summary.failed == 0 && summary.succeeded > 0;
    let all_failed = !stopped && summary.succeeded == 0 && summary.failed > 0;
    let accent = if all_ok {
        p.success
    } else if all_failed {
        p.danger
    } else {
        p.warning
    };

    let avail_outer = ui.available_width();
    let short_vp = ui.ctx().content_rect().height() <= 440.0;
    let compact = short_vp || avail_outer < 540.0;

    let pending_tracks = rows.iter().filter(|r| r.queued_format_count() > 0).count();
    let pending_files: usize = rows.iter().map(TrackRow::queued_format_count).sum();

    let headline = if stopped {
        if summary.succeeded > 0 && summary.failed > 0 {
            if compact {
                format!("変換を停止しました（残り {pending_files} 件）")
            } else {
                format!(
                    "変換を停止しました（完了 {}、失敗 {}、残り {pending_files} ファイル）",
                    summary.succeeded, summary.failed
                )
            }
        } else if summary.succeeded > 0 {
            if compact {
                format!(
                    "変換を停止しました（完了 {}、残り {pending_files} 件）",
                    summary.succeeded
                )
            } else {
                format!(
                    "変換を停止しました（完了 {} ファイル、残り {pending_files} ファイル）",
                    summary.succeeded
                )
            }
        } else if summary.failed > 0 {
            format!(
                "変換を停止しました（失敗 {}、残り {pending_files} ファイル）",
                summary.failed
            )
        } else {
            format!("変換を停止しました（残り {pending_files} ファイル）")
        }
    } else if all_ok {
        let track_count = stats.completed_tracks.max(stats.done_tracks);
        format!(
            "{track_count} 曲の変換が完了しました（全 {} ファイル）",
            summary.succeeded
        )
    } else if all_failed {
        let failed_n = stats.failed_tracks.max(1);
        format!("{failed_n} 曲の変換に失敗しました（{} 件）", summary.failed)
    } else if stats.completed_tracks > 0 {
        if compact {
            format!(
                "成功 {} 曲、失敗 {} 曲",
                stats.completed_tracks, stats.failed_tracks
            )
        } else {
            format!(
                "成功 {} 曲、失敗 {} 曲（出力 {} ファイル、失敗 {} 件）",
                stats.completed_tracks, stats.failed_tracks, summary.succeeded, summary.failed
            )
        }
    } else {
        format!(
            "一部失敗：{} ファイル成功、{} 件失敗",
            summary.succeeded, summary.failed
        )
    };

    let silence_detail = if stats.done_tracks > 0 {
        if stats.normalized_tracks > 0 && stats.skipped_norm_tracks == 0 {
            if compact && stats.fade_applied_tracks > 0 {
                let target_part = match stats.uniform_target {
                    Some((h, t)) => {
                        format!("（{h}/{t} ms・フェード {} 曲）", stats.fade_applied_tracks)
                    }
                    None => format!("（フェード {} 曲）", stats.fade_applied_tracks),
                };
                Some(format!(
                    "無音を整えた曲：{} / {} 曲{target_part}",
                    stats.normalized_tracks, stats.done_tracks
                ))
            } else {
                let target_part = match stats.uniform_target {
                    Some((h, t)) if compact => format!("（冒頭 {h} ms ／ 末尾 {t} ms）"),
                    Some((h, t)) => format!("（冒頭 {h} ms ／ 末尾 {t} ms に統一）"),
                    None => "（曲ごとの目標値に統一）".to_owned(),
                };
                let mut s = format!(
                    "無音を整えた曲：{} / {} 曲{target_part}",
                    stats.normalized_tracks, stats.done_tracks
                );
                if stats.fade_applied_tracks > 0 {
                    s.push_str(&format!(
                        " ／ 自動フェードアウト適用：{} 曲",
                        stats.fade_applied_tracks
                    ));
                }
                Some(s)
            }
        } else if stats.normalized_tracks == 0 {
            Some("無音はそのまま（形式変換のみ）".to_owned())
        } else {
            let mut s = format!(
                "無音を整えた曲：{} / {} 曲（一部は無音そのまま）",
                stats.normalized_tracks, stats.done_tracks
            );
            if stats.fade_applied_tracks > 0 {
                s.push_str(&format!(
                    " ／ 自動フェードアウト適用：{} 曲",
                    stats.fade_applied_tracks
                ));
            }
            Some(s)
        }
    } else {
        None
    };

    let detail_line = if stopped {
        if summary.succeeded > 0 {
            if compact {
                format!(
                    "残り {pending_tracks} 曲（{pending_files} 件）は「変換を開始」で再開できます。"
                )
            } else {
                format!(
                    "未処理の {pending_tracks} 曲（計 {pending_files} ファイル）は「変換を開始」で続きから変換できます。"
                )
            }
        } else {
            format!(
                "未処理の {pending_tracks} 曲（計 {pending_files} ファイル）は「変換を開始」で再開できます。"
            )
        }
    } else if all_ok {
        silence_detail.unwrap_or_else(|| "無音はそのまま（形式変換のみ）".to_owned())
    } else if all_failed {
        if session.can_retry() {
            "各行の理由を確認し、「失敗した曲だけ再変換」でやり直せます。".to_owned()
        } else {
            "各行の理由を確認し、入力ファイルを見直して追加し直してください。".to_owned()
        }
    } else {
        let retry_hint = if session.can_retry() {
            "「失敗した曲だけ再変換」で再試行可"
        } else {
            "各行の失敗理由を確認してください"
        };
        match silence_detail {
            Some(sil) if !compact => format!("{sil} ／ {retry_hint}"),
            Some(sil) => sil,
            None => format!("失敗した曲は{retry_hint}。"),
        }
    };

    let v_margin = if compact {
        theme::SPACE_1 as i8
    } else {
        theme::SPACE_2 as i8
    };
    let show_requeue = !locked && !stopped && !all_failed && stats.has_requeueable;
    let requeue_text = if avail_outer >= 740.0 {
        "同じ曲をもう一度変換対象にする"
    } else {
        "もう一度変換"
    };

    let band_rect = Frame::new()
        .fill(p.bg_raised)
        .inner_margin(Margin::symmetric(theme::SPACE_3 as i8, v_margin))
        .show(ui, |ui| {
            let inner_w = ui.available_width();
            ui.set_width(inner_w);
            let btn_w = if show_requeue {
                button_width(ui, requeue_text, Tone::Neutral)
            } else {
                0.0
            };
            let left_w = if show_requeue {
                (inner_w - btn_w - theme::SPACE_3).max(120.0)
            } else {
                inner_w
            };
            let headline_font = if compact || inner_w < 680.0 {
                theme::font_emphasis()
            } else {
                theme::font_heading()
            };
            let headline_color = if all_failed { p.danger } else { p.text_primary };

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_3;
                ui.allocate_ui_with_layout(vec2(left_w, 0.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = theme::SPACE_1;
                    ui.scope_builder(UiBuilder::new().accessibility_role(Role::Status), |ui| {
                        ui.spacing_mut().interact_size.y = if compact { 16.0 } else { 20.0 };
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                            let icon_h = if compact { 16.0 } else { 20.0 };
                            let (icon_r, icon_resp) =
                                ui.allocate_exact_size(vec2(16.0, icon_h), Sense::hover());
                            if all_ok {
                                paint_check(ui, icon_r.center(), 6.5, p.success);
                                icon_resp
                                    .widget_info(|| WidgetInfo::labeled(Role::Image, true, "完了"));
                            } else if all_failed {
                                paint_cross(ui, icon_r.center(), 5.5, p.danger);
                                icon_resp
                                    .widget_info(|| WidgetInfo::labeled(Role::Image, true, "失敗"));
                            } else {
                                paint_warning(ui, icon_r.center(), 6.0, p.warning);
                                let lbl = if stopped { "停止" } else { "注意" };
                                icon_resp
                                    .widget_info(|| WidgetInfo::labeled(Role::Image, true, lbl));
                            }
                            let text_w = (left_w - 20.0).max(40.0);
                            let mut job = LayoutJob::simple(
                                headline.clone(),
                                headline_font.clone(),
                                headline_color,
                                text_w,
                            );
                            job.wrap.max_rows = 1;
                            job.wrap.overflow_character = Some('…');
                            let galley = ui.painter().layout_job(job);
                            let elided = galley.elided;
                            let lbl =
                                ui.add(egui::Label::new(galley).show_tooltip_when_elided(false));
                            if elided {
                                theme::hover_text(lbl, &headline);
                            }
                        });

                        ui.spacing_mut().interact_size.y = 16.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.add_space(20.0);
                            let text_w = (left_w - 20.0).max(40.0);
                            let mut job = LayoutJob::simple(
                                detail_line.clone(),
                                theme::font_small(),
                                p.text_secondary,
                                text_w,
                            );
                            job.wrap.max_rows = if compact { 1 } else { 2 };
                            job.wrap.overflow_character = Some('…');
                            let galley = ui.painter().layout_job(job);
                            let elided = galley.elided;
                            let lbl =
                                ui.add(egui::Label::new(galley).show_tooltip_when_elided(false));
                            if elided {
                                theme::hover_text(lbl, &detail_line);
                            }
                        });
                    });
                });

                if show_requeue {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = button(ui, requeue_text, Tone::Neutral, true);
                        ui.ctx().accesskit_node_builder(resp.id, |node| {
                            node.set_label("同じ曲をもう一度変換対象にする");
                        });
                        let tip = "完了した曲を変換待ちに戻し、別の設定で変換し直せます";
                        describe(&resp, tip);
                        if theme::hover_text(resp, tip).clicked() {
                            actions.push(Action::Session(Command::RequeueAllCompleted));
                        }
                    });
                }
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, band_rect.x_range(), band_rect.bottom(), accent);
}

/// Neutral toolbar button opening TagAdjust mode (`タグも整える ▸`), showing a subtle
/// `edited` dot inside when narrow and edits exist (v2 §2.1, §2.6, A7, B3).
fn tag_adjust_trigger_button(
    ui: &mut Ui,
    show_dot: bool,
    has_edits: bool,
    enabled: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let label = "タグも整える";
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), theme::font_body(), Color32::PLACEHOLDER);
    let dot_extra = if show_dot { 10.0 } else { 0.0 };
    let chevron_extra = 10.0;
    let width = theme::round_up_grid(galley.size().x + theme::SPACE_6 + dot_extra + chevron_extra)
        .max(theme::CONTROL_HEIGHT);
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
        let tip = if !ui.is_enabled() {
            "変換処理中はタグ調整を開けません"
        } else if has_edits {
            "変換時に出力する曲名やジャケットを編集します（編集あり）"
        } else {
            "変換時に出力する曲名やジャケットを整える画面を開きます"
        };
        describe(&response, tip);

        let (fill, border, text_color) = if !ui.is_enabled() {
            (p.bg_surface, p.line_hair, p.text_disabled)
        } else if response.hovered() {
            (p.bg_raised, p.signal, p.text_primary)
        } else {
            (p.bg_raised, p.line_control, p.text_primary)
        };
        ui.painter().rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            Stroke::new(theme::hair(ui.ctx()), border),
            egui::StrokeKind::Inside,
        );
        let content_w = dot_extra + galley.size().x + chevron_extra;
        let start_x = rect.center().x - content_w * 0.5;
        let text_x = if show_dot {
            let dot_x = start_x + 3.0;
            let dot_color = if ui.is_enabled() {
                p.edited
            } else {
                p.text_disabled
            };
            ui.painter().circle_filled(
                pos2(dot_x, rect.center().y),
                theme::CHANGE_DOT_RADIUS,
                dot_color,
            );
            start_x + dot_extra
        } else {
            start_x
        };
        ui.painter().galley(
            pos2(text_x, rect.center().y - galley.size().y * 0.5),
            galley,
            text_color,
        );
        // Line-only right-pointing chevron (`›`) for disclosure/sub-mode cue (v3 §5.2:
        // strictly distinct from the filled play triangle `▶`).
        let chev_cx = start_x + content_w - 3.5;
        let chev_cy = rect.center().y;
        let chev_color = if !ui.is_enabled() {
            p.text_disabled
        } else if response.hovered() {
            p.text_primary
        } else {
            p.text_secondary
        };
        paint_chevron(ui, pos2(chev_cx, chev_cy), false, chev_color);
        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, tip)
    })
    .inner
}

/// Warning band shown in TagAdjust when OGG-only output has tags disabled (v2 §2.6 #1).
fn show_ogg_tag_notice(ui: &mut Ui, settings: &mut Settings, locked: bool) {
    let p = theme::palette(ui.ctx());
    let bar_rect = Frame::new()
        .fill(p.bg_raised)
        .inner_margin(Margin::symmetric(
            theme::SPACE_3 as i8,
            theme::SPACE_1 as i8,
        ))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                let (icon_r, icon_resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                paint_warning(ui, icon_r.center(), 6.0, p.warning);
                icon_resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, "注意"));
                ui.label(theme::text_body(
                    "OGG にはタグを書き込まない設定（既定）のため、ここでの編集は出力に反映されません。",
                    p.text_primary,
                ));
                let switch_btn = button(ui, "タグを書き込む設定へ切替", Tone::Neutral, !locked);
                let tip = if locked {
                    "変換処理中は OGG のタグ設定を変更できません"
                } else {
                    "OGG 出力にもテキストタグを書き込む設定に切り替えます"
                };
                describe(&switch_btn, tip);
                if switch_btn.clicked() {
                    settings.metadata_options.ogg_metadata_mode = OggMetadataMode::TextOnly;
                }
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, bar_rect.x_range(), bar_rect.bottom(), p.line_hair);
}

fn show_rule_chips(ui: &mut Ui, session: &Session, locked: bool, actions: &mut Vec<Action>) {
    let p = theme::palette(ui.ctx());
    let strip_rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin::symmetric(
            theme::SPACE_3 as i8,
            theme::SPACE_1 as i8,
        ))
        .show(ui, |ui| {
            let row_width = ui.available_width();
            ui.set_width(row_width);
            ui.spacing_mut().item_spacing = vec2(theme::SPACE_2, theme::SPACE_1);
            ui.horizontal_wrapped(|ui| {
                for (index, rule) in session.rules().iter().enumerate() {
                    let name = rule_label_ja(rule);
                    if rule_chip(
                        ui,
                        row_width,
                        &format!("ルール: {name}"),
                        &format!("ルール「{name}」を外す"),
                        !locked,
                    ) {
                        actions.push(Action::Session(Command::RemoveRule(index)));
                    }
                }
                if let Some(template) = session.output_name_template() {
                    if rule_chip(
                        ui,
                        row_width,
                        &format!("出力名: {template}"),
                        "出力ファイル名の書式を外す",
                        !locked,
                    ) {
                        actions.push(Action::Session(Command::SetOutputNameTemplate(None)));
                    }
                }
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, strip_rect.x_range(), strip_rect.bottom(), p.line_hair);
}

/// One chip: its text and a 32 × 32 remove button, outlined without a frame stroke
/// so the chip stays on the 4 px grid. Returns whether × was pressed.
fn rule_chip(ui: &mut Ui, row_width: f32, text: &str, remove_name: &str, enabled: bool) -> bool {
    let p = theme::palette(ui.ctx());
    let text = theme::text_small(text, p.text_primary);
    let overhead = theme::SPACE_2 + theme::CONTROL_HEIGHT;
    let width = theme::round_up_grid(theme::text_width(ui, text.clone()) + overhead)
        .min(theme::round_down_grid(row_width));
    let inner = ui.allocate_ui_with_layout(
        vec2(width, theme::CONTROL_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(theme::SPACE_2);
            let label_w = width - overhead;
            ui.allocate_ui_with_layout(vec2(label_w, theme::CONTROL_HEIGHT), *ui.layout(), |ui| {
                ui.set_width(label_w);
                theme::truncated_label(ui, text);
            });
            icon_button(ui, remove_name, enabled, paint_close).clicked()
        },
    );
    ui.painter().rect_stroke(
        inner.response.rect,
        theme::RADIUS_CONTROL,
        Stroke::new(theme::hair(ui.ctx()), p.line_control),
        egui::StrokeKind::Inside,
    );
    inner.inner
}

/// Splits the names' share of a row into file, title, artist and album widths, each on
/// the 4 px grid (B3), for `tags` tag columns (title, artist, album in that order); a
/// column left out is 0. Artist and album share what the two names leave, so they
/// differ by 4 px at most, and under 4 px stays at the row's end: the row never grows
/// past the table.
pub(super) fn name_column_widths(flex: f32, tags: usize) -> (f32, f32, f32, f32) {
    let flex = theme::round_down_grid(flex);
    match tags {
        0 => (flex, 0.0, 0.0, 0.0),
        1 => {
            let name = theme::round_down_grid(flex / 2.0);
            (name, flex - name, 0.0, 0.0)
        }
        2 => {
            let name = theme::round_down_grid(flex * 0.36);
            (name, name, flex - 2.0 * name, 0.0)
        }
        _ => {
            let name = theme::round_down_grid(flex * 0.28);
            let rest = flex - 2.0 * name;
            let artist = theme::round_down_grid(rest / 2.0);
            (name, name, artist, rest - artist)
        }
    }
}

#[derive(Clone, Copy)]
struct SheetColumns {
    convert_focus: bool,
    /// Post-run view with at least one completed track (`出力` -> `結果`, silence feedback shown).
    completion_view: bool,
    /// Dedicated `冒頭無音` and `末尾無音` columns active on wide viewports (v2 §2.7 #2).
    silence_cols: bool,
    /// Aligned silence sub-row rendered directly below the filename on narrow viewports (v2 §2.7 #2).
    silence_subrow: bool,
    /// Duration column has enough width to display `before → after` / `m:ss（変化なし）` directly.
    dur_before_after: bool,
    show_num: bool,
    show_play: bool,
    cb_w: f32,
    num_w: f32,
    play_w: f32,
    art_w: f32,
    file_w: f32,
    title_w: f32,
    artist_w: f32,
    album_w: f32,
    /// How many of title, artist and album have a column, in that order.
    tags: usize,
    dur_w: f32,
    head_w: f32,
    tail_w: f32,
    out_w: f32,
    stamp_w: f32,
    menu_w: f32,
}

impl SheetColumns {
    /// Widths of the shared left-to-right columns used to tell which previewed
    /// fields stay exposed left of a narrow tool drawer.
    const fn column_spans(self) -> SheetColumnSpans {
        SheetColumnSpans {
            cb_w: self.cb_w,
            num_w: self.num_w,
            play_w: self.play_w,
            art_w: self.art_w,
            file_w: self.file_w,
            title_w: if self.tags >= 1 { self.title_w } else { 0.0 },
            artist_w: if self.tags >= 2 { self.artist_w } else { 0.0 },
            album_w: if self.tags >= 3 { self.album_w } else { 0.0 },
        }
    }

    /// The columns the cell cursor moves through, left to right (§6.3).
    const fn nav(self) -> &'static [SheetCol] {
        use SheetCol::{
            Album, Artist, Artwork, Duration, FileName, HeadSilence, Menu, Number, Output, Play,
            TailSilence, Title,
        };
        if self.convert_focus {
            if self.silence_cols {
                return &[
                    Number,
                    Play,
                    FileName,
                    Duration,
                    HeadSilence,
                    TailSilence,
                    Output,
                    Menu,
                ];
            }
            if self.show_num {
                return &[Number, Play, FileName, Duration, Output, Menu];
            }
            return &[Play, FileName, Duration, Output, Menu];
        }
        if self.show_play {
            match self.tags {
                0 => &[Number, Play, Artwork, FileName, Duration, Output, Menu],
                1 => &[
                    Number, Play, Artwork, FileName, Title, Duration, Output, Menu,
                ],
                2 => &[
                    Number, Play, Artwork, FileName, Title, Artist, Duration, Output, Menu,
                ],
                _ => &[
                    Number, Play, Artwork, FileName, Title, Artist, Album, Duration, Output, Menu,
                ],
            }
        } else {
            match self.tags {
                0 => &[Number, Artwork, FileName, Duration, Output, Menu],
                1 => &[Number, Artwork, FileName, Title, Duration, Output, Menu],
                2 => &[
                    Number, Artwork, FileName, Title, Artist, Duration, Output, Menu,
                ],
                _ => &[
                    Number, Artwork, FileName, Title, Artist, Album, Duration, Output, Menu,
                ],
            }
        }
    }

    fn index(self, col: SheetCol) -> usize {
        self.nav().iter().position(|c| *c == col).unwrap_or(0)
    }
}

/// A column the cell cursor can stand on. The selection box is left out: Space
/// toggles the row from any cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SheetCol {
    Number,
    Play,
    Artwork,
    FileName,
    Title,
    Artist,
    Album,
    Duration,
    HeadSilence,
    TailSilence,
    Output,
    Menu,
}

impl SheetCol {
    const fn inline_column(self) -> Option<ConvertInlineColumn> {
        match self {
            Self::Number => Some(ConvertInlineColumn::TrackNumber),
            Self::Title => Some(ConvertInlineColumn::Title),
            Self::Artist => Some(ConvertInlineColumn::Artist),
            Self::Album => Some(ConvertInlineColumn::Album),
            _ => None,
        }
    }
}

/// Name of the header row; tests and assistive tech tell it from the track rows by it.
pub(super) const HEADER_ROW_LABEL: &str = "列の見出し";

/// Tells assistive tech which column a cell is in (the selection box is column 0).
pub(super) fn set_cell_column(ui: &Ui, response: &Response, column: usize) {
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_column_index(column);
    });
}

/// A table cell's 2 px focus ring, drawn inside the cell so it never covers a neighbour.
pub(super) fn cell_focus_ring(ui: &Ui, response: &Response) {
    if response.has_focus() {
        theme::focus_ring(
            ui,
            response
                .rect
                .shrink(theme::FOCUS_RING_OFFSET + theme::STROKE_FOCUS),
            theme::RADIUS_CONTROL,
        );
    }
}

/// A column header: painted text, named for assistive tech as "…列" (§6.4).
pub(super) fn header_label(
    ui: &mut Ui,
    text: &str,
    name: &str,
    column: usize,
    width: f32,
    align: Align2,
) {
    let p = theme::palette(ui.ctx());
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, theme::TABLE_HEADER_HEIGHT), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::ColumnHeader, true, name));
    set_cell_column(ui, &response, column);
    if text.is_empty() {
        return;
    }
    let pos = match align {
        Align2::RIGHT_CENTER => pos2(rect.right() - theme::SPACE_1, rect.center().y),
        Align2::CENTER_CENTER => rect.center(),
        _ => pos2(rect.left() + theme::SPACE_1, rect.center().y),
    };
    let font = theme::font_small();
    let label = super::confirm::truncate_to_width(ui, text, font.clone(), width - theme::SPACE_1);
    ui.painter().text(pos, align, label, font, p.text_secondary);
}

#[allow(clippy::too_many_arguments)]
fn track_sheet_row(
    ui: &mut Ui,
    index: usize,
    row: &TrackRow<'_>,
    resolved: &ResolvedTrackMetadata<'_>,
    body: &SheetBody<'_>,
    extras: RowExtras<'_>,
    state: &mut ConvertTableState,
    textures: &mut ArtworkTextureCache,
    artwork_previews: &ArtworkPreviewCache,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let RowExtras { preview_row, notes } = extras;
    let (run, ogg_tags_disabled, cols) = (body.run, body.ogg_tags_disabled, body.cols);
    let selected = body.session.selection.contains(row.id);
    let locked = run.locked();
    let can_inline_edit = !cols.convert_focus && !locked && row.editable && !ogg_tags_disabled;
    let open_detail_on_click = cols.convert_focus && !row.editable;
    let silence = row.silence_result(body.session.last_run_settings.as_ref());
    let proposed_text = |pick: fn(&PreviewRow) -> &Option<Option<String>>| {
        preview_row.and_then(|preview| pick(preview).as_ref())
    };

    let row_a11y = row_summary(index, row, resolved, silence, selected);
    let bg = if selected {
        p.bg_selected
    } else {
        Color32::TRANSPARENT
    };

    let row_builder = UiBuilder::new()
        .accessibility_role(Role::Row)
        .accessibility_label(row_a11y);

    ui.scope_builder(row_builder, |ui| {
        ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
            node.set_row_index(index + 1);
        });
        let row_rect = Frame::new()
            .fill(bg)
            .inner_margin(Margin::symmetric(theme::SPACE_2 as i8, 0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;

                // Main 36 px row
                ui.horizontal(|ui| {
                    ui.set_min_height(theme::TABLE_ROW_HEIGHT);
                    ui.spacing_mut().item_spacing.x = theme::SPACE_1;

                    // 1. Selection checkbox (32×32, A7). Not a Tab stop: Space on any
                    // cell toggles the row (§6.3).
                    let mut checked = selected;
                    let cb = checkbox_with_sense(ui, &mut checked, None, true, Sense::CLICK);
                    let cb_label = if selected {
                        format!("{}、選択済み", row.primary.source.name)
                    } else {
                        format!("{} を選択", row.primary.source.name)
                    };
                    ui.ctx().accesskit_node_builder(cb.id, |node| {
                        node.set_label(cb_label);
                    });
                    set_cell_column(ui, &cb, 0);
                    if cb.changed() {
                        actions.push(Action::Session(Command::ToggleSelect(row.id)));
                    }

                    // 2. Track number column (right-aligned tabular numeral; omitted on narrow multi-format ConvertFocus)
                    if cols.show_num {
                        track_number_cell(
                            ui,
                            index,
                            row,
                            resolved,
                            preview_row.and_then(|preview| preview.track),
                            (cols.num_w, cols.index(SheetCol::Number)),
                            can_inline_edit,
                            !cols.convert_focus && ogg_tags_disabled,
                            open_detail_on_click,
                            state,
                            actions,
                        );
                    }

                    // 2.5. Per-row 32×32 play trigger (design §2.2, §4.2, A7, A9, A19, A23)
                    let playback_req = convert_track_playback_request(
                        row,
                        body.settings,
                        body.session.last_run_settings.as_ref(),
                        None,
                    );
                    let play_enabled =
                        playback_req.is_some() && !matches!(run, Run::Running | Run::Stopping);
                    let play_disabled_reason = if matches!(run, Run::Running | Run::Stopping) {
                        Some("変換の実行中は試聴できません")
                    } else if playback_req.is_none() {
                        Some("この項目は試聴できません")
                    } else {
                        None
                    };
                    let play_state = RowPlayState::for_track(
                        body.playback,
                        &PlaybackTrackKey::ConvertTrack(row.id),
                    );
                    if cols.show_play {
                        let play_cell = (row.id, cols.index(SheetCol::Play));
                        let play_resp = row_play_button(
                            ui,
                            &row.primary.source.name,
                            play_state,
                            play_enabled,
                            play_disabled_reason,
                            state.grid.sense(play_cell),
                            true,
                        );
                        set_cell_column(ui, &play_resp, cols.index(SheetCol::Play) + 1);
                        state.grid.register(play_cell, &play_resp);
                        if play_resp.clicked() {
                            if let Some(req) = playback_req.clone() {
                                actions.push(Action::Playback(PlaybackCommand::PlayTrack(req)));
                            }
                        }
                    }

                    // 3. Artwork thumbnail cell (TagAdjust only; omitted in ConvertFocus per §2.1 & A22)
                    if !cols.convert_focus {
                        let art_cell = (row.id, cols.index(SheetCol::Artwork));
                        let art_resp = artwork_mini_cell(
                            ui,
                            resolved,
                            cols.art_w,
                            state.grid.sense(art_cell),
                            textures,
                            artwork_previews,
                        );
                        finish_cell(ui, state, art_cell, &art_resp);
                        handle_sheet_row_click(ui, &art_resp, row.id, false, actions);
                    }

                    // 4. Filename cell (the proposed output name while that tool is open)
                    let fname_tip = row
                        .primary
                        .source
                        .path
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default();
                    let fname_cell = (row.id, cols.index(SheetCol::FileName));
                    let fname_sense = state.grid.sense(fname_cell);
                    let fname_resp = match preview_row.and_then(|preview| preview.name.as_deref()) {
                        Some(name) => sheet_cell(
                            ui,
                            cols.file_w,
                            name,
                            &format!("{name}、ツールの結果（未適用）"),
                            CellLook::PROPOSED,
                            &fname_tip,
                            fname_sense,
                        ),
                        None => {
                            let fname = &row.primary.source.name;
                            sheet_cell(
                                ui,
                                cols.file_w,
                                fname,
                                fname,
                                CellLook::PLAIN,
                                &fname_tip,
                                fname_sense,
                            )
                        }
                    };
                    finish_cell(ui, state, fname_cell, &fname_resp);
                    handle_sheet_row_click(ui, &fname_resp, row.id, open_detail_on_click, actions);

                    // 5. Title cell (resolved output tag, inline editable), when it has a column
                    if cols.tags >= 1 {
                        editable_sheet_text_cell(
                            ui,
                            row,
                            ConvertInlineColumn::Title,
                            resolved,
                            &resolved.title,
                            proposed_text(|preview| &preview.title),
                            (cols.title_w, cols.index(SheetCol::Title)),
                            can_inline_edit,
                            ogg_tags_disabled,
                            state,
                            actions,
                        );
                    }

                    // 6. Artist cell (resolved output tag, inline editable), when it has a column
                    if cols.tags >= 2 {
                        editable_sheet_text_cell(
                            ui,
                            row,
                            ConvertInlineColumn::Artist,
                            resolved,
                            &resolved.artist,
                            proposed_text(|preview| &preview.artist),
                            (cols.artist_w, cols.index(SheetCol::Artist)),
                            can_inline_edit,
                            ogg_tags_disabled,
                            state,
                            actions,
                        );
                    }

                    // 7. Album cell (shown when width allows, inline editable)
                    if cols.tags >= 3 {
                        editable_sheet_text_cell(
                            ui,
                            row,
                            ConvertInlineColumn::Album,
                            resolved,
                            &resolved.album,
                            proposed_text(|preview| &preview.album),
                            (cols.album_w, cols.index(SheetCol::Album)),
                            can_inline_edit,
                            ogg_tags_disabled,
                            state,
                            actions,
                        );
                    }

                    // 8. Duration column (right-aligned tabular numeral; before → after on completion, §2.7 #2, B4)
                    let dur_cell = (row.id, cols.index(SheetCol::Duration));
                    let (dur_text, dur_a11y, dur_tip, dur_look) =
                        match (silence, cols.dur_before_after) {
                            (Some(res), true) => {
                                let (text, changed) = format_duration_change(
                                    res.original_duration_ms,
                                    res.resulting_duration_ms,
                                );
                                let a11y = if changed {
                                    format!(
                                        "長さ {} から {}",
                                        spoken_duration(res.original_duration_ms),
                                        spoken_duration(res.resulting_duration_ms)
                                    )
                                } else {
                                    format!(
                                        "長さ {}（変化なし）",
                                        spoken_duration(res.resulting_duration_ms)
                                    )
                                };
                                let before_exact = format!(
                                    "変換前 {}",
                                    format_duration(res.original_duration_ms as f64 / 1000.0)
                                );
                                let after_exact = format!(
                                    "変換後 {}",
                                    format_duration(res.resulting_duration_ms as f64 / 1000.0)
                                );
                                let tip = format!("{} → {}", before_exact, after_exact);
                                let look = CellLook {
                                    secondary: !changed,
                                    numeric: true,
                                    small_numeric: true,
                                    ..CellLook::PLAIN
                                };
                                (text, a11y, tip, look)
                            }
                            _ => {
                                let text = row
                                    .display_duration_ms()
                                    .map(format_duration_short_ms)
                                    .unwrap_or_else(|| "―".to_owned());
                                let a11y = row
                                    .display_duration_ms()
                                    .map_or_else(|| "長さ不明".to_owned(), spoken_duration);
                                let look = CellLook {
                                    muted: row.display_duration_ms().is_none(),
                                    numeric: true,
                                    ..CellLook::PLAIN
                                };
                                (text, a11y, String::new(), look)
                            }
                        };
                    let dur_resp = sheet_cell(
                        ui,
                        cols.dur_w,
                        &dur_text,
                        &dur_a11y,
                        dur_look,
                        &dur_tip,
                        state.grid.sense(dur_cell),
                    );
                    finish_cell(ui, state, dur_cell, &dur_resp);
                    handle_sheet_row_click(ui, &dur_resp, row.id, open_detail_on_click, actions);

                    // 8.5. Dedicated Head / Tail silence feedback columns on wide viewports (v2 §2.7 #2, AC11)
                    if cols.silence_cols {
                        silence_edge_column_cell(
                            ui,
                            row,
                            silence,
                            true,
                            cols.head_w,
                            (row.id, cols.index(SheetCol::HeadSilence)),
                            open_detail_on_click,
                            state,
                            actions,
                        );
                        silence_edge_column_cell(
                            ui,
                            row,
                            silence,
                            false,
                            cols.tail_w,
                            (row.id, cols.index(SheetCol::TailSilence)),
                            open_detail_on_click,
                            state,
                            actions,
                        );
                    }

                    // 9. Borderless output format status (AC6 shape separation from 2×2 format cards)
                    let out_cell = (row.id, cols.index(SheetCol::Output));
                    let (out_rect, out_resp) = ui.allocate_exact_size(
                        vec2(cols.out_w, theme::TABLE_ROW_HEIGHT),
                        state.grid.sense(out_cell),
                    );
                    let out_name = if row.formats.is_empty() && !row.failures.is_empty() {
                        "出力: 失敗".to_owned()
                    } else {
                        let states: Vec<String> = row
                            .formats
                            .iter()
                            .map(|slot| {
                                format!(
                                    "{} {}",
                                    slot.format.extension().to_uppercase(),
                                    slot_state_word(&slot.state)
                                )
                            })
                            .collect();
                        format!("出力: {}", states.join("、"))
                    };
                    out_resp.widget_info(|| WidgetInfo::labeled(Role::Cell, true, &out_name));
                    let mut stamps = ui.new_child(
                        UiBuilder::new()
                            .max_rect(out_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    stamps.spacing_mut().item_spacing.x = theme::SPACE_1;
                    if row.formats.is_empty() && !row.failures.is_empty() {
                        let (r, resp) =
                            stamps.allocate_exact_size(vec2(cols.stamp_w, 24.0), Sense::hover());
                        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, "失敗"));
                        let c = pos2(r.left() + 8.0, r.center().y);
                        let rad = 2.6;
                        stamps.painter().line_segment(
                            [c + vec2(-rad, -rad), c + vec2(rad, rad)],
                            Stroke::new(theme::STROKE_ICON, p.danger),
                        );
                        stamps.painter().line_segment(
                            [c + vec2(rad, -rad), c + vec2(-rad, rad)],
                            Stroke::new(theme::STROKE_ICON, p.danger),
                        );
                        stamps.painter().text(
                            pos2(r.left() + 16.0, r.center().y + 0.5),
                            Align2::LEFT_CENTER,
                            "失敗",
                            theme::font_small(),
                            p.danger,
                        );
                    } else {
                        for slot in &row.formats {
                            convert_format_status(&mut stamps, slot, cols.stamp_w);
                        }
                    }
                    finish_cell(ui, state, out_cell, &out_resp);
                    handle_sheet_row_click(ui, &out_resp, row.id, open_detail_on_click, actions);

                    // 10. Row operations menu `⋯` (32×32, A7; no dead edit entry on completed rows A15)
                    let menu_label = format!("{} の操作メニュー", row.primary.source.name);
                    let menu_cell = (row.id, cols.index(SheetCol::Menu));
                    let menu_resp = icon_button_with_sense(
                        ui,
                        &menu_label,
                        true,
                        state.grid.sense(menu_cell),
                        paint_menu_dots,
                    );
                    set_cell_column(ui, &menu_resp, cols.index(SheetCol::Menu) + 1);
                    state.grid.register(menu_cell, &menu_resp);
                    egui::Popup::menu(&menu_resp).show(|ui| {
                        ui.set_min_width(216.0);
                        if play_enabled {
                            if let Some(req) = &playback_req {
                                match play_state {
                                    RowPlayState::Playing => {
                                        if menu_item_button(ui, "一時停止", true).clicked() {
                                            actions.push(Action::Playback(PlaybackCommand::Pause));
                                        }
                                        if menu_item_button(ui, "試聴を停止", true).clicked() {
                                            actions.push(Action::Playback(PlaybackCommand::Stop));
                                        }
                                    }
                                    RowPlayState::Paused => {
                                        if menu_item_button(ui, "再生を再開", true).clicked() {
                                            actions.push(Action::Playback(PlaybackCommand::Resume));
                                        }
                                        if menu_item_button(ui, "試聴を停止", true).clicked() {
                                            actions.push(Action::Playback(PlaybackCommand::Stop));
                                        }
                                    }
                                    RowPlayState::Idle | RowPlayState::Loading => {
                                        if menu_item_button(ui, "試聴する", true).clicked() {
                                            actions.push(Action::Playback(
                                                PlaybackCommand::PlayTrack(req.clone()),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(first_out) = &row.first_output_path {
                            if menu_item_button(ui, "出力先フォルダーを開く", true).clicked()
                            {
                                actions.push(Action::Reveal(first_out.clone()));
                            }
                        }
                        if !row.done_output_paths.is_empty()
                            && menu_item_button(ui, "出力ファイルのタグを編集", true).clicked()
                        {
                            actions
                                .push(Action::SendPathsToMetadata(row.done_output_paths.clone()));
                        }
                        if let Some(src) = &row.primary.source.path {
                            if !matches!(run, Run::Running | Run::Stopping)
                                && menu_item_button(ui, "元のファイルのタグを直接編集…", true)
                                    .clicked()
                            {
                                actions.push(Action::SendPathsToMetadata(vec![src.clone()]));
                            }
                        }
                        if !locked
                            && row.can_requeue()
                            && menu_item_button(ui, "変換待ちに戻す", true).clicked()
                        {
                            actions.push(Action::Session(Command::RequeueTrack(row.id)));
                        }
                        if !locked && menu_item_button(ui, "一覧から外す", true).clicked() {
                            actions.push(Action::Session(Command::Remove(row.id)));
                        }
                    });
                });

                // Sub-row 0: Aligned silence feedback directly below the filename on narrow viewports (v2 §2.7 #2, AC11)
                if cols.silence_subrow {
                    if let Some(res) = silence {
                        show_silence_subrow(ui, cols, res);
                    }
                }

                // Sub-row A: Failure reasons directly below the track row (U9, §5.6, A10)
                let last_out_dir = body
                    .session
                    .last_run_settings
                    .as_ref()
                    .and_then(|s| s.output_dir.as_deref())
                    .or(body.settings.output_dir.as_deref());
                for failure in &row.failures {
                    let prefix = match failure.format {
                        Some(fmt) => format!("失敗 ({}): ", fmt.extension().to_uppercase()),
                        None => "失敗: ".to_owned(),
                    };
                    let is_out_dir_err =
                        crate::session::is_output_dir_plan_error(last_out_dir, failure.error);
                    let reason = if is_out_dir_err && failure.error.code != "output_dir_not_writable"
                    {
                        "出力先フォルダーを使えません。".to_owned()
                    } else {
                        failure.error.reason_ja()
                    };
                    let guidance = if is_out_dir_err && row.primary.source.path.is_some() {
                        "出力先を変更するか「入力と同じに戻す」のあと、「失敗した曲だけ再変換」からやり直せます。"
                    } else if failure.error.retryable && row.primary.source.path.is_some() {
                        "「失敗した曲だけ再変換」からやり直せます。"
                    } else {
                        "この項目を外し、入力を確認して追加し直してください。"
                    };
                    let msg = format!("{prefix}{reason}{guidance}");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                        ui.add_space(cols.cb_w + theme::SPACE_1);
                        let (icon_r, _) = ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
                        paint_cross(ui, icon_r.center(), 6.0, p.danger);
                        ui.add(egui::Label::new(theme::text_small(msg, p.danger)).wrap());
                    });
                    ui.add_space(theme::SPACE_1);
                }

                // Sub-row C: Input metadata read failure notice (conversion still allowed; §8.2 #1, A10)
                if row.failures.is_empty() {
                    if let InputMetadata::Failed(_) = &row.primary.input_metadata {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                            ui.add_space(cols.cb_w + theme::SPACE_1);
                            let (icon_r, _) =
                                ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
                            paint_warning(ui, icon_r.center(), 6.0, p.warning);
                            ui.add(
                                egui::Label::new(theme::text_small(
                                    "注意: 入力タグを読めませんでした（変換はそのまま行えます）",
                                    p.warning_text,
                                ))
                                .wrap(),
                            );
                        });
                        ui.add_space(theme::SPACE_1);
                    }
                }

                // Sub-row D: tool results in fields without an exposed column (§4.6)
                if let Some(preview) = preview_row.filter(|_| row.editable) {
                    let (shown, file_hidden) = cols
                        .column_spans()
                        .visible_preview_columns(ui.ctx().content_rect().width());
                    let hidden_name = file_hidden.then_some(HiddenNamePreview::OutputCandidate {
                        label: "出力名の候補",
                    });
                    preview.show_hidden_changes(
                        ui,
                        &shown,
                        hidden_name,
                        cols.cb_w + theme::SPACE_1 + 20.0,
                    );
                }

                // Sub-row E: tool, output-name and rule notes, readable without hovering (§4.6, U9)
                let under_overlay = body.extras.preview.is_some();
                for note in notes {
                    show_row_note_line(ui, cols.cb_w + theme::SPACE_1, 0.0, under_overlay, note);
                }
            })
            .response
            .rect;

        // Selected row left 2 px signal bar (§5.6, §6.1)
        if selected {
            let bar = Rect::from_min_max(
                row_rect.left_top(),
                pos2(row_rect.left() + theme::STROKE_FOCUS, row_rect.bottom()),
            );
            ui.painter().rect_filled(bar, theme::RADIUS_NONE, p.signal);
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn track_number_cell(
    ui: &mut Ui,
    index: usize,
    row: &TrackRow<'_>,
    resolved: &ResolvedTrackMetadata<'_>,
    proposed: Option<Option<u32>>,
    (width, col): (f32, usize),
    can_edit: bool,
    dimmed: bool,
    open_detail_on_click: bool,
    state: &mut ConvertTableState,
    actions: &mut Vec<Action>,
) {
    let is_editing = state
        .inline_edit
        .as_ref()
        .is_some_and(|ed| ed.track_id == row.id && ed.column == ConvertInlineColumn::TrackNumber);
    if is_editing && can_edit {
        inline_editor_widget(
            ui,
            row,
            ConvertInlineColumn::TrackNumber,
            width,
            state,
            actions,
        );
        return;
    }

    let proposed = proposed.filter(|_| !dimmed);
    let value = proposed.unwrap_or(resolved.track_number.value);
    let (text, muted) = match value {
        Some(n) => (format!("{n:02}"), dimmed),
        None => (format!("{:02}", index + 1), true),
    };
    let dirty = proposed.is_none() && resolved.track_number.is_changed() && !dimmed;
    let a11y = if proposed.is_some() {
        format!("トラック {text}、ツールの結果（未適用）")
    } else if dirty {
        format!("トラック {text}、変更あり")
    } else {
        format!("トラック {text}")
    };
    let look = CellLook {
        dirty,
        muted,
        numeric: true,
        proposed: proposed.is_some(),
        ..CellLook::PLAIN
    };
    let cell = (row.id, col);
    let resp = sheet_cell(ui, width, &text, &a11y, look, "", state.grid.sense(cell));
    finish_cell(ui, state, cell, &resp);
    if resp.double_clicked() && can_edit {
        actions.push(Action::Session(Command::SelectOnly(row.id)));
        state.start_inline_edit(row.id, ConvertInlineColumn::TrackNumber, resolved);
    } else {
        handle_sheet_row_click(ui, &resp, row.id, open_detail_on_click, actions);
    }
}

/// Names a drawn cell's column, rings it while focused and records it with the cell cursor.
fn finish_cell(
    ui: &Ui,
    state: &mut ConvertTableState,
    cell: grid::Cell<EntryId>,
    response: &Response,
) {
    set_cell_column(ui, response, cell.1 + 1);
    cell_focus_ring(ui, response);
    state.grid.register(cell, response);
}

fn artwork_mini_cell(
    ui: &mut Ui,
    resolved: &ResolvedTrackMetadata<'_>,
    width: f32,
    sense: Sense,
    textures: &mut ArtworkTextureCache,
    artwork_previews: &ArtworkPreviewCache,
) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), sense);
    let thumb_rect = Rect::from_center_size(rect.center(), vec2(24.0, 24.0));

    let mut painted_thumb = false;
    match resolved.artwork.patch {
        PicturePatch::ClearAll => {
            paint_image(ui, rect.center(), p.danger);
        }
        PicturePatch::ReplaceFront { image, .. }
        | PicturePatch::ReplaceAll { image, .. }
        | PicturePatch::Add { image, .. } => {
            let tex = match image {
                ImageInput::Bytes { bytes, .. } => {
                    let key = format!("convert-inline-{}", bytes.len());
                    textures.get_or_load_bytes(ui.ctx(), &key, bytes)
                }
                ImageInput::Path { path } => artwork_previews.get(path).and_then(|prev| {
                    textures.get_or_load_bytes(ui.ctx(), &prev.sha256, &prev.bytes)
                }),
                ImageInput::Base64 { .. } => None,
            };
            if let Some(tex) = tex {
                egui::Image::new((tex.id(), vec2(24.0, 24.0)))
                    .corner_radius(theme::RADIUS_ARTWORK)
                    .paint_at(ui, thumb_rect);
                painted_thumb = true;
            } else {
                paint_image(ui, rect.center(), p.signal);
            }
        }
        PicturePatch::Keep
        | PicturePatch::OptimizeExisting { .. }
        | PicturePatch::RemoveIndices { .. }
        | PicturePatch::RemoveTypes { .. } => {
            if let Some(slot) = resolved.artwork.input_picture {
                if let Some(tex) = textures.get_or_load(ui.ctx(), slot) {
                    egui::Image::new((tex.id(), vec2(24.0, 24.0)))
                        .corner_radius(theme::RADIUS_ARTWORK)
                        .paint_at(ui, thumb_rect);
                    painted_thumb = true;
                } else {
                    paint_image(ui, rect.center(), p.text_secondary);
                }
            } else {
                paint_image(ui, rect.center(), p.line_control);
            }
        }
    }

    if resolved.artwork.is_changed() {
        ui.painter().circle_filled(
            pos2(rect.left() + 4.0, rect.top() + 8.0),
            theme::CHANGE_DOT_RADIUS,
            p.edited,
        );
    }

    let a11y = if resolved.artwork.is_changed() {
        "ジャケット、変更あり"
    } else if painted_thumb || resolved.artwork.input_picture.is_some() {
        "ジャケットあり"
    } else {
        "ジャケットなし"
    };
    resp.widget_info(|| WidgetInfo::labeled(Role::Cell, true, a11y));
    resp
}

/// A title, artist or album cell. While a tool is open, a value it proposes is shown
/// with a dotted underline in place of the current one (§4.6).
#[allow(clippy::too_many_arguments)]
fn editable_sheet_text_cell(
    ui: &mut Ui,
    row: &TrackRow<'_>,
    column: ConvertInlineColumn,
    resolved: &ResolvedTrackMetadata<'_>,
    field: &ResolvedField<String>,
    proposed: Option<&Option<String>>,
    (width, col): (f32, usize),
    can_edit: bool,
    dimmed: bool,
    state: &mut ConvertTableState,
    actions: &mut Vec<Action>,
) {
    let is_editing = state
        .inline_edit
        .as_ref()
        .is_some_and(|ed| ed.track_id == row.id && ed.column == column);
    if is_editing && can_edit {
        inline_editor_widget(ui, row, column, width, state, actions);
        return;
    }

    let value = field.value.as_deref();
    let cell = (row.id, col);
    let sense = state.grid.sense(cell);
    let resp = match proposed.filter(|_| !dimmed) {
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
            let cleared = field.cleared;
            let (display, muted) = if dimmed {
                (value.unwrap_or("未入力"), true)
            } else if cleared {
                ("消去予定", true)
            } else {
                match value {
                    Some(v) => (v, false),
                    None => ("未入力", true),
                }
            };
            let show_dot = field.is_changed() && !dimmed;
            let a11y = if cleared && !dimmed {
                "変換するときに消す、変更あり".to_owned()
            } else if show_dot {
                let base = value.unwrap_or("空");
                format!("{base}、変更あり")
            } else if value.is_none() {
                "空".to_owned()
            } else {
                display.to_owned()
            };
            let look = CellLook {
                dirty: show_dot,
                muted,
                ..CellLook::PLAIN
            };
            sheet_cell(ui, width, display, &a11y, look, value.unwrap_or(""), sense)
        }
    };
    finish_cell(ui, state, cell, &resp);
    if resp.double_clicked() && can_edit {
        actions.push(Action::Session(Command::SelectOnly(row.id)));
        state.start_inline_edit(row.id, column, resolved);
    } else {
        handle_sheet_row_click(ui, &resp, row.id, false, actions);
    }
}

fn inline_editor_widget(
    ui: &mut Ui,
    row: &TrackRow<'_>,
    column: ConvertInlineColumn,
    width: f32,
    state: &mut ConvertTableState,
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
            node.set_label(format!(
                "{} の{}を編集",
                row.primary.source.name,
                column.label()
            ));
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
    } else if commit {
        if let Some(ed) = state.inline_edit.take() {
            let mut patch = TagPatch::default();
            let mut valid = true;
            match column {
                ConvertInlineColumn::TrackNumber => {
                    let trimmed = ed.buffer.trim();
                    if trimmed.is_empty() {
                        patch.track_number = FieldPatch::Clear;
                    } else if let Some(num) = parse_fullwidth_u32(trimmed) {
                        patch.track_number = FieldPatch::Set(num);
                    } else {
                        valid = false;
                    }
                }
                ConvertInlineColumn::Title => {
                    patch.title = if ed.buffer.is_empty() {
                        FieldPatch::Clear
                    } else {
                        FieldPatch::Set(ed.buffer)
                    };
                }
                ConvertInlineColumn::Artist => {
                    patch.artist = if ed.buffer.is_empty() {
                        FieldPatch::Clear
                    } else {
                        FieldPatch::Set(ed.buffer)
                    };
                }
                ConvertInlineColumn::Album => {
                    patch.album = if ed.buffer.is_empty() {
                        FieldPatch::Clear
                    } else {
                        FieldPatch::Set(ed.buffer)
                    };
                }
            }
            if valid {
                actions.push(Action::Session(Command::ApplyMetadataEdit {
                    scope: EditScope::Tracks(vec![row.id]),
                    patch: Box::new(patch),
                }));
            }
        }
    }
}

/// How one track-sheet cell is drawn.
#[derive(Clone, Copy)]
pub(super) struct CellLook {
    /// Changed value: the purple dot on the left (§3.2, §4.1).
    pub dirty: bool,
    /// Calmer secondary text color (e.g. unchanged silence/duration rows on completion).
    pub secondary: bool,
    /// Placeholder or absent value in the tertiary text colour.
    pub muted: bool,
    /// Tabular numerals, right-aligned (B4).
    pub numeric: bool,
    /// Uses 12 px tabular numeral font (`font_num_small`) for compact delta columns (§2.7 #2).
    pub small_numeric: bool,
    /// A value a tool proposes but has not applied: dotted underline (§4.6).
    pub proposed: bool,
}

impl CellLook {
    pub(super) const PLAIN: Self = Self {
        dirty: false,
        secondary: false,
        muted: false,
        numeric: false,
        small_numeric: false,
        proposed: false,
    };
    pub(super) const PROPOSED: Self = Self {
        proposed: true,
        ..Self::PLAIN
    };
}

pub(super) fn sheet_cell(
    ui: &mut Ui,
    width: f32,
    text: &str,
    accessible_name: &str,
    look: CellLook,
    tooltip: &str,
    sense: Sense,
) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(vec2(width, theme::TABLE_ROW_HEIGHT), sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Cell, true, accessible_name));
    if look.dirty {
        ui.painter().circle_filled(
            pos2(rect.left() + 5.0, rect.center().y),
            theme::CHANGE_DOT_RADIUS,
            p.edited,
        );
    }
    let color = if look.muted {
        p.text_tertiary
    } else if look.secondary {
        p.text_secondary
    } else {
        p.text_primary
    };
    let text_left = if look.dirty {
        rect.left() + 12.0
    } else {
        rect.left() + theme::SPACE_1
    };
    let font = if look.small_numeric {
        theme::font_num_small()
    } else if look.numeric {
        theme::font_num_table()
    } else {
        theme::font_body()
    };
    let max_text_w = (rect.right() - text_left - theme::SPACE_1).max(12.0);
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font, color));
    job.wrap.max_width = max_text_w;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.painter().layout_job(job);
    let clipped = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
    let pos_x = if look.numeric {
        (rect.right() - theme::SPACE_1 - galley.size().x).max(text_left)
    } else {
        text_left
    };
    let text_size = galley.size();
    let top = rect.center().y - text_size.y / 2.0;
    clipped.galley(pos2(pos_x, top), galley, color);
    if look.proposed {
        paint_proposed_underline(
            ui,
            pos_x,
            (pos_x + text_size.x).min(rect.right() - theme::SPACE_1),
            top + text_size.y + 1.0,
        );
    }
    if !tooltip.is_empty() {
        theme::hover_text(response, tooltip)
    } else {
        response
    }
}

/// Dedicated `冒頭無音` / `末尾無音` table cell on wide viewports (v2 §2.7 #2, AC11).
#[allow(clippy::too_many_arguments)]
fn silence_edge_column_cell(
    ui: &mut Ui,
    row: &TrackRow<'_>,
    silence: Option<TrackSilenceResult>,
    is_head: bool,
    width: f32,
    cell: grid::Cell<EntryId>,
    open_detail_on_click: bool,
    state: &mut ConvertTableState,
    actions: &mut Vec<Action>,
) {
    let side = if is_head {
        "冒頭無音"
    } else {
        "末尾無音"
    };
    let (text, a11y, tip, look) = match silence {
        Some(res) => match res.outcome {
            SilenceOutcome::Normalized {
                head,
                tail,
                fade_out_applied,
            } => {
                let edge = if is_head { head } else { tail };
                let (text, changed) = format_silence_edge(edge);
                let a11y = match edge.kind() {
                    SilenceChangeKind::Trimmed => format!(
                        "{side} {} ミリ秒から {} ミリ秒に短縮",
                        edge.detected_ms, edge.target_ms
                    ),
                    SilenceChangeKind::Padded => format!(
                        "{side} {} ミリ秒から {} ミリ秒に補完",
                        edge.detected_ms, edge.target_ms
                    ),
                    SilenceChangeKind::Unchanged => {
                        format!("{side} {} ミリ秒（変更なし）", edge.target_ms)
                    }
                };
                let mut tip = format!("{side}: {}", format_silence_edge_detail(edge));
                if !is_head && fade_out_applied {
                    tip.push_str("（自動フェードアウト適用）");
                }
                let look = CellLook {
                    secondary: !changed,
                    numeric: true,
                    small_numeric: true,
                    ..CellLook::PLAIN
                };
                (text, a11y, tip, look)
            }
            SilenceOutcome::Skipped => (
                "—（オフ）".to_owned(),
                format!("{side} そのまま（無音正規化オフ）"),
                "無音正規化オフのため、元の無音の長さをそのまま維持しました".to_owned(),
                CellLook {
                    muted: true,
                    numeric: true,
                    small_numeric: true,
                    ..CellLook::PLAIN
                },
            ),
        },
        None if !row.failures.is_empty() || row.is_selection_error() => (
            "未処理".to_owned(),
            format!("{side} 未処理（失敗）"),
            String::new(),
            CellLook {
                muted: true,
                numeric: true,
                small_numeric: true,
                ..CellLook::PLAIN
            },
        ),
        None => (
            "待機".to_owned(),
            format!("{side} 変換待ち"),
            String::new(),
            CellLook {
                muted: true,
                numeric: true,
                small_numeric: true,
                ..CellLook::PLAIN
            },
        ),
    };
    let resp = sheet_cell(ui, width, &text, &a11y, look, &tip, state.grid.sense(cell));
    finish_cell(ui, state, cell, &resp);
    handle_sheet_row_click(ui, &resp, row.id, open_detail_on_click, actions);
}

/// Aligned silence feedback sub-row directly below the filename on narrow viewports (v2 §2.7 #2, AC11).
fn show_silence_subrow(ui: &mut Ui, cols: SheetColumns, res: TrackSilenceResult) {
    let p = theme::palette(ui.ctx());
    let avail = ui.available_width();
    let indent = if avail >= 520.0 {
        cols.cb_w
            + if cols.num_w > 0.0 {
                cols.num_w + theme::SPACE_1
            } else {
                0.0
            }
            + if cols.play_w > 0.0 {
                cols.play_w + theme::SPACE_1
            } else {
                0.0
            }
            + 2.0 * theme::SPACE_1
    } else {
        cols.cb_w + theme::SPACE_1
    };
    let mut segments: Vec<(String, Color32, String)> = Vec::new();

    if !cols.dur_before_after {
        let (dur_text, changed) =
            format_duration_change(res.original_duration_ms, res.resulting_duration_ms);
        let before_exact = format!(
            "変換前 {}",
            format_duration(res.original_duration_ms as f64 / 1000.0)
        );
        let after_exact = format!(
            "変換後 {}",
            format_duration(res.resulting_duration_ms as f64 / 1000.0)
        );
        let tip = format!("{} → {}", before_exact, after_exact);
        segments.push((
            format!("長さ {dur_text}"),
            if changed {
                p.text_primary
            } else {
                p.text_secondary
            },
            tip,
        ));
    }

    match res.outcome {
        SilenceOutcome::Normalized {
            head,
            tail,
            fade_out_applied,
        } => {
            let (head_text, head_changed) = format_silence_edge(head);
            let (tail_text, tail_changed) = format_silence_edge(tail);
            segments.push((
                format!("冒頭 {head_text}"),
                if head_changed {
                    p.text_primary
                } else {
                    p.text_secondary
                },
                format!("冒頭無音: {}", format_silence_edge_detail(head)),
            ));
            let mut tail_tip = format!("末尾無音: {}", format_silence_edge_detail(tail));
            if fade_out_applied {
                tail_tip.push_str("（自動フェードアウト適用）");
            }
            segments.push((
                format!("末尾 {tail_text}"),
                if tail_changed {
                    p.text_primary
                } else {
                    p.text_secondary
                },
                tail_tip,
            ));
            if fade_out_applied && avail >= 520.0 {
                segments.push((
                    "自動フェード適用".to_owned(),
                    p.text_secondary,
                    "末尾の途切れを防ぐため自動フェードアウトを適用しました".to_owned(),
                ));
            }
        }
        SilenceOutcome::Skipped => {
            segments.push((
                "無音はそのまま（無音正規化オフ）".to_owned(),
                p.text_tertiary,
                "無音正規化オフのため、元の無音の長さをそのまま維持しました".to_owned(),
            ));
        }
    }

    let text_budget = (avail - indent).max(60.0);
    let total_seg_w: f32 = segments
        .iter()
        .map(|(txt, _, _)| {
            ui.painter()
                .layout_no_wrap(txt.clone(), theme::font_num_small(), Color32::PLACEHOLDER)
                .size()
                .x
        })
        .sum();
    let gaps_count = segments.len().saturating_sub(1) as f32;
    let gap_x = if total_seg_w + gaps_count * theme::SPACE_4 <= text_budget {
        theme::SPACE_4
    } else if total_seg_w + gaps_count * theme::SPACE_3 <= text_budget {
        theme::SPACE_3
    } else {
        theme::SPACE_2
    };
    let fits_one_line = total_seg_w + gaps_count * gap_x <= text_budget;

    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 16.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(indent);
            ui.allocate_ui_with_layout(
                vec2(text_budget, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_max_width(text_budget);
                    if fits_one_line {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap_x;
                            for (txt, color, tip) in &segments {
                                let lbl = ui.label(
                                    egui::RichText::new(txt)
                                        .font(theme::font_num_small())
                                        .color(*color),
                                );
                                theme::hover_text(lbl, tip);
                            }
                        });
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(theme::SPACE_2, 2.0);
                            for (txt, color, tip) in &segments {
                                let lbl = ui.label(
                                    egui::RichText::new(txt)
                                        .font(theme::font_num_small())
                                        .color(*color),
                                );
                                theme::hover_text(lbl, tip);
                            }
                        });
                    }
                },
            );
        });
    });
    ui.add_space(theme::SPACE_1);
}

fn handle_sheet_row_click(
    ui: &Ui,
    response: &Response,
    id: EntryId,
    open_detail_on_click: bool,
    actions: &mut Vec<Action>,
) {
    if !response.clicked() {
        return;
    }
    let modifiers = ui.input(|i| i.modifiers);
    if modifiers.shift {
        actions.push(Action::Session(Command::SelectRange(id)));
    } else if modifiers.command || modifiers.ctrl {
        actions.push(Action::Session(Command::ToggleSelect(id)));
    } else {
        actions.push(Action::Session(Command::SelectOnly(id)));
        if open_detail_on_click {
            actions.push(Action::OpenConvertDetail);
        }
    }
}

// ---------------------------------------------------------------------------
// Format Stamp (§5.6, §6.1, A10)
// ---------------------------------------------------------------------------

pub(super) const FORMAT_STAMP_WIDTH: f32 = 52.0;
/// Compact stamp width on narrow sheets with multiple formats (on the 4 px grid, wide enough
/// for a checkmark/cross + 4-char `FLAC` with positive border clearance).
const COMPACT_STAMP_WIDTH: f32 = 44.0;

/// What a format stamp says about its file (§5.6, §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StampState {
    Queued,
    Processing,
    Done,
    Failed,
}

/// Borderless row output status for Convert track rows (v2 §3.3, AC6):
/// visually distinct from the bordered 2×2 format toggle cards in the left panel
/// while preserving icon + color + accessible name `"{FMT}、{状態}"` (A10).
fn convert_format_status(ui: &mut Ui, slot: &TrackFormatSlot<'_>, width: f32) {
    let p = theme::palette(ui.ctx());
    let name = slot.format.extension().to_uppercase();
    let (state, status_word) = match slot.state {
        SlotState::Queued => (StampState::Queued, "待機中"),
        SlotState::Processing => (StampState::Processing, "処理中"),
        SlotState::Done(_) => (StampState::Done, "完了"),
        SlotState::Failed(_) => (StampState::Failed, "失敗"),
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
    response
        .widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{name}、{status_word}")));

    let painter = ui.painter();
    let compact = width < FORMAT_STAMP_WIDTH;
    let mark_x = rect.left() + if compact { 7.0 } else { 8.0 };
    let marked_name = pos2(
        rect.left() + if compact { 12.5 } else { 16.0 },
        rect.center().y,
    );
    match state {
        StampState::Queued => {
            theme::paint_badge_text(
                painter,
                rect.center(),
                Align2::CENTER_CENTER,
                &name,
                p.text_secondary,
            );
        }
        StampState::Processing => {
            painter.rect_filled(rect, theme::RADIUS_CONTROL, p.bg_raised);
            let reduced = ui.style().animation_time == 0.0;
            let bar_w = rect.width() * 0.45;
            let x_offset = if reduced {
                (rect.width() - bar_w) * 0.5
            } else {
                let phase = (ui.input(|i| i.time) as f32 * 1.4).fract();
                ui.ctx().request_repaint_after(Duration::from_millis(33));
                phase * (rect.width() - bar_w)
            };
            let bar = Rect::from_min_max(
                pos2(rect.left() + x_offset, rect.bottom() - 2.0),
                pos2(rect.left() + x_offset + bar_w, rect.bottom()),
            );
            painter.rect_filled(bar, theme::RADIUS_NONE, p.signal);
            theme::paint_badge_text(
                painter,
                rect.center(),
                Align2::CENTER_CENTER,
                &name,
                p.signal,
            );
        }
        StampState::Done => {
            let c = pos2(mark_x, rect.center().y + 1.5);
            let pts = if compact {
                vec![
                    c + vec2(-2.2, 0.0),
                    c + vec2(-0.5, 2.0),
                    c + vec2(2.4, -2.0),
                ]
            } else {
                vec![
                    c + vec2(-2.5, 0.0),
                    c + vec2(-0.5, 2.2),
                    c + vec2(2.8, -2.2),
                ]
            };
            painter.add(Shape::line(pts, Stroke::new(theme::STROKE_ICON, p.success)));
            theme::paint_badge_text(
                painter,
                marked_name,
                Align2::LEFT_CENTER,
                &name,
                p.text_primary,
            );
        }
        StampState::Failed => {
            let c = pos2(mark_x, rect.center().y + 1.5);
            let r = if compact { 2.2 } else { 2.6 };
            painter.line_segment(
                [c + vec2(-r, -r), c + vec2(r, r)],
                Stroke::new(theme::STROKE_ICON, p.danger),
            );
            painter.line_segment(
                [c + vec2(r, -r), c + vec2(-r, r)],
                Stroke::new(theme::STROKE_ICON, p.danger),
            );
            theme::paint_badge_text(painter, marked_name, Align2::LEFT_CENTER, &name, p.danger);
        }
    }
}

/// Borderless format stamp used by the Tag Edit workspace (`metadata_table.rs`; unified with
/// Convert output status per v3 §5.4 so non-interactive format indicators never look clickable).
pub(super) fn stamp(ui: &mut Ui, name: &str, state: StampState, status_word: &str) -> Response {
    stamp_with_width(ui, name, state, status_word, FORMAT_STAMP_WIDTH)
}

fn stamp_with_width(
    ui: &mut Ui,
    name: &str,
    state: StampState,
    status_word: &str,
    width: f32,
) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
    response
        .widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{name}、{status_word}")));

    let painter = ui.painter();
    let compact = width < FORMAT_STAMP_WIDTH;
    let mark_x = rect.left() + if compact { 7.0 } else { 8.0 };
    let marked_name = pos2(
        rect.left() + if compact { 12.5 } else { 16.0 },
        rect.center().y,
    );
    match state {
        StampState::Queued => {
            theme::paint_badge_text(
                painter,
                rect.center(),
                Align2::CENTER_CENTER,
                name,
                p.text_secondary,
            );
        }
        StampState::Processing => {
            painter.rect_filled(rect, theme::RADIUS_CONTROL, p.bg_raised);
            // Animated bottom progress line along lower edge (§5.6, §6.1)
            let reduced = ui.style().animation_time == 0.0;
            let bar_w = rect.width() * 0.45;
            let x_offset = if reduced {
                (rect.width() - bar_w) * 0.5
            } else {
                let phase = (ui.input(|i| i.time) as f32 * 1.4).fract();
                ui.ctx().request_repaint_after(Duration::from_millis(33));
                phase * (rect.width() - bar_w)
            };
            let bar = Rect::from_min_max(
                pos2(rect.left() + x_offset, rect.bottom() - 2.0),
                pos2(rect.left() + x_offset + bar_w, rect.bottom()),
            );
            painter.rect_filled(bar, theme::RADIUS_NONE, p.signal);
            theme::paint_badge_text(
                painter,
                rect.center(),
                Align2::CENTER_CENTER,
                name,
                p.signal,
            );
        }
        StampState::Done => {
            let c = pos2(mark_x, rect.center().y + 1.5);
            let pts = if compact {
                vec![
                    c + vec2(-2.2, 0.0),
                    c + vec2(-0.5, 2.0),
                    c + vec2(2.4, -2.0),
                ]
            } else {
                vec![
                    c + vec2(-2.5, 0.0),
                    c + vec2(-0.5, 2.2),
                    c + vec2(2.8, -2.2),
                ]
            };
            painter.add(Shape::line(pts, Stroke::new(theme::STROKE_ICON, p.success)));
            theme::paint_badge_text(
                painter,
                marked_name,
                Align2::LEFT_CENTER,
                name,
                p.text_primary,
            );
        }
        StampState::Failed => {
            let c = pos2(mark_x, rect.center().y + 1.5);
            let r = if compact { 2.2 } else { 2.6 };
            painter.line_segment(
                [c + vec2(-r, -r), c + vec2(r, r)],
                Stroke::new(theme::STROKE_ICON, p.danger),
            );
            painter.line_segment(
                [c + vec2(r, -r), c + vec2(-r, r)],
                Stroke::new(theme::STROKE_ICON, p.danger),
            );
            theme::paint_badge_text(painter, marked_name, Align2::LEFT_CENTER, name, p.danger);
        }
    }
    response
}

// ---------------------------------------------------------------------------
// Bottom Execution Bar (Height 56 px, Role::Status; §4.2, §5.2, §5.6, A9)
// ---------------------------------------------------------------------------

/// The fixed 56 px execution bar shared by both workspaces (§5.6, A9): the status in
/// `Role::Status` on the left, the one primary button at the right end, and the
/// secondary actions beside it, folded into one menu when the row is too narrow
/// (720 px at 150%; B1). Returns whether the primary button was pressed.
pub(super) fn execution_bar(
    ui: &mut Ui,
    id_salt: &str,
    v_margin: f32,
    status: impl FnOnce(&mut Ui),
    primary: (&str, Tone, bool, Option<&str>),
    secondary: Vec<(&'static str, Action)>,
    actions: &mut Vec<Action>,
) -> (bool, Rect) {
    let items = secondary
        .into_iter()
        .map(|(label, action)| (label, action, true, None))
        .collect();
    execution_bar_items(ui, id_salt, v_margin, status, primary, items, actions)
}

fn execution_bar_items(
    ui: &mut Ui,
    id_salt: &str,
    v_margin: f32,
    status: impl FnOnce(&mut Ui),
    primary: (&str, Tone, bool, Option<&str>),
    mut secondary: Vec<(&'static str, Action, bool, Option<&'static str>)>,
    actions: &mut Vec<Action>,
) -> (bool, Rect) {
    let p = theme::palette(ui.ctx());
    let mut primary_clicked = false;
    let bar_rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin::symmetric(theme::SPACE_4 as i8, v_margin as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(theme::CONTROL_HEIGHT);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_3;
                let needed_id = ui.scope_id().with((id_salt, "needed-width"));
                let needed: f32 = ui.data(|data| data.get_temp(needed_id)).unwrap_or(0.0);
                let room = ui.available_width();
                let fold = needed > room;
                let right_id = ui.scope_id().with((id_salt, "right-width"));
                let right_w: f32 = ui.data(|data| data.get_temp(right_id)).unwrap_or(0.0);

                let mut status_ui = UiBuilder::new().accessibility_role(Role::Status);
                if fold && !secondary.is_empty() {
                    let mut max_rect = ui.available_rect_before_wrap();
                    max_rect.set_width((room - right_w - theme::SPACE_3).max(0.0));
                    status_ui = status_ui.max_rect(max_rect);
                }
                let status_w = ui.scope_builder(status_ui, status).response.rect.width();

                let right = ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let (label, tone, enabled, disabled_reason) = primary;
                    let primary_resp = button(ui, label, tone, enabled);
                    if let Some(reason) = disabled_reason.filter(|_| !enabled) {
                        describe(&primary_resp, reason);
                        primary_clicked = theme::hover_text(primary_resp, reason).clicked();
                    } else {
                        primary_clicked = primary_resp.clicked();
                    }
                    let primary_w = button_width(ui, label, tone);
                    let mut widths = status_w + primary_w + theme::SPACE_3;
                    if fold && !secondary.is_empty() {
                        let menu = icon_button(ui, "ほかの操作", true, paint_menu_dots);
                        egui::Popup::menu(&menu).show(|ui| {
                            ui.set_min_width(216.0);
                            for (label, action, item_enabled, item_reason) in secondary.drain(..) {
                                let resp = menu_item_button(ui, label, item_enabled);
                                if let Some(reason) = item_reason.filter(|_| !item_enabled) {
                                    describe(&resp, reason);
                                    theme::hover_text(resp, reason);
                                } else if resp.clicked() {
                                    actions.push(action);
                                }
                            }
                        });
                    } else {
                        for (label, action, item_enabled, item_reason) in secondary {
                            let resp = button(ui, label, Tone::Neutral, item_enabled);
                            widths += resp.rect.width() + theme::SPACE_2;
                            if let Some(reason) = item_reason.filter(|_| !item_enabled) {
                                describe(&resp, reason);
                                theme::hover_text(resp, reason);
                            } else if resp.clicked() {
                                actions.push(action);
                            }
                        }
                        ui.data_mut(|data| data.insert_temp(needed_id, widths));
                        if widths > room {
                            ui.ctx().request_discard("execution bar width");
                        }
                    }
                });
                let right = right.response.rect.width();
                if (right - right_w).abs() > 0.5 {
                    ui.data_mut(|data| data.insert_temp(right_id, right));
                    ui.ctx().request_discard("execution bar buttons");
                }
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, bar_rect.x_range(), bar_rect.top(), p.line_hair);
    (primary_clicked, bar_rect)
}

/// One change count in an execution bar. Tag changes carry the amber dot in every
/// phase of both workspaces, so the same count reads the same way (§4.1, §5.2).
pub(super) fn change_count(ui: &mut Ui, label: &str, count: usize, dot: bool) {
    let p = theme::palette(ui.ctx());
    if count == 0 {
        return;
    }
    let text = egui::WidgetText::from(theme::text_small(
        format!("{label} {count}"),
        p.text_secondary,
    ))
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let dot_w = if dot {
        8.0 + ui.spacing().item_spacing.x
    } else {
        0.0
    };
    // A bar too narrow for every count leaves this one out rather than run it under
    // the buttons (B1); the save confirmation still lists it.
    if dot_w + text.size().x > ui.available_width() {
        return;
    }
    if dot {
        let (dot_r, dot_resp) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
        ui.painter()
            .circle_filled(dot_r.center(), theme::CHANGE_DOT_RADIUS, p.edited);
        dot_resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, "変更あり"));
    }
    ui.label(text);
}

/// A line of 22 px numbers between body-text words, as the execution bar states
/// every count (§5.2): `[("成功 ", false), ("10", true), ("、失敗 ", false), ("2", true)]`.
pub(super) fn big_count_line(ui: &mut Ui, parts: &[(&str, bool)], color: Color32) {
    let mut job = LayoutJob::default();
    for (index, (text, number)) in parts.iter().enumerate() {
        let (font, line_h) = if *number {
            (theme::font_num_large(), theme::LINE_HEIGHT_LARGE)
        } else {
            (theme::font_body(), theme::LINE_HEIGHT_BODY)
        };
        let leading = if index == 0 { 0.0 } else { 2.0 };
        job.append(
            text,
            leading,
            TextFormat {
                valign: Align::Center,
                line_height: Some(line_h),
                ..TextFormat::simple(font, color)
            },
        );
    }
    ui.label(job);
}

/// Notices above the action row need to be measured before laying out the sheet.
pub(super) struct ExecutionNotices {
    folder_error: Option<ExecutionNotice>,
    unnamed: Option<String>,
    unnamed_band: Option<ExecutionNotice>,
    compact: bool,
    split: Option<f32>,
}

impl ExecutionNotices {
    pub(super) fn new(
        ui: &Ui,
        session: &Session,
        settings: &Settings,
        run: Run,
        open_folder_error: Option<&str>,
    ) -> Self {
        let folder_error =
            open_folder_error.filter(|_| !matches!(run, Run::Planning | Run::Running));
        let unnamed = (run == Run::Idle)
            .then(|| output_name_problems(ui.ctx(), session, settings).len())
            .filter(|count| *count > 0)
            .map(|count| format!("出力ファイル名を作れない曲が {count} 曲あります"));
        let unnamed_band = unnamed
            .as_deref()
            .filter(|_| ui.available_width() < super::RESPONSIVE_INSPECTOR_BREAKPOINT);
        // At 720 x 560 and 130%/150%, separate padded bands would cover the first track.
        // Share one compact band with the actions at the foot of the window.
        let compact = ui.ctx().content_rect().height() <= 460.0
            && (folder_error.is_some() || unnamed_band.is_some());
        let width = ui.available_width();
        let split = (compact && folder_error.is_some() && unnamed_band.is_some())
            .then(|| theme::round_down_grid(width * 0.42));
        let folder_error = folder_error.map(|message| {
            ExecutionNotice::new(
                ui,
                message,
                NoticeTone::Danger,
                split.unwrap_or(width),
                compact,
            )
        });
        let unnamed_band = unnamed_band.map(|message| {
            ExecutionNotice::new(
                ui,
                message,
                NoticeTone::Warning,
                width - split.unwrap_or(0.0),
                compact,
            )
        });
        Self {
            folder_error,
            unnamed,
            unnamed_band,
            compact,
            split,
        }
    }

    pub(super) fn height(&self) -> f32 {
        let error = self
            .folder_error
            .as_ref()
            .map_or(0.0, ExecutionNotice::height);
        let warning = self
            .unnamed_band
            .as_ref()
            .map_or(0.0, ExecutionNotice::height);
        let bands = if self.split.is_some() {
            error.max(warning)
        } else {
            error + warning
        };
        theme::CONTROL_HEIGHT + self.bar_margin() * 2.0 + bands
    }

    fn bar_margin(&self) -> f32 {
        if self.compact {
            theme::SPACE_1
        } else {
            theme::SPACE_3
        }
    }

    fn show(&self, ui: &mut Ui) {
        if let (Some(width), Some(error), Some(warning)) =
            (self.split, &self.folder_error, &self.unnamed_band)
        {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui(vec2(width, error.height()), |ui| {
                    ui.set_width(width);
                    error.show(ui);
                });
                warning.show(ui);
            });
        } else {
            for notice in [&self.folder_error, &self.unnamed_band]
                .into_iter()
                .flatten()
            {
                notice.show(ui);
            }
        }
    }
}

struct ExecutionNotice {
    galley: Arc<egui::Galley>,
    tone: NoticeTone,
    compact: bool,
}

impl ExecutionNotice {
    fn new(ui: &Ui, message: &str, tone: NoticeTone, width: f32, compact: bool) -> Self {
        let p = theme::palette(ui.ctx());
        let (color, icon_width) = match tone {
            NoticeTone::Danger => (p.danger, 16.0 + theme::SPACE_1),
            _ => (p.warning_text, 16.0 + theme::SPACE_1),
        };
        let margin = if compact {
            theme::SPACE_2
        } else {
            theme::SPACE_4
        };
        let text_width = (width - 2.0 * margin - icon_width).max(1.0);
        let mut job = LayoutJob::simple(message.to_owned(), theme::font_small(), color, text_width);
        job.wrap.max_rows = if compact { 1 } else { 2 };
        Self {
            galley: ui.painter().layout_job(job),
            tone,
            compact,
        }
    }

    fn height(&self) -> f32 {
        let text_height = theme::round_up_grid(self.galley.size().y);
        if self.compact {
            text_height.max(16.0)
        } else {
            (text_height + 2.0 * theme::SPACE_2).max(theme::TABLE_ROW_HEIGHT)
        }
    }

    fn show(&self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        let accent = if self.tone == NoticeTone::Danger {
            p.danger
        } else {
            p.warning
        };
        let (h_margin, v_margin) = if self.compact {
            (theme::SPACE_2, 0.0)
        } else {
            (theme::SPACE_4, theme::SPACE_2)
        };
        let rect = Frame::new()
            .fill(p.bg_surface)
            .inner_margin(Margin::symmetric(h_margin as i8, v_margin as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(self.height() - 2.0 * v_margin);
                ui.scope_builder(UiBuilder::new().accessibility_role(Role::Status), |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                        if self.tone == NoticeTone::Danger {
                            let (icon, _) =
                                ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                            paint_cross(ui, icon.center(), 5.5, accent);
                        } else if self.tone == NoticeTone::Warning {
                            let (icon, _) =
                                ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                            paint_warning(ui, icon.center(), 6.0, accent);
                        }
                        let text = ui.add(
                            egui::Label::new(self.galley.clone()).show_tooltip_when_elided(false),
                        );
                        if self.galley.elided {
                            theme::hover_text(text, self.galley.text());
                        }
                    });
                });
            })
            .response
            .rect;
        theme::hline_hair(ui, rect.x_range(), rect.top(), accent);
    }
}

/// Renders the Convert workspace's execution bar (v2 §2.7, AC15, A9):
/// plain 14 px status summary (no redundant 22 px counter), secondary optional preview
/// (`出力内容を確認…`), and strictly one primary action (`変換を開始` -> immediate conversion).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_execution_bar(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &Settings,
    run: Run,
    tool_open: bool,
    notices: &ExecutionNotices,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    notices.show(ui);

    let can_plan = session.can_plan();
    let can_retry = session.can_retry();
    let summary_output = session
        .last_summary
        .as_ref()
        .and_then(|s| s.output_path.clone());
    let primary = convert_primary(ui.ctx(), session, settings, run);
    let retired_for_tool = tool_open && run == Run::Idle;
    let primary_tone = if retired_for_tool {
        Tone::Neutral
    } else {
        primary.tone
    };
    let primary_enabled = !retired_for_tool && primary.enabled;
    let primary_disabled_reason: Option<&str> = if primary_enabled {
        None
    } else if retired_for_tool {
        Some("ツールの適用またはキャンセル後に実行できます")
    } else if run == Run::Stopping {
        Some("現在処理中の曲が終わり次第停止します")
    } else if notices.unnamed.is_some() {
        Some("出力ファイル名を作れない曲を修正すると実行できます")
    } else {
        Some("WAV ファイルを追加すると変換できます")
    };

    // Secondary actions next to the primary button, ordered right-to-left.
    let mut secondary: Vec<(&'static str, Action, bool, Option<&'static str>)> = Vec::new();
    match run {
        Run::Ready => {
            secondary.push((
                "設定に戻る",
                Action::Session(Command::CancelPlan),
                true,
                None,
            ));
        }
        Run::Idle => {
            if can_plan {
                let preview_enabled = !retired_for_tool && primary.enabled;
                let preview_reason = if retired_for_tool {
                    Some("ツールの適用またはキャンセル後に実行できます")
                } else if !primary.enabled {
                    Some("出力ファイル名を作れない曲を修正すると確認できます")
                } else {
                    None
                };
                secondary.push((
                    "出力内容を確認…",
                    Action::Session(Command::ProcessAll(settings.clone())),
                    preview_enabled,
                    preview_reason,
                ));
            }
            // Conversion-side Undo / Redo of tag edits, tools and rules (§4.6).
            if session.can_redo() {
                secondary.push(("やり直す", Action::Session(Command::Redo), true, None));
            }
            if session.can_undo() {
                secondary.push(("元に戻す", Action::Session(Command::Undo), true, None));
            }
            if can_plan && can_retry {
                secondary.push((
                    "失敗した曲だけ再変換",
                    Action::Session(Command::RetryFailedDirect(settings.clone())),
                    !retired_for_tool,
                    retired_for_tool.then_some("ツールの適用またはキャンセル後に実行できます"),
                ));
            }
            if let Some(out_path) = summary_output.as_ref() {
                if primary.kind != ConvertPrimaryKind::OpenFolder {
                    secondary.push((
                        "出力先フォルダーを開く",
                        Action::Reveal(out_path.clone()),
                        true,
                        None,
                    ));
                }
                let all_done = session.all_done_output_paths();
                if !all_done.is_empty() {
                    secondary.push((
                        "出力ファイルのタグを編集",
                        Action::SendPathsToMetadata(all_done),
                        true,
                        None,
                    ));
                }
            }
            if !can_plan
                && !session.files.is_empty()
                && primary.kind != ConvertPrimaryKind::ResetToNew
            {
                secondary.push((
                    "新しい曲を変換",
                    Action::Session(Command::Reset),
                    true,
                    None,
                ));
            }
        }
        Run::Planning | Run::Running | Run::Stopping => {}
    }

    let (clicked, bar_rect) = execution_bar_items(
        ui,
        "convert",
        notices.bar_margin(),
        |ui| execution_bar_status(ui, session, rows, settings, run, retired_for_tool, notices),
        (
            primary.label,
            primary_tone,
            primary_enabled,
            primary_disabled_reason,
        ),
        secondary,
        actions,
    );
    if clicked {
        match primary.kind {
            ConvertPrimaryKind::StartDirectConvert => {
                actions.push(Action::Session(Command::BeginPlan {
                    settings: settings.clone(),
                    auto_start: true,
                }));
            }
            ConvertPrimaryKind::StartExport => {
                actions.push(Action::Session(Command::ProcessAll(settings.clone())));
            }
            ConvertPrimaryKind::Stop => {
                actions.push(Action::Session(Command::Stop));
            }
            ConvertPrimaryKind::RetryFailed => {
                actions.push(Action::Session(Command::RetryFailedDirect(
                    settings.clone(),
                )));
            }
            ConvertPrimaryKind::OpenFolder => {
                if let Some(path) = summary_output.clone() {
                    actions.push(Action::Reveal(path));
                }
            }
            ConvertPrimaryKind::ResetToNew => {
                actions.push(Action::Session(Command::Reset));
            }
        }
    }

    // Brand gradient progress line over the top hairline while Running (§5.2)
    if let Phase::Running { progress, .. } = &session.phase {
        if progress.total > 0 {
            // Closes in on the new length over 280 ms like the header line (§5.5 遅い).
            let frac = theme::eased_value(
                ui.ctx(),
                Id::unique("execution-bar-progress-line"),
                (progress.done as f32 / progress.total as f32).clamp(0.02, 1.0),
                theme::MOTION_SLOW,
            );
            let prog_w = bar_rect.width() * frac;
            let segments = 16;
            let seg_w = prog_w / segments as f32;
            for i in 0..segments {
                let t = i as f32 / (segments - 1) as f32;
                let color = theme::lerp_color(p.brand_from, p.brand_to, t);
                let x0 = bar_rect.left() + i as f32 * seg_w;
                let r = Rect::from_min_max(
                    pos2(x0, bar_rect.top()),
                    pos2(x0 + seg_w + 0.5, bar_rect.top() + 2.0),
                );
                ui.painter().rect_filled(r, theme::RADIUS_NONE, color);
            }
        }
    }
}

/// The tag, artwork and C2PA counts the bar shows, worked out the same way before
/// and after "出力先を確認", so the numbers do not change on the way (§5.2).
/// Cached by `(session.revision(), settings)`: 1000 tracks would cost every frame (B9).
fn convert_change_counts(
    ui: &Ui,
    session: &Session,
    rows: &[&TrackRow<'_>],
    settings: &Settings,
) -> (usize, usize, usize) {
    if is_ogg_tags_disabled(settings) {
        return (0, 0, 0);
    }
    let key = (
        session.revision(),
        settings.formats,
        settings.copy_metadata,
        settings.keep_c2pa,
    );
    let cache_id = Id::unique("exec-bar-change-counts");
    type CachedCounts = (
        (u64, crate::session::FormatSet, bool, bool),
        (usize, usize, usize),
    );
    if let Some((_, counts)) = ui
        .ctx()
        .data(|data| data.get_temp::<CachedCounts>(cache_id))
        .filter(|(k, _)| *k == key)
    {
        return counts;
    }
    let mut counts = (0, 0, 0);
    for row in rows {
        let resolved = session.resolve_track(row, settings);
        counts.0 += resolved.changed_text_field_count();
        counts.1 += usize::from(resolved.artwork.is_changed());
        counts.2 += usize::from(!settings.keep_c2pa && row.primary.input_metadata.has_c2pa());
    }
    ui.ctx()
        .data_mut(|data| data.insert_temp(cache_id, (key, counts)));
    counts
}

fn show_change_counts(ui: &mut Ui, (tags, artwork, c2pa): (usize, usize, usize)) {
    change_count(ui, "タグ変更", tags, true);
    change_count(ui, "ジャケット", artwork, false);
    change_count(ui, "C2PA 除去", c2pa, false);
}

fn execution_bar_status(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &Settings,
    run: Run,
    retired_for_tool: bool,
    notices: &ExecutionNotices,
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
    let win_w = ui.ctx().content_rect().width();
    match &session.phase {
        Phase::Running {
            plan,
            cursor,
            progress,
            ..
        } => {
            ui.label(
                egui::RichText::new(format!("変換中 {} / {}", progress.done, progress.total))
                    .font(theme::font_num_table())
                    .color(p.text_primary),
            );
            if let Some(current) = plan.entries.get(*cursor) {
                let name = filename_from_path(&current.input);
                let budget = (ui.available_width() - 240.0).clamp(72.0, 320.0);
                let short = super::confirm::middle_ellipsis_to_width(
                    ui,
                    &name,
                    theme::font_small(),
                    budget,
                );
                ui.label(theme::text_small(
                    format!("{short} を処理中"),
                    p.text_secondary,
                ));
            }
            return;
        }
        Phase::Planning { .. } => {
            ui.label(theme::text_body(
                "出力内容を準備しています…",
                p.text_secondary,
            ));
            return;
        }
        Phase::Ready(plan) => {
            let planned: Vec<&TrackRow<'_>> = rows
                .iter()
                .filter(|r| r.formats.iter().any(|s| s.planned_output.is_some()))
                .collect();
            let fmts = super::settings::format_list_label(plan.settings.formats);
            let summary = if win_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
                if plan.entries.len() == planned.len() {
                    format!("{} 曲を変換（{fmts}）", planned.len())
                } else {
                    format!(
                        "{} 曲、計 {} ファイル（{fmts}）",
                        planned.len(),
                        plan.entries.len()
                    )
                }
            } else if win_w >= 560.0 {
                if plan.entries.len() == planned.len() {
                    format!("{} 曲を変換（{fmts}）", planned.len())
                } else {
                    format!("{} 曲、計 {} ファイル", planned.len(), plan.entries.len())
                }
            } else if plan.entries.len() == planned.len() {
                format!("{} 曲（{fmts}）", planned.len())
            } else {
                format!("{} 曲・{} 件", planned.len(), plan.entries.len())
            };
            theme::truncated_label(ui, theme::text_body(summary, p.text_primary));
            show_change_counts(
                ui,
                convert_change_counts(ui, session, &planned, &plan.settings),
            );
            return;
        }
        Phase::Idle => {}
    }

    // Idle with finished summary and no remaining queued tracks
    if !session.can_plan() {
        if let Some(summary) = &session.last_summary {
            let all_ok = summary.failed == 0;
            let all_failed = summary.succeeded == 0 && summary.failed > 0;
            let (icon_r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
            if all_ok {
                paint_check(ui, icon_r.center(), 8.0, p.success);
                ui.label(theme::text_emphasis(
                    format!("{} ファイルを変換しました", summary.succeeded),
                    p.text_primary,
                ));
            } else if all_failed {
                paint_cross(ui, icon_r.center(), 7.5, p.danger);
                ui.label(theme::text_emphasis(
                    format!("{} 件すべて失敗しました", summary.failed),
                    p.danger,
                ));
            } else {
                paint_warning(ui, icon_r.center(), 8.0, p.warning);
                ui.label(theme::text_emphasis(
                    format!("成功 {}、失敗 {}", summary.succeeded, summary.failed),
                    p.text_primary,
                ));
            }
            return;
        }
    }

    // Idle with queued tracks (including partially completed tracks after a mid-run stop),
    // failed/non-queued tracks, or empty.
    let pending_rows: Vec<&TrackRow<'_>> = rows
        .iter()
        .filter(|r| r.queued_format_count() > 0)
        .collect();
    if pending_rows.is_empty() {
        if !rows.is_empty() {
            let failed_rows = rows.iter().filter(|r| !r.failures.is_empty()).count();
            let all_selection = rows.iter().all(|r| r.is_selection_error());
            if failed_rows > 0 {
                let (icon_r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                paint_cross(ui, icon_r.center(), 7.5, p.danger);
                let msg = if all_selection {
                    if win_w < 560.0 {
                        format!("{failed_rows} 件追加不可")
                    } else {
                        format!("変換できる WAV がありません（{failed_rows} 件失敗）")
                    }
                } else if win_w < 560.0 {
                    format!("{failed_rows} 件開始失敗")
                } else if session.can_retry() {
                    format!("変換を開始できませんでした（{failed_rows} 曲、再試行できます）")
                } else {
                    format!("変換を開始できませんでした（{failed_rows} 曲）")
                };
                theme::truncated_label(ui, theme::text_emphasis(msg, p.danger));
            } else {
                theme::truncated_label(
                    ui,
                    theme::text_small(
                        format!("{} 曲（変換待ちなし）", rows.len()),
                        p.text_secondary,
                    ),
                );
            }
            return;
        }
        let msg = if win_w < 560.0 {
            "WAV を追加してください"
        } else {
            "WAV ファイルを追加すると変換できます"
        };
        ui.label(theme::text_small(msg, p.text_tertiary));
        return;
    }

    let pending_tracks = pending_rows.len();
    let pending_files: usize = pending_rows.iter().map(|r| r.queued_format_count()).sum();
    if let Some(summary) = session.last_summary.as_ref().filter(|s| s.stopped) {
        let (icon_r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
        paint_warning(ui, icon_r.center(), 8.0, p.warning);
        let msg = if summary.succeeded > 0 && summary.failed > 0 {
            if win_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
                format!(
                    "停止しました（完了 {}、失敗 {}、残り {pending_files} ファイル）",
                    summary.succeeded, summary.failed
                )
            } else if win_w >= 560.0 {
                format!(
                    "停止（完了 {}、失敗 {}、残り {pending_files} 件）",
                    summary.succeeded, summary.failed
                )
            } else {
                format!("停止（残り {pending_files} 件）")
            }
        } else if summary.succeeded > 0 {
            if win_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
                format!(
                    "停止しました（完了 {}、残り {pending_tracks} 曲、計 {pending_files} ファイル）",
                    summary.succeeded
                )
            } else if win_w >= 560.0 {
                format!(
                    "停止（完了 {}、残り {pending_files} 件）",
                    summary.succeeded
                )
            } else {
                format!("停止（残り {pending_files} 件）")
            }
        } else if summary.failed > 0 {
            if win_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
                format!(
                    "停止しました（失敗 {}、残り {pending_tracks} 曲、計 {pending_files} ファイル）",
                    summary.failed
                )
            } else if win_w >= 560.0 {
                format!("停止（失敗 {}、残り {pending_files} 件）", summary.failed)
            } else {
                format!("停止（残り {pending_files} 件）")
            }
        } else if win_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
            format!("停止しました（残り {pending_tracks} 曲、計 {pending_files} ファイル）")
        } else {
            format!("停止（残り {pending_files} 件）")
        };
        theme::truncated_label(ui, theme::text_emphasis(msg, p.text_primary));
        if let Some(message) = &notices.unnamed {
            if notices.unnamed_band.is_none() {
                attention_line(ui, message);
            }
        }
        return;
    }

    let mut pending_fmt_kinds = Vec::new();
    for kind in OutputFormatKind::ALL {
        if pending_rows.iter().any(|r| {
            r.formats
                .iter()
                .any(|slot| slot.format == kind && matches!(slot.state, SlotState::Queued))
        }) {
            pending_fmt_kinds.push(kind);
        }
    }
    let pending_fmt_count = pending_fmt_kinds.len().max(1);
    let fmts = pending_fmt_kinds
        .iter()
        .map(|k| match k {
            OutputFormatKind::Wav => "WAV",
            OutputFormatKind::Mp3 => "MP3",
            OutputFormatKind::Ogg => "OGG",
            OutputFormatKind::Flac => "FLAC",
        })
        .collect::<Vec<_>>()
        .join("、");
    let single_per_track = pending_fmt_count == 1 && pending_files == pending_tracks;
    let summary = if win_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
        if single_per_track {
            if settings.normalize_enabled {
                format!(
                    "{pending_tracks} 曲を変換（冒頭 {} ms、末尾 {} ms ／ {fmts}）",
                    settings.head_ms.get(),
                    settings.tail_ms.get()
                )
            } else {
                format!("{pending_tracks} 曲を変換（無音そのまま ／ {fmts}）")
            }
        } else {
            format!("{pending_tracks} 曲、計 {pending_files} ファイル（{fmts}）")
        }
    } else if win_w >= 560.0 {
        if single_per_track {
            format!("{pending_tracks} 曲を変換（{fmts}）")
        } else {
            format!("{pending_tracks} 曲、計 {pending_files} ファイル")
        }
    } else if single_per_track {
        format!("{pending_tracks} 曲（{fmts}）")
    } else {
        format!("{pending_tracks} 曲・{pending_files} 件")
    };
    ui.label(theme::text_body(summary, p.text_primary));

    // Why "変換を開始" waits: the rows say which tracks and what to fix (§6.5).
    if let Some(message) = &notices.unnamed {
        if notices.unnamed_band.is_none() {
            attention_line(ui, message);
        }
        return;
    }

    if ui.available_width() >= 280.0 && run == Run::Idle {
        let queued_editable: Vec<&TrackRow<'_>> =
            pending_rows.into_iter().filter(|r| r.editable).collect();
        show_change_counts(
            ui,
            convert_change_counts(ui, session, &queued_editable, settings),
        );
    }
}

// ---------------------------------------------------------------------------
// Shared Quiet Instrument UI Primitives & Vector Icons
// ---------------------------------------------------------------------------

/// How a notice band reads: information, something to check, or a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoticeTone {
    Info,
    Warning,
    Danger,
}

/// A full-width band over the sheet that stays until it is closed (§6.5), shared
/// by both workspaces: flat, with its tone in the icon and the line under it (C1).
/// Returns true when its close button (named `close_label`) was pressed.
pub(super) fn notice_band(
    ui: &mut Ui,
    message: &str,
    tone: NoticeTone,
    close_label: Option<&str>,
) -> bool {
    let p = theme::palette(ui.ctx());
    let accent = match tone {
        NoticeTone::Info => p.signal,
        NoticeTone::Warning => p.warning,
        NoticeTone::Danger => p.danger,
    };
    let mut closed = false;
    let v_margin = if ui.ctx().content_rect().height() <= 400.0 {
        theme::SPACE_1 as i8
    } else {
        theme::SPACE_2 as i8
    };
    let rect = Frame::new()
        .fill(p.bg_raised)
        .inner_margin(Margin::symmetric(theme::SPACE_4 as i8, v_margin))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.scope_builder(UiBuilder::new().accessibility_role(Role::Status), |ui| {
                ui.horizontal(|ui| {
                    if tone == NoticeTone::Danger {
                        let (icon_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_cross(ui, icon_r.center(), 5.5, accent);
                    } else if tone == NoticeTone::Warning {
                        let (icon_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_warning(ui, icon_r.center(), 6.0, accent);
                    }
                    let color = if tone == NoticeTone::Danger {
                        p.danger
                    } else {
                        p.text_primary
                    };
                    // A long message wraps before the close button instead of running under it.
                    let close_w = close_label
                        .map_or(0.0, |_| theme::CONTROL_HEIGHT + ui.spacing().item_spacing.x);
                    let text_w = (ui.available_width() - close_w).max(1.0);
                    let mut job =
                        LayoutJob::simple(message.to_owned(), theme::font_body(), color, text_w);
                    job.wrap.max_rows = 2;
                    let galley = ui.painter().layout_job(job);
                    let elided = galley.elided;
                    let text = ui.add(egui::Label::new(galley).show_tooltip_when_elided(false));
                    if elided {
                        theme::hover_text(text, message);
                    }
                    if let Some(label) = close_label {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            closed = icon_button(ui, label, true, paint_close).clicked();
                        });
                    }
                });
            });
        })
        .response
        .rect;
    theme::hline_hair(ui, rect.x_range(), rect.bottom(), accent);
    closed
}

/// Three button tones (§5.6: Primary / Standard Neutral / Danger; no amber buttons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Neutral,
    Danger,
    Primary,
}

/// Width of a 32 px icon+text button: `2 * button_padding.x` + 16 px icon + 4 px gap + text, on 4 px grid.
pub(super) fn icon_text_button_width(ui: &Ui, text: &str, tone: Tone) -> f32 {
    let font_id = match tone {
        Tone::Danger | Tone::Primary => theme::font_emphasis(),
        Tone::Neutral => theme::font_body(),
    };
    let galley_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id, Color32::PLACEHOLDER)
        .size()
        .x;
    let h_pad = (2.0 * ui.spacing().button_padding.x).max(theme::SPACE_4);
    theme::round_up_grid(galley_w + h_pad + 16.0 + theme::GAP_INLINE).max(theme::CONTROL_HEIGHT)
}

/// 32 px standard button with a 16×16 Painter icon beside its Japanese text label (v3 §5.1–§5.2).
/// Icon uses `text.secondary` at rest and `text.primary` on hover; always paired with text.
pub(super) fn icon_text_button(
    ui: &mut Ui,
    text: &str,
    tone: Tone,
    enabled: bool,
    paint_icon: impl FnOnce(&Ui, Pos2, Color32),
) -> Response {
    let p = theme::palette(ui.ctx());
    let width = icon_text_button_width(ui, text, tone);
    let font_id = match tone {
        Tone::Danger | Tone::Primary => theme::font_emphasis(),
        Tone::Neutral => theme::font_body(),
    };
    let active_enabled = ui.is_enabled() && enabled;
    let sense = if active_enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, active_enabled, text));
    let hovered = active_enabled && response.hovered();
    let (fill, border, text_color, icon_color) = if !active_enabled {
        (p.bg_raised, p.line_hair, p.text_disabled, p.text_disabled)
    } else {
        match tone {
            Tone::Primary => (p.signal, p.signal, p.signal_on, p.signal_on),
            Tone::Danger => (p.danger, p.danger, p.danger_on, p.danger_on),
            Tone::Neutral if hovered => (p.bg_overlay, p.signal, p.text_primary, p.text_primary),
            Tone::Neutral => (
                p.bg_raised,
                p.line_control,
                p.text_primary,
                p.text_secondary,
            ),
        }
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_CONTROL,
        fill,
        Stroke::new(theme::hair(ui.ctx()), border),
        egui::StrokeKind::Inside,
    );
    let galley = painter.layout_no_wrap(text.to_owned(), font_id, text_color);
    let content_w = 16.0 + theme::GAP_INLINE + galley.size().x;
    let start_x = rect.center().x - content_w * 0.5;
    paint_icon(ui, pos2(start_x + 8.0, rect.center().y), icon_color);
    painter.galley(
        pos2(
            start_x + 16.0 + theme::GAP_INLINE,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_color,
    );
    if active_enabled && response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    response
}

/// 32 px neutral toggle button with a 16×16 Painter icon beside its Japanese text label (v3 §5.1–§5.2).
pub(super) fn icon_text_toggle_button(
    ui: &mut Ui,
    text: &str,
    active: bool,
    enabled: bool,
    paint_icon: impl FnOnce(&Ui, Pos2, Color32),
) -> Response {
    let p = theme::palette(ui.ctx());
    let tone = if active { Tone::Primary } else { Tone::Neutral };
    let width = icon_text_button_width(ui, text, tone);
    let font_id = if active {
        theme::font_emphasis()
    } else {
        theme::font_body()
    };
    let active_enabled = ui.is_enabled() && enabled;
    let sense = if active_enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), sense);
    response.widget_info(|| WidgetInfo::selected(Role::Button, active_enabled, active, text));
    let hovered = active_enabled && response.hovered();
    let (fill, border, text_color, icon_color) = if !active_enabled {
        (p.bg_raised, p.line_hair, p.text_disabled, p.text_disabled)
    } else if active {
        (p.bg_raised, p.signal, p.signal, p.signal)
    } else if hovered {
        (p.bg_overlay, p.signal, p.text_primary, p.text_primary)
    } else {
        (
            p.bg_raised,
            p.line_control,
            p.text_primary,
            p.text_secondary,
        )
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_CONTROL,
        fill,
        Stroke::new(theme::hair(ui.ctx()), border),
        egui::StrokeKind::Inside,
    );
    let galley = painter.layout_no_wrap(text.to_owned(), font_id, text_color);
    let content_w = 16.0 + theme::GAP_INLINE + galley.size().x;
    let start_x = rect.center().x - content_w * 0.5;
    paint_icon(ui, pos2(start_x + 8.0, rect.center().y), icon_color);
    painter.galley(
        pos2(
            start_x + 16.0 + theme::GAP_INLINE,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_color,
    );
    if active_enabled && response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    response
}

/// Standard 32 px high button on the 4 px width grid (>= 32×32; §5.5, §5.6, A7, B3).
pub(super) fn button(ui: &mut Ui, text: &str, tone: Tone, enabled: bool) -> Response {
    let p = theme::palette(ui.ctx());
    let (text_color, fill, border) = if !enabled {
        (p.text_disabled, p.bg_raised, p.line_hair)
    } else {
        match tone {
            Tone::Neutral => (p.text_primary, p.bg_raised, p.line_control),
            Tone::Danger => (p.danger_on, p.danger, p.danger),
            Tone::Primary => (p.signal_on, p.signal, p.signal),
        }
    };
    let min_w = button_width(ui, text, tone);
    let label = match tone {
        Tone::Danger | Tone::Primary => theme::text_emphasis(text, text_color),
        Tone::Neutral => theme::text_body(text, text_color),
    };
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(label)
            .fill(fill)
            .stroke(Stroke::new(theme::hair(ui.ctx()), border))
            .corner_radius(theme::RADIUS_CONTROL)
            .min_size(vec2(min_w, theme::CONTROL_HEIGHT)),
    );
    if response.has_focus() {
        theme::focus_ring(ui, response.rect, theme::RADIUS_CONTROL);
    }
    response
}

/// The width `button` gives `text`: its words and `2 * button_padding.x` (default 12 a side), on the 4 px grid (B3).
pub(super) fn button_width(ui: &Ui, text: &str, tone: Tone) -> f32 {
    let font_id = match tone {
        Tone::Danger | Tone::Primary => theme::font_emphasis(),
        Tone::Neutral => theme::font_body(),
    };
    let galley_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id, Color32::PLACEHOLDER)
        .size()
        .x;
    let h_pad = (2.0 * ui.spacing().button_padding.x).max(theme::SPACE_4);
    theme::round_up_grid(galley_w + h_pad).max(theme::CONTROL_HEIGHT)
}

/// Neutral toggle button (uses signal border + emphasis when active, never Primary fill; A7, A9, B3).
pub(super) fn toggle_button(ui: &mut Ui, text: &str, active: bool, enabled: bool) -> Response {
    let p = theme::palette(ui.ctx());
    let (text_color, fill, border) = if !enabled {
        (p.text_disabled, p.bg_raised, p.line_hair)
    } else if active {
        (p.signal, p.bg_raised, p.signal)
    } else {
        (p.text_primary, p.bg_raised, p.line_control)
    };
    let font_id = if active {
        theme::font_emphasis()
    } else {
        theme::font_body()
    };
    let galley_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id, Color32::PLACEHOLDER)
        .size()
        .x;
    let h_pad = (2.0 * ui.spacing().button_padding.x).max(theme::SPACE_4);
    let min_w = theme::round_up_grid(galley_w + h_pad).max(theme::CONTROL_HEIGHT);
    let label = if active {
        theme::text_emphasis(text, text_color)
    } else {
        theme::text_body(text, text_color)
    };
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(label)
            .fill(fill)
            .stroke(Stroke::new(theme::hair(ui.ctx()), border))
            .corner_radius(theme::RADIUS_CONTROL)
            .min_size(vec2(min_w, theme::CONTROL_HEIGHT)),
    );
    if response.has_focus() {
        theme::focus_ring(ui, response.rect, theme::RADIUS_CONTROL);
    }
    response
}

/// Full-width 32 px high menu item button inside a popup menu (A7).
pub(super) fn menu_item_button(ui: &mut Ui, text: &str, enabled: bool) -> Response {
    let p = theme::palette(ui.ctx());
    let color = if enabled {
        p.text_primary
    } else {
        p.text_disabled
    };
    // Sized by its own text like `button`, not by the room left: asking for the room left
    // grew every menu as wide as the window allowed (about 590 px). The menu's justified
    // layout still stretches each item across the widest one (B3).
    let galley_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::font_body(), Color32::PLACEHOLDER)
        .size()
        .x;
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(theme::text_body(text, color))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .corner_radius(theme::RADIUS_CONTROL)
            .min_size(vec2(
                theme::round_up_grid(galley_w + theme::SPACE_6).max(theme::CONTROL_HEIGHT),
                theme::CONTROL_HEIGHT,
            )),
    );
    if resp.has_focus() {
        theme::focus_ring(ui, resp.rect, theme::RADIUS_CONTROL);
    }
    resp
}

/// A 32 × 32 px icon-only button named for assistive tech and automatically equipped
/// with a visible hover tooltip showing `name` (v3 §5.3, A7, B3).
pub(super) fn icon_button(
    ui: &mut Ui,
    name: &str,
    enabled: bool,
    paint: impl FnOnce(&Ui, Pos2, Color32),
) -> Response {
    icon_button_with_tooltip(ui, name, name, enabled, Sense::click(), paint)
}

/// [`icon_button`] with a custom tooltip string (avoids duplicate `on_hover_ui` calls
/// when the hover tip includes shortcut hints or live state; v3 §5.3).
pub(super) fn icon_button_with_tooltip(
    ui: &mut Ui,
    name: &str,
    tooltip: &str,
    enabled: bool,
    sense: Sense,
    paint: impl FnOnce(&Ui, Pos2, Color32),
) -> Response {
    let p = theme::palette(ui.ctx());
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(vec2(theme::CONTROL_HEIGHT, theme::CONTROL_HEIGHT), sense);
            response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), name));
            let hovered = response.hovered() && ui.is_enabled();
            if hovered {
                ui.painter()
                    .rect_filled(rect, theme::RADIUS_CONTROL, p.bg_raised);
            }
            if response.has_focus() {
                theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
            }
            let color = if hovered {
                p.text_primary
            } else if ui.is_enabled() {
                p.text_secondary
            } else {
                p.text_disabled
            };
            paint(ui, rect.center(), color);
            response
        })
        .inner;
    theme::hover_text(response, tooltip)
}

/// [`icon_button`] as a table cell: focusable only while it is the table's Tab stop (§6.3).
pub(super) fn icon_button_with_sense(
    ui: &mut Ui,
    name: &str,
    enabled: bool,
    sense: Sense,
    paint: impl FnOnce(&Ui, Pos2, Color32),
) -> Response {
    icon_button_with_tooltip(ui, name, name, enabled, sense, paint)
}

pub(super) fn paint_check(ui: &Ui, center: Pos2, radius: f32, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    ui.painter().circle_stroke(center, radius, stroke);
    let s = radius / 8.5;
    ui.painter().add(Shape::line(
        vec![
            center + s * vec2(-3.5, 0.0),
            center + s * vec2(-1.0, 2.5),
            center + s * vec2(3.5, -2.5),
        ],
        stroke,
    ));
}

pub(super) fn paint_warning(ui: &Ui, center: Pos2, radius: f32, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let top = center + vec2(0.0, -radius);
    let left = center + vec2(-radius, radius * 0.8);
    let right = center + vec2(radius, radius * 0.8);
    ui.painter()
        .add(Shape::closed_line(vec![top, right, left], stroke));
    ui.painter().line_segment(
        [
            center + vec2(0.0, -radius * 0.35),
            center + vec2(0.0, radius * 0.25),
        ],
        stroke,
    );
    ui.painter()
        .circle_filled(center + vec2(0.0, radius * 0.55), 0.9, color);
}

/// Cross (`✕`) vector icon paired with `danger` status/error messages (v2 §3.2, AC7).
pub(super) fn paint_cross(ui: &Ui, center: Pos2, radius: f32, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let d = radius * 0.72;
    ui.painter()
        .line_segment([center + vec2(-d, -d), center + vec2(d, d)], stroke);
    ui.painter()
        .line_segment([center + vec2(d, -d), center + vec2(-d, d)], stroke);
}

/// Exact 4 px grid size of the neutral `[自動]` badge (v2 §3.2, AC7, B3/H2).
pub(super) const AUTO_PILL_SIZE: egui::Vec2 = vec2(40.0, 20.0);

/// Paints the neutral `[自動]` badge inside an already-allocated `40×20` rect
/// (`text.secondary` + `line.control` hairline; v2 §3.2, AC7, B3/H2).
pub(super) fn paint_auto_pill(ui: &Ui, rect: Rect) {
    let p = theme::palette(ui.ctx());
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_CONTROL,
        p.bg_surface,
        Stroke::new(theme::hair(ui.ctx()), p.line_control),
        egui::StrokeKind::Inside,
    );
    let galley = painter.layout_no_wrap("自動".to_owned(), theme::font_small(), p.text_secondary);
    painter.galley(
        pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        p.text_secondary,
    );
}

/// Neutral `[自動]` pill for automatic processing such as C2PA removal (v2 §3.2, AC7, B3/H2).
/// Sized strictly to 40×20 px (exact 4 px grid multiple) with `text.secondary` + `line.control`.
pub(super) fn auto_pill(ui: &mut Ui) {
    let (rect, resp) = ui.allocate_exact_size(AUTO_PILL_SIZE, Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, "自動"));
    paint_auto_pill(ui, rect);
}

/// Neutral automatic-processing notice block (`[自動]` pill + plain-Japanese title & optional detail;
/// v2 §2.4 #3, §3.2, AC7, AC12).
pub(super) fn auto_notice_block(ui: &mut Ui, title: &str, detail: Option<&str>) {
    let p = theme::palette(ui.ctx());
    let avail_w = ui.available_width();
    let text_w = (avail_w - 40.0 - theme::SPACE_1).max(64.0);
    ui.vertical(|ui| {
        ui.set_max_width(avail_w);
        ui.spacing_mut().item_spacing.y = theme::SPACE_1;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
            auto_pill(ui);
            ui.allocate_ui_with_layout(vec2(text_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_max_width(text_w);
                ui.add(egui::Label::new(theme::text_body(title, p.text_primary)).wrap());
            });
        });
        if let Some(detail) = detail {
            ui.add(egui::Label::new(theme::text_body_wrap(detail, p.text_secondary)).wrap());
        }
    });
}

/// Annotates internal C2PA container identifiers with plain-Japanese location names
/// for expanded details and diagnostics (v2 §2.4 #3, AC12).
pub(super) fn plain_c2pa_location_ja(loc: &str) -> String {
    match loc {
        "riff:C2PA" => "WAV チャンク（riff:C2PA）".to_owned(),
        "id3:GEOB" => "ID3 タグ内（id3:GEOB）".to_owned(),
        "vorbis:C2PA" => "OGG コメント内（vorbis:C2PA）".to_owned(),
        "flac:C2PA" => "FLAC メタデータ内（flac:C2PA）".to_owned(),
        other
            if other.starts_with("picture:")
                || other.starts_with("picture[")
                || other.starts_with("id3_picture[")
                || other.starts_with("input_artwork:") =>
        {
            format!("ジャケット画像内（{other}）")
        }
        other => other.to_owned(),
    }
}

pub(super) fn paint_folder(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let p = |x: f32, y: f32| center + vec2(x, y);
    ui.painter().add(Shape::closed_line(
        vec![
            p(-6.5, -4.5),
            p(-2.0, -4.5),
            p(-0.5, -3.0),
            p(6.5, -3.0),
            p(6.5, 5.0),
            p(-6.5, 5.0),
        ],
        stroke,
    ));
    ui.painter()
        .line_segment([p(-6.5, -1.0), p(6.5, -1.0)], stroke);
}

pub(super) fn paint_image(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let rect = Rect::from_center_size(center, vec2(16.0, 12.0));
    ui.painter().rect_stroke(
        rect,
        theme::RADIUS_ARTWORK,
        stroke,
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .circle_filled(center + vec2(-3.0, -2.0), 1.3, color);
    ui.painter().add(Shape::line(
        vec![
            center + vec2(-5.0, 4.0),
            center + vec2(-1.0, 0.0),
            center + vec2(1.5, 2.5),
            center + vec2(3.5, 0.5),
            center + vec2(5.5, 4.0),
        ],
        stroke,
    ));
}

pub(super) fn paint_close(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let r = 3.8;
    ui.painter()
        .line_segment([center + vec2(-r, -r), center + vec2(r, r)], stroke);
    ui.painter()
        .line_segment([center + vec2(r, -r), center + vec2(-r, r)], stroke);
}

/// Three horizontal dots (`⋯`) for field / row / artwork menus (§5.6).
pub(super) fn paint_menu_dots(ui: &Ui, center: Pos2, color: Color32) {
    for dx in [-4.5, 0.0, 4.5] {
        ui.painter()
            .circle_filled(center + vec2(dx, 0.0), 1.4, color);
    }
}

/// Plus (`+`) Painter icon on a 16×16 grid (1 px inset, `STROKE_ICON`; v3 §5.2).
pub(super) fn paint_plus(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let r = 5.0;
    ui.painter()
        .line_segment([center + vec2(-r, 0.0), center + vec2(r, 0.0)], stroke);
    ui.painter()
        .line_segment([center + vec2(0.0, -r), center + vec2(0.0, r)], stroke);
}

/// Clear / sweep Painter icon: diagonal sweep line + 3 crisp dots (16×16 grid; v3 §5.2).
pub(super) fn paint_clear(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    ui.painter()
        .line_segment([center + vec2(4.5, -4.5), center + vec2(-4.5, 4.5)], stroke);
    for (dx, dy) in [(-3.5, -3.5), (4.5, 1.5), (1.5, 4.5)] {
        ui.painter()
            .circle_filled(center + vec2(dx, dy), 1.15, color);
    }
}

/// 6-tooth gear Painter icon for settings triggers (16×16 grid, 1 px inset; v3 §5.2).
/// Single open hub ring (`r = 3.7`) + 6 outward teeth stay crisp at both 100% and 150%.
pub(super) fn paint_gear(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let painter = ui.painter();
    painter.circle_stroke(center, 3.7, stroke);
    for step in 0..6 {
        let angle = std::f32::consts::FRAC_PI_6 + step as f32 * std::f32::consts::FRAC_PI_3;
        let (sin, cos) = angle.sin_cos();
        let dir = vec2(cos, sin);
        painter.line_segment([center + dir * 4.3, center + dir * 6.3], stroke);
    }
}

/// Line-only chevron (`›` collapsed / `⌄` expanded) for disclosure and row expansion (v3 §5.2).
/// Strictly separated in shape from the filled playback triangle (`▶`).
pub(super) fn paint_chevron(ui: &Ui, center: Pos2, expanded: bool, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let pts = if expanded {
        vec![
            center + vec2(-4.0, -2.0),
            center + vec2(0.0, 2.5),
            center + vec2(4.0, -2.0),
        ]
    } else {
        vec![
            center + vec2(-2.0, -4.0),
            center + vec2(2.5, 0.0),
            center + vec2(-2.0, 4.0),
        ]
    };
    ui.painter().add(Shape::line(pts, stroke));
}

/// History Painter icon: counter-clockwise arrow arc + clock hands (16×16 grid; v3 §5.2).
pub(super) fn paint_history(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let painter = ui.painter();
    let r = 5.4;
    // Arc sweeping clockwise from -135° (top-left) around top/right/bottom to +155° (bottom-left),
    // leaving a clean gap on the left for the counter-clockwise arrowhead.
    let start_deg = -135.0_f32;
    let end_deg = 155.0_f32;
    let segments = 14;
    let arc_pts: Vec<Pos2> = (0..=segments)
        .map(|i| {
            let t = i as f32 / segments as f32;
            let rad = (start_deg + (end_deg - start_deg) * t).to_radians();
            center + vec2(rad.cos() * r, rad.sin() * r)
        })
        .collect();
    painter.add(Shape::line(arc_pts, stroke));
    // Counter-clockwise arrowhead at top-left start of arc
    let tip = center
        + vec2(
            start_deg.to_radians().cos() * r,
            start_deg.to_radians().sin() * r,
        );
    painter.add(Shape::line(
        vec![tip + vec2(0.2, -3.2), tip, tip + vec2(3.2, 0.2)],
        stroke,
    ));
    // Clock hands inside
    painter.add(Shape::line(
        vec![center + vec2(0.0, -2.8), center, center + vec2(2.4, 1.4)],
        stroke,
    ));
}

/// Filter funnel Painter icon (16×16 grid, 1 px inset; v3 §5.2).
pub(super) fn paint_filter(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let p = |x: f32, y: f32| center + vec2(x, y);
    ui.painter().add(Shape::closed_line(
        vec![
            p(-5.5, -5.0),
            p(5.5, -5.0),
            p(1.5, 0.2),
            p(1.5, 4.4),
            p(-1.5, 5.6),
            p(-1.5, 0.2),
        ],
        stroke,
    ));
}

/// Info (`i` inside circle) Painter icon for in-place jargon explanations (16×16 grid; v3 §5.2).
pub(super) fn paint_info(ui: &Ui, center: Pos2, color: Color32) {
    let stroke = Stroke::new(theme::STROKE_ICON, color);
    let painter = ui.painter();
    painter.circle_stroke(center, 5.8, stroke);
    painter.circle_filled(center + vec2(0.0, -2.4), 1.0, color);
    painter.line_segment([center + vec2(0.0, -0.2), center + vec2(0.0, 3.0)], stroke);
}

pub(super) fn describe(response: &Response, text: &str) {
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_description(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B3 at every width, not only the ones the UI tests open: each name column is on
    /// the 4 px grid, the shown names differ by 4 px at most, a column left out is 0,
    /// and the row never grows past the room it was given.
    #[test]
    fn name_columns_split_on_the_4px_grid_without_outgrowing_the_row() {
        for tenths in 0..=16_000 {
            let flex = tenths as f32 / 10.0;
            for tags in 0..=3 {
                let (file, title, artist, album) = name_column_widths(flex, tags);
                let widths = [file, title, artist, album];
                assert!(
                    widths.iter().all(|w| *w >= 0.0 && w % 4.0 == 0.0),
                    "{flex} {tags}: {widths:?}"
                );
                let sum: f32 = widths.iter().sum();
                assert!(sum <= flex && flex - sum < 4.0, "{flex}: {sum}");
                assert!(
                    widths[tags + 1..].iter().all(|w| *w == 0.0),
                    "{tags}: {widths:?}"
                );
                match tags {
                    1 => assert!(title - file <= 4.0 && title >= file, "{flex}: {widths:?}"),
                    2 => assert_eq!(file, title),
                    3 => {
                        assert_eq!(file, title);
                        assert!((album - artist).abs() <= 4.0, "{flex}: {widths:?}");
                    }
                    _ => {}
                }
            }
        }
    }

    /// Quality gate A9 (§7.1, §8.2 #8, v2 §2.7): every Convert and Metadata phase resolves
    /// to exactly one well-defined primary action with expected tone and enablement.
    #[test]
    fn a9_primary_action_is_uniquely_determined_for_every_phase() {
        // Convert Idle: empty -> disabled StartDirectConvert (startup primary is 「WAV ファイルを選ぶ」)
        let empty = primary_action_for_convert(Run::Idle, false, false, false, false);
        assert_eq!(empty.kind, ConvertPrimaryKind::StartDirectConvert);
        assert_eq!(empty.label, "変換を開始");
        assert_eq!(empty.tone, Tone::Primary);
        assert!(!empty.enabled);

        // Convert Idle: queued tracks -> enabled StartDirectConvert
        let queued = primary_action_for_convert(Run::Idle, true, false, false, true);
        assert_eq!(queued.kind, ConvertPrimaryKind::StartDirectConvert);
        assert_eq!(queued.label, "変換を開始");
        assert_eq!(queued.tone, Tone::Primary);
        assert!(queued.enabled);

        // Convert Idle: retryable failures (no queued) -> enabled RetryFailed
        let retry = primary_action_for_convert(Run::Idle, false, true, true, true);
        assert_eq!(retry.kind, ConvertPrimaryKind::RetryFailed);
        assert_eq!(retry.label, "失敗した曲だけ再変換");
        assert_eq!(retry.tone, Tone::Primary);
        assert!(retry.enabled);

        // Convert Idle: all done -> enabled OpenFolder
        let done = primary_action_for_convert(Run::Idle, false, false, true, true);
        assert_eq!(done.kind, ConvertPrimaryKind::OpenFolder);
        assert_eq!(done.label, "出力先フォルダーを開く");
        assert_eq!(done.tone, Tone::Primary);
        assert!(done.enabled);

        // Convert Idle: all-failed or start-failed non-retryable -> enabled ResetToNew
        let failed_non_retry = primary_action_for_convert(Run::Idle, false, false, false, true);
        assert_eq!(failed_non_retry.kind, ConvertPrimaryKind::ResetToNew);
        assert_eq!(failed_non_retry.label, "新しい曲を変換");
        assert_eq!(failed_non_retry.tone, Tone::Primary);
        assert!(failed_non_retry.enabled);

        // Planning
        let planning = primary_action_for_convert(Run::Planning, true, false, false, true);
        assert_eq!(planning.label, "変換を準備中…");
        assert!(!planning.enabled);

        // Ready
        let ready = primary_action_for_convert(Run::Ready, false, false, false, true);
        assert_eq!(ready.kind, ConvertPrimaryKind::StartExport);
        assert_eq!(ready.label, "この内容で変換を開始");
        assert_eq!(ready.tone, Tone::Primary);
        assert!(ready.enabled);

        // Running & Stopping
        let running = primary_action_for_convert(Run::Running, false, false, false, true);
        assert_eq!(running.kind, ConvertPrimaryKind::Stop);
        assert_eq!(running.label, "変換を停止");
        assert_eq!(running.tone, Tone::Danger);
        assert!(running.enabled);

        let stopping = primary_action_for_convert(Run::Stopping, false, false, false, true);
        assert_eq!(stopping.kind, ConvertPrimaryKind::Stop);
        assert_eq!(stopping.tone, Tone::Danger);
        assert!(!stopping.enabled);

        // Tag Edit workspace phases
        let m_idle = primary_action_for_metadata(&MetadataPhase::Idle, false);
        assert_eq!(m_idle.kind, MetadataPrimaryKind::PreviewSave);
        assert_eq!(m_idle.label, "変更を確認して上書き保存 (Ctrl+S)");
        assert_eq!(m_idle.tone, Tone::Primary);
        assert!(!m_idle.enabled);

        let m_dirty = primary_action_for_metadata(&MetadataPhase::Idle, true);
        assert!(m_dirty.enabled);

        let m_preview_ready = primary_action_for_metadata(
            &MetadataPhase::PreviewingSave(Box::new(crate::metadata::BatchEditPlan {
                items: Vec::new(),
                affected_count: 2,
                unchanged_count: 0,
                rename_count: 0,
                c2pa_removal_count: 0,
                warnings: Vec::new(),
                options: crate::metadata::BatchEditOptions::default(),
            })),
            true,
        );
        assert_eq!(m_preview_ready.kind, MetadataPrimaryKind::ConfirmSave);
        assert_eq!(m_preview_ready.label, "上書き保存を実行");
        assert_eq!(m_preview_ready.tone, Tone::Primary);
        assert!(m_preview_ready.enabled);

        let m_preview_empty = primary_action_for_metadata(
            &MetadataPhase::PreviewingSave(Box::new(crate::metadata::BatchEditPlan {
                items: Vec::new(),
                affected_count: 0,
                unchanged_count: 1,
                rename_count: 0,
                c2pa_removal_count: 0,
                warnings: Vec::new(),
                options: crate::metadata::BatchEditOptions::default(),
            })),
            false,
        );
        assert_eq!(m_preview_empty.kind, MetadataPrimaryKind::ConfirmSave);
        assert!(!m_preview_empty.enabled);

        let m_saving = primary_action_for_metadata(
            &MetadataPhase::Saving {
                done: 1,
                total: 3,
                stop_requested: false,
            },
            true,
        );
        assert_eq!(m_saving.kind, MetadataPrimaryKind::StopSave);
        assert_eq!(m_saving.tone, Tone::Danger);
        assert!(m_saving.enabled);

        let m_stopping = primary_action_for_metadata(
            &MetadataPhase::Saving {
                done: 1,
                total: 3,
                stop_requested: true,
            },
            true,
        );
        assert!(!m_stopping.enabled);
    }
}
