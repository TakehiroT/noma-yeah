//! Audio preview dock, silence-zone waveform seek bar, row play trigger, and
//! vector audio icons (`docs/ARCHITECTURE.md` §30).
//!
//! Strictly adheres to "Crisp Audio Craft" v2 tokens:
//! - Zero color / font-size / radius literals outside `theme.rs` (A3, A4, A5, C2, C4, C12)
//! - Zero Unicode media glyphs or emoji (C11); every icon is painted geometrically
//! - Never uses `Tone::Primary` (`p.signal` fill) on playback controls (A9, A20, A23)
//! - All interactive controls >= 32×32 on the 4 px grid with >= 4 px spacing (A7, B3, H2, H9)
//! - Zero height when stopped (`0 pt`) and 40 pt single-row compact degradation on V4 (`<= 420 pt`).

use egui::accesskit::{Action as AccessAction, Role};
use egui::{
    pos2, vec2, Align, Align2, Color32, EventFilter, Frame, Key, Layout, Margin, Modifiers, Pos2,
    Rect, Response, Sense, Shape, Stroke, Ui, UiBuilder, WidgetInfo,
};

use super::confirm::{middle_ellipsis_to_width, truncate_to_width};
use super::keyboard::{self, Region};
use super::queue::{
    cell_focus_ring, describe, icon_button_with_tooltip, menu_item_button, paint_close, paint_cross,
};
use super::theme;
use super::Action;
use crate::audio::normalize::frames_for_duration;
use crate::metadata::model::AudioFormat;
use crate::pipeline::OutputFormatKind;
use crate::playback::source::WavTimelineMode;
use crate::session::playback::{
    ActivePlayback, ActivePlaybackContext, PlaybackAnalysisSummary, PlaybackCommand, PlaybackMode,
    PlaybackSession, PlaybackStatus, PlaybackTrackKey, ALL_SILENT_NOTICE_JA, SEEK_STEP_COARSE_MS,
    SEEK_STEP_MS, VIRTUAL_PREVIEW_LOSSY_NOTE_JA, VOLUME_STEP,
};
use crate::session::Settings;

/// Viewport height at or below which the dock collapses to a single `40 pt` row (`V4`: `480×373`).
pub(super) const COMPACT_VIEWPORT_MAX_HEIGHT: f32 = 420.0;

/// Standard 2-row dock height (`4 + 32 + 8 + 32 + 4 = 80 pt`, exact 4 px grid).
pub(super) const DOCK_HEIGHT_STANDARD: f32 = 80.0;

/// Ultra-short viewport single-row dock height (`4 + 32 + 4 = 40 pt`, exact 4 px grid).
pub(super) const DOCK_HEIGHT_COMPACT: f32 = 40.0;

/// Error dock height on standard viewports (`8 + 32 + 8 = 48 pt`, exact 4 px grid).
pub(super) const DOCK_HEIGHT_ERROR: f32 = 48.0;

/// Visual state of a per-row play button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowPlayState {
    Idle,
    Loading,
    Playing,
    Paused,
}

impl RowPlayState {
    #[must_use]
    pub(super) fn for_track(playback: &PlaybackSession, key: &PlaybackTrackKey) -> Self {
        let is_this = playback.active.as_ref().is_some_and(|a| &a.key == key);
        if !is_this {
            return Self::Idle;
        }
        match playback.status {
            PlaybackStatus::Playing => Self::Playing,
            PlaybackStatus::Paused => Self::Paused,
            PlaybackStatus::Loading => Self::Loading,
            PlaybackStatus::Stopped | PlaybackStatus::Error(_) => Self::Idle,
        }
    }

    #[must_use]
    pub(super) fn for_completed_format(
        playback: &PlaybackSession,
        key: &PlaybackTrackKey,
        format: OutputFormatKind,
    ) -> Self {
        let is_this = playback
            .active
            .as_ref()
            .is_some_and(|a| &a.key == key && a.mode == PlaybackMode::AfterOutput(format));
        if !is_this {
            return Self::Idle;
        }
        match playback.status {
            PlaybackStatus::Playing => Self::Playing,
            PlaybackStatus::Paused => Self::Paused,
            PlaybackStatus::Loading => Self::Loading,
            PlaybackStatus::Stopped | PlaybackStatus::Error(_) => Self::Idle,
        }
    }
}

/// Exact dock height reserved above the execution bar (`0.0` when stopped/hidden).
#[must_use]
pub(super) fn dock_height(ctx: &egui::Context, playback: &PlaybackSession) -> f32 {
    if !playback.is_dock_visible() {
        return 0.0;
    }
    let compact = ctx.content_rect().height() <= COMPACT_VIEWPORT_MAX_HEIGHT;
    if matches!(playback.status, PlaybackStatus::Error(_)) {
        if compact {
            DOCK_HEIGHT_COMPACT
        } else {
            DOCK_HEIGHT_ERROR
        }
    } else if compact {
        DOCK_HEIGHT_COMPACT
    } else {
        DOCK_HEIGHT_STANDARD
    }
}

/// Formats playback timestamp in tenths of a second (`m:ss.d`, or `h:mm:ss` when >= 1 hour).
#[must_use]
pub(super) fn format_playback_time_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    if hours > 0 {
        let mins = (total_secs / 60) % 60;
        let secs = total_secs % 60;
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        let tenths = (ms / 100) % 10;
        format!("{mins}:{secs:02}.{tenths}")
    }
}

/// Spoken timestamp for AccessKit `Role::Slider` values (design §4.3).
#[must_use]
fn format_spoken_time_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs / 60) % 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}時間{mins}分{secs}秒")
    } else {
        format!("{mins}分{secs}秒")
    }
}

// ---------------------------------------------------------------------------
// Vector Icons (100% geometric, zero Unicode media symbols; C11)
// ---------------------------------------------------------------------------

/// Play triangle with +1 px optical center offset for visual balance inside 32×32 (design §4.2).
pub(super) fn paint_play(ui: &Ui, center: Pos2, color: Color32) {
    let ox = center.x + 1.0;
    let cy = center.y;
    let pts = vec![
        pos2(ox - 4.5, cy - 5.5),
        pos2(ox + 5.0, cy),
        pos2(ox - 4.5, cy + 5.5),
    ];
    ui.painter()
        .add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Pause bars (two symmetric vertical rectangles, crisp at all DPIs).
pub(super) fn paint_pause(ui: &Ui, center: Pos2, color: Color32) {
    let left = Rect::from_min_max(
        pos2(center.x - 4.5, center.y - 5.0),
        pos2(center.x - 1.5, center.y + 5.0),
    );
    let right = Rect::from_min_max(
        pos2(center.x + 1.5, center.y - 5.0),
        pos2(center.x + 4.5, center.y + 5.0),
    );
    ui.painter().rect_filled(left, theme::RADIUS_NONE, color);
    ui.painter().rect_filled(right, theme::RADIUS_NONE, color);
}

/// Jump-to-head icon (`|◀`: crisp bar + left triangle).
pub(super) fn paint_jump_head(ui: &Ui, center: Pos2, color: Color32) {
    let bar = Rect::from_min_max(
        pos2(center.x - 5.5, center.y - 4.5),
        pos2(center.x - 3.8, center.y + 4.5),
    );
    ui.painter().rect_filled(bar, theme::RADIUS_NONE, color);
    let tri = vec![
        pos2(center.x - 2.5, center.y),
        pos2(center.x + 4.5, center.y - 4.5),
        pos2(center.x + 4.5, center.y + 4.5),
    ];
    ui.painter()
        .add(Shape::convex_polygon(tri, color, Stroke::NONE));
}

/// Jump-to-tail icon (`▶|`: crisp right triangle + bar).
pub(super) fn paint_jump_tail(ui: &Ui, center: Pos2, color: Color32) {
    let tri = vec![
        pos2(center.x - 4.5, center.y - 4.5),
        pos2(center.x + 2.5, center.y),
        pos2(center.x - 4.5, center.y + 4.5),
    ];
    ui.painter()
        .add(Shape::convex_polygon(tri, color, Stroke::NONE));
    let bar = Rect::from_min_max(
        pos2(center.x + 3.8, center.y - 4.5),
        pos2(center.x + 5.5, center.y + 4.5),
    );
    ui.painter().rect_filled(bar, theme::RADIUS_NONE, color);
}

/// Speaker + 0/1/2 geometric sound arcs or mute cross (design §4.2).
pub(super) fn paint_volume(ui: &Ui, center: Pos2, volume: f32, muted: bool, color: Color32) {
    let painter = ui.painter();
    let cx = center.x - 1.0;
    let cy = center.y;

    // Speaker housing (left rectangle) + flaring cone (trapezoid)
    let box_rect = Rect::from_min_max(pos2(cx - 6.0, cy - 2.5), pos2(cx - 3.0, cy + 2.5));
    painter.rect_filled(box_rect, theme::RADIUS_NONE, color);
    let cone = vec![
        pos2(cx - 3.2, cy - 2.5),
        pos2(cx + 0.8, cy - 5.5),
        pos2(cx + 0.8, cy + 5.5),
        pos2(cx - 3.2, cy + 2.5),
    ];
    painter.add(Shape::convex_polygon(cone, color, Stroke::NONE));

    let stroke = Stroke::new(theme::STROKE_ICON, color);
    if muted || volume <= 0.001 {
        let mx = cx + 4.5;
        let d = 2.6;
        painter.line_segment([pos2(mx - d, cy - d), pos2(mx + d, cy + d)], stroke);
        painter.line_segment([pos2(mx + d, cy - d), pos2(mx - d, cy + d)], stroke);
        return;
    }

    let paint_arc = |radius: f32| {
        let origin = pos2(cx + 0.8, cy);
        let pts: Vec<Pos2> = (-2..=2)
            .map(|step| {
                let angle = (step as f32) * (std::f32::consts::FRAC_PI_8);
                origin + vec2(radius * angle.cos(), radius * angle.sin())
            })
            .collect();
        painter.add(Shape::line(pts, stroke));
    };

    paint_arc(3.4);
    if volume > 0.5 {
        paint_arc(6.0);
    }
}

/// Crisp line-only downward chevron for dropdown buttons (v3 §5.2: keeps filled triangles
/// exclusive to playback `▶`; zero Unicode glyph per C11).
fn paint_dropdown_caret(ui: &Ui, center: Pos2, color: Color32) {
    let pts = vec![
        pos2(center.x - 3.5, center.y - 1.5),
        pos2(center.x, center.y + 2.0),
        pos2(center.x + 3.5, center.y - 1.5),
    ];
    ui.painter()
        .add(Shape::line(pts, Stroke::new(theme::STROKE_ICON, color)));
}

/// Calm 3-dot static loading indicator (zero continuous repaint spam; H12).
fn paint_loading_dots(ui: &Ui, center: Pos2, color: Color32) {
    for dx in [-4.0, 0.0, 4.0] {
        ui.painter()
            .circle_filled(center + vec2(dx, 0.0), 1.3, color);
    }
}

// ---------------------------------------------------------------------------
// Per-Row 32×32 Play Trigger (design §2.2, §4.2, A7, A9, A19, A23, C1)
// ---------------------------------------------------------------------------

/// Terminology verb for row play triggers (design §4.3):
/// Convert uses 「試聴」, Tag Edit uses 「再生」.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlayVerb {
    Preview,
    Play,
}

/// Quiet 32×32 play/pause button for Convert track rows, confirmation rows, and drawers.
///
/// - Idle: borderless, transparent background, `text.secondary` play triangle (C1)
/// - Hover: `bg.raised` fill + 1 px `signal` border
/// - Playing: `bg.selected` fill + 2 px `signal` stroke + `signal` pause bars (never `signal` fill!)
/// - Paused / Loading: `bg.selected` fill + 1 px `signal` border + `signal` icon
/// - Disabled: `text.disabled` icon + mandatory AccessKit disabled reason (A19)
#[allow(clippy::too_many_arguments)]
pub(super) fn row_play_button(
    ui: &mut Ui,
    file_name: &str,
    state: RowPlayState,
    enabled: bool,
    disabled_reason: Option<&str>,
    sense: Sense,
    in_grid: bool,
) -> Response {
    row_play_button_with_verb(
        ui,
        file_name,
        state,
        PlayVerb::Preview,
        enabled,
        disabled_reason,
        sense,
        in_grid,
    )
}

/// Quiet 32×32 play/pause button with explicit Convert (`Preview`) or Tag Edit (`Play`) terminology.
#[allow(clippy::too_many_arguments)]
pub(super) fn row_play_button_with_verb(
    ui: &mut Ui,
    file_name: &str,
    state: RowPlayState,
    verb: PlayVerb,
    enabled: bool,
    disabled_reason: Option<&str>,
    sense: Sense,
    in_grid: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let noun = match verb {
        PlayVerb::Preview => "試聴",
        PlayVerb::Play => "再生",
    };
    let a11y_label = match state {
        RowPlayState::Idle => format!("{file_name} を{noun}"),
        RowPlayState::Playing => format!("{file_name} を一時停止（再生中）"),
        RowPlayState::Paused => format!("{file_name} の再生を再開（一時停止中）"),
        RowPlayState::Loading => format!("{file_name} を読み込み中"),
    };

    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) =
            ui.allocate_exact_size(vec2(theme::CONTROL_HEIGHT, theme::CONTROL_HEIGHT), sense);
        response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), &a11y_label));

        let painter = ui.painter();
        let hovered = response.hovered() && ui.is_enabled();

        if !ui.is_enabled() {
            paint_play(ui, rect.center(), p.text_disabled);
        } else {
            match state {
                RowPlayState::Playing => {
                    painter.rect(
                        rect,
                        theme::RADIUS_CONTROL,
                        p.bg_selected,
                        Stroke::new(theme::STROKE_FOCUS, p.signal),
                        egui::StrokeKind::Inside,
                    );
                    paint_pause(ui, rect.center(), p.signal);
                }
                RowPlayState::Paused => {
                    painter.rect(
                        rect,
                        theme::RADIUS_CONTROL,
                        p.bg_selected,
                        Stroke::new(theme::hair(ui.ctx()), p.signal),
                        egui::StrokeKind::Inside,
                    );
                    paint_play(ui, rect.center(), p.signal);
                }
                RowPlayState::Loading => {
                    painter.rect(
                        rect,
                        theme::RADIUS_CONTROL,
                        p.bg_selected,
                        Stroke::new(theme::hair(ui.ctx()), p.signal),
                        egui::StrokeKind::Inside,
                    );
                    paint_loading_dots(ui, rect.center(), p.signal);
                }
                RowPlayState::Idle => {
                    if hovered {
                        painter.rect(
                            rect,
                            theme::RADIUS_CONTROL,
                            p.bg_raised,
                            Stroke::new(theme::hair(ui.ctx()), p.signal),
                            egui::StrokeKind::Inside,
                        );
                        paint_play(ui, rect.center(), p.text_primary);
                    } else {
                        paint_play(ui, rect.center(), p.text_secondary);
                    }
                }
            }
        }

        if response.has_focus() {
            if in_grid {
                cell_focus_ring(ui, &response);
            } else {
                theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
            }
        }

        if !ui.is_enabled() {
            let fallback = match verb {
                PlayVerb::Preview => "この項目は試聴できません",
                PlayVerb::Play => "この項目は再生できません",
            };
            let reason = disabled_reason.unwrap_or(fallback);
            describe(&response, reason);
            theme::hover_text(response, reason)
        } else {
            let tip = match (state, verb) {
                (RowPlayState::Playing, _) => "一時停止 (P / Ctrl+Space)",
                (RowPlayState::Paused, _) => "再生を再開 (P / Ctrl+Space)",
                (RowPlayState::Loading, PlayVerb::Preview) => "試聴の準備中…",
                (RowPlayState::Loading, PlayVerb::Play) => "再生の準備中…",
                (RowPlayState::Idle, PlayVerb::Preview) => "この曲を試聴 (P / Ctrl+Space)",
                (RowPlayState::Idle, PlayVerb::Play) => "この曲を再生 (P / Ctrl+Space)",
            };
            theme::hover_text(response, tip)
        }
    })
    .inner
}

// ---------------------------------------------------------------------------
// Playback Dock (design §2.1, §2.3, §2.4, §4.2, §4.3)
// ---------------------------------------------------------------------------

/// Renders the conditional playback dock immediately above the bottom execution bar.
/// Does nothing (`0 pt`) when playback is stopped.
pub(super) fn show_playback_dock(
    ui: &mut Ui,
    playback: &PlaybackSession,
    settings: &Settings,
    dock_width: f32,
    actions: &mut Vec<Action>,
) {
    let Some(active) = playback.active.as_ref() else {
        return;
    };
    if !playback.is_dock_visible() {
        return;
    }

    let total_h = dock_height(ui.ctx(), playback);
    let compact_v4 = ui.ctx().content_rect().height() <= COMPACT_VIEWPORT_MAX_HEIGHT;
    let dock_w = dock_width.max(200.0);

    ui.allocate_ui_with_layout(vec2(dock_w, total_h), Layout::top_down(Align::Min), |ui| {
        ui.set_width(dock_w);
        ui.set_max_width(dock_w);
        ui.set_min_height(total_h);
        ui.set_max_height(total_h);
        ui.spacing_mut().item_spacing.y = 0.0;

        keyboard::region(ui, Region::Playback, |ui| {
            if let PlaybackStatus::Error(err) = &playback.status {
                show_error_dock(
                    ui, playback, active, err, dock_w, total_h, compact_v4, actions,
                );
                return;
            }

            if compact_v4 {
                show_compact_single_row_dock(
                    ui, playback, active, settings, dock_w, total_h, actions,
                );
            } else {
                show_standard_two_row_dock(
                    ui, playback, active, settings, dock_w, total_h, actions,
                );
            }
        });
    });
}

fn with_playback_region(
    ui: &mut Ui,
    playback: &PlaybackSession,
    is_metadata: bool,
    width: f32,
    height: f32,
    add_contents: impl FnOnce(&mut Ui),
) {
    let region_label = if is_metadata {
        "再生バー"
    } else {
        "試聴バー"
    };
    let region_builder = UiBuilder::new()
        .accessibility_role(Role::Region)
        .accessibility_label(region_label);
    ui.allocate_ui_with_layout(vec2(width, height), Layout::top_down(Align::Min), |ui| {
        ui.set_width(width);
        ui.set_max_width(width);
        ui.set_min_height(height);
        ui.set_max_height(height);
        ui.scope_builder(region_builder, |ui| {
            ui.set_width(width);
            ui.set_max_width(width);
            ui.set_min_height(height);
            ui.set_max_height(height);
            // Discrete AccessKit status announcement (never updated on playhead ticks; §4.3).
            if let Some(msg) = playback.status_announcement() {
                let status_builder = UiBuilder::new()
                    .accessibility_role(Role::Status)
                    .accessibility_label(msg);
                ui.scope_builder(status_builder, |_| {});
            }
            add_contents(ui);
        });
    });
}

/// Width of the quiet format badge shown beside track names in Tag Edit simple playback (4 px grid).
const FORMAT_BADGE_WIDTH: f32 = 44.0;

/// Quiet 44×24 format badge (`WAV` / `MP3` / `OGG` / `FLAC`) for Tag Edit simple playback dock
/// (design §2.3 (2), exact 4 px grid for H2/B3, zero `p.signal` fill for A23).
fn dock_format_badge(ui: &mut Ui, format: AudioFormat) {
    let p = theme::palette(ui.ctx());
    let name = format.extension().to_uppercase();
    let (slot, resp) = ui.allocate_exact_size(
        vec2(FORMAT_BADGE_WIDTH, theme::CONTROL_HEIGHT),
        Sense::hover(),
    );
    let badge = Rect::from_center_size(slot.center(), vec2(FORMAT_BADGE_WIDTH, 24.0));
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("形式 {name}")));
    let painter = ui.painter();
    painter.rect_filled(badge, theme::RADIUS_CONTROL, p.bg_raised);
    theme::paint_badge_text(
        painter,
        badge.center(),
        Align2::CENTER_CENTER,
        &name,
        p.text_secondary,
    );
}

fn metadata_track_format(active: &ActivePlayback) -> Option<AudioFormat> {
    match active.context {
        ActivePlaybackContext::MetadataTrack { format, .. } => Some(format),
        _ => None,
    }
}

/// Error dock (`SC-19`): `danger` hairline + `✕` icon + plain-Japanese guidance + optional
/// `変換前を試聴` recovery button + close `[✕]`.
#[allow(clippy::too_many_arguments)]
fn show_error_dock(
    ui: &mut Ui,
    playback: &PlaybackSession,
    active: &ActivePlayback,
    err: &crate::error::ProcessingError,
    dock_w: f32,
    total_h: f32,
    compact_v4: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let is_metadata = !active.supports_ab_and_jumps();
    let right_margin = if compact_v4 || dock_w < 380.0 {
        theme::SPACE_1
    } else {
        theme::SPACE_3
    };
    // Clear the 3 px left warning rail in Tag Edit on compact/narrow widths (AC8b).
    let left_margin = if is_metadata && right_margin < theme::SPACE_2 {
        theme::SPACE_2
    } else {
        right_margin
    };
    let v_margin = ((total_h - theme::CONTROL_HEIGHT) * 0.5).max(0.0);

    let can_fallback_before = matches!(
        active.context,
        ActivePlaybackContext::ConvertCompleted { .. }
    ) && matches!(active.mode, PlaybackMode::AfterOutput(_));
    let close_label = if is_metadata {
        "再生を停止して閉じる"
    } else {
        "試聴を停止して閉じる"
    };
    let close_tip = if is_metadata {
        "再生を停止して閉じる (Esc)"
    } else {
        "試聴を停止して閉じる (Esc)"
    };
    let err_icon_label = if is_metadata {
        "再生エラー"
    } else {
        "試聴エラー"
    };

    let rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin {
            left: left_margin as i8,
            right: right_margin as i8,
            top: v_margin as i8,
            bottom: v_margin as i8,
        })
        .show(ui, |ui| {
            let full_inner_w = (dock_w - left_margin - right_margin).max(120.0);
            let inner_w = theme::round_down_grid(full_inner_w).max(120.0);
            ui.set_width(full_inner_w);
            ui.set_max_width(full_inner_w);
            ui.set_min_height(theme::CONTROL_HEIGHT);

            with_playback_region(
                ui,
                playback,
                is_metadata,
                inner_w,
                theme::CONTROL_HEIGHT,
                |ui| {
                    let fallback_label = if inner_w >= 460.0 {
                        "変換前を試聴"
                    } else {
                        "変換前"
                    };
                    let fallback_w = if can_fallback_before {
                        dock_action_button_width(ui, fallback_label, false) + theme::SPACE_1
                    } else {
                        0.0
                    };
                    let right_w = fallback_w + theme::CONTROL_HEIGHT + theme::SPACE_1;
                    let text_budget = (inner_w - 20.0 - theme::SPACE_2 - right_w).max(40.0);

                    ui.horizontal(|ui| {
                        ui.set_min_height(theme::CONTROL_HEIGHT);
                        ui.spacing_mut().item_spacing.x = theme::SPACE_1;

                        let (icon_r, icon_resp) = ui
                            .allocate_exact_size(vec2(16.0, theme::CONTROL_HEIGHT), Sense::hover());
                        paint_cross(ui, icon_r.center(), 5.5, p.danger);
                        icon_resp
                            .widget_info(|| WidgetInfo::labeled(Role::Image, true, err_icon_label));

                        let full_msg = err.reason_ja();
                        let short_msg =
                            truncate_to_width(ui, &full_msg, theme::font_small(), text_budget);
                        ui.allocate_ui_with_layout(
                            vec2(text_budget, theme::CONTROL_HEIGHT),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_width(text_budget);
                                ui.set_max_width(text_budget);
                                let lbl = ui.add(
                                    egui::Label::new(theme::text_small(short_msg, p.danger))
                                        .truncate()
                                        .show_tooltip_when_elided(false),
                                );
                                theme::hover_text(lbl, &full_msg);
                            },
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                            let close = icon_button_with_tooltip(
                                ui,
                                close_label,
                                close_tip,
                                true,
                                Sense::click(),
                                paint_close,
                            );
                            if close.clicked() {
                                actions.push(Action::Playback(PlaybackCommand::Stop));
                            }
                            if can_fallback_before {
                                let w = dock_action_button_width(ui, fallback_label, false);
                                let resp = dock_text_button(
                                    ui,
                                    fallback_label,
                                    "変換前（元の音）を試聴",
                                    w,
                                    true,
                                    None,
                                );
                                if theme::hover_text(resp, "元の WAV ファイルを試聴します")
                                    .clicked()
                                {
                                    actions.push(Action::Playback(PlaybackCommand::SetMode(
                                        PlaybackMode::Before,
                                    )));
                                }
                            }
                        });
                    });
                },
            );
        })
        .response
        .rect;

    theme::hline_hair(ui, rect.x_range(), rect.top(), p.danger);
}

/// Fixed 4 px-grid width for the playback dock volume / mute icon+text buttons (`[🔊 音量]` / `[🔊 消音]`, v3 §5.2, M4).
const VOLUME_BUTTON_WIDTH: f32 = 64.0;

/// Ultra-short `V4` (`480×373 pt`) single-row `40 pt` playback dock (design §2.3).
/// Exact 4 px grid budgets:
/// - Convert: `4 + Play(32) + 4 + 前(36) + 4 + 後(36/48) + 4 + 冒頭(44) + 4 + 末尾(44) + 4 + Seek + 4 + Time(44) + 4 + Vol(64) + 4 + Close(32) + 4 = 480 pt`.
/// - Tag Edit: `8 + Play(32) + 4 + Name(96) + 4 + Badge(44) + 4 + Seek(132) + 4 + Time(44) + 4 + Vol(64) + 4 + Close(32) + 4 = 480 pt`.
fn show_compact_single_row_dock(
    ui: &mut Ui,
    playback: &PlaybackSession,
    active: &ActivePlayback,
    settings: &Settings,
    dock_w: f32,
    total_h: f32,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let show_ab = active.supports_ab_and_jumps();
    let is_metadata = !show_ab;
    let meta_fmt = metadata_track_format(active);
    let left_margin = if is_metadata {
        theme::SPACE_2 // 8 pt clears the 3 px left warning rail in Tag Edit
    } else {
        theme::SPACE_1 // 4 pt
    };
    let right_margin = theme::SPACE_1; // 4
    let gap = theme::SPACE_1; // 4
    let full_inner_w = (dock_w - left_margin - right_margin).max(160.0);
    let inner_w = theme::round_down_grid(full_inner_w).max(160.0);
    let inner_h = (total_h - 2.0 * theme::SPACE_1).max(theme::CONTROL_HEIGHT);
    let multi_fmt = completed_output_formats(active).len() > 1;
    let ab_after_w = if multi_fmt { 48.0 } else { 36.0 };
    let ab_w = if show_ab {
        36.0 + gap + ab_after_w + gap
    } else {
        0.0
    };
    let jump_w = if show_ab {
        44.0 + gap + 44.0 + gap
    } else {
        0.0
    };
    let meta_name_w = if is_metadata && inner_w >= 360.0 {
        96.0
    } else {
        0.0
    };
    let meta_badge_w = if meta_fmt.is_some() && inner_w >= 260.0 {
        FORMAT_BADGE_WIDTH
    } else {
        0.0
    };
    let meta_extra = (if meta_name_w > 0.0 {
        meta_name_w + gap
    } else {
        0.0
    }) + (if meta_badge_w > 0.0 {
        meta_badge_w + gap
    } else {
        0.0
    });
    let show_time = inner_w >= 392.0;
    let time_w = if !show_time {
        0.0
    } else if active.duration_ms() >= 3_600_000 {
        56.0
    } else {
        44.0
    };
    let time_extra = if show_time { time_w + gap } else { 0.0 };
    let fixed_w = theme::CONTROL_HEIGHT // Play 32
        + gap
        + ab_w
        + jump_w
        + meta_extra
        + gap
        + time_extra
        + VOLUME_BUTTON_WIDTH // Vol 64 (`[🔊 音量]`)
        + gap
        + theme::CONTROL_HEIGHT; // Close 32
    let seek_w = theme::round_down_grid((inner_w - fixed_w).max(48.0));
    let close_label = if is_metadata {
        "再生を停止して閉じる"
    } else {
        "試聴を停止して閉じる"
    };
    let close_tip = if is_metadata {
        "再生を停止して閉じる (Esc)"
    } else {
        "試聴を停止して閉じる (Esc)"
    };

    let rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin {
            left: left_margin as i8,
            right: right_margin as i8,
            top: theme::SPACE_1 as i8,
            bottom: theme::SPACE_1 as i8,
        })
        .show(ui, |ui| {
            ui.set_width(full_inner_w);
            ui.set_max_width(full_inner_w);
            ui.set_min_height(inner_h);

            with_playback_region(ui, playback, is_metadata, inner_w, inner_h, |ui| {
                ui.horizontal(|ui| {
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = gap;

                    dock_play_pause_button(ui, playback, active, actions);

                    if show_ab {
                        ab_mode_segmented_switch(ui, active, settings, true, actions);
                        jump_buttons(ui, active, false, 44.0, actions);
                    } else {
                        if meta_name_w > 0.0 {
                            ui.allocate_ui_with_layout(
                                vec2(meta_name_w, theme::CONTROL_HEIGHT),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.set_width(meta_name_w);
                                    ui.set_max_width(meta_name_w);
                                    let short_name = middle_ellipsis_to_width(
                                        ui,
                                        &active.file_name,
                                        theme::font_emphasis(),
                                        meta_name_w,
                                    );
                                    let lbl = ui.add(
                                        egui::Label::new(theme::text_emphasis(
                                            short_name,
                                            p.text_primary,
                                        ))
                                        .truncate()
                                        .show_tooltip_when_elided(false),
                                    );
                                    theme::hover_text(lbl, &active.file_name);
                                },
                            );
                        }
                        if meta_badge_w > 0.0 {
                            if let Some(fmt) = meta_fmt {
                                dock_format_badge(ui, fmt);
                            }
                        }
                    }

                    silence_seek_bar(ui, playback, active, seek_w, actions);

                    if show_time {
                        time_readout(
                            ui,
                            &format_playback_time_ms(active.position_ms()),
                            time_w,
                            p.text_primary,
                            true,
                            true,
                        );
                    }

                    volume_popover_button(ui, playback, is_metadata, actions);

                    let close = icon_button_with_tooltip(
                        ui,
                        close_label,
                        close_tip,
                        true,
                        Sense::click(),
                        paint_close,
                    );
                    if close.clicked() {
                        actions.push(Action::Playback(PlaybackCommand::Stop));
                    }
                });
            });
        })
        .response
        .rect;

    theme::hline_hair(ui, rect.x_range(), rect.top(), p.line_control);
}

/// Standard 2-row `80 pt` playback dock (`4 + 32 + 8 + 32 + 4 = 80 pt`; design §2.3).
/// Adapts seamlessly across 4 width tiers (`>= 680`, `540..680`, `380..540`, `< 380`).
fn show_standard_two_row_dock(
    ui: &mut Ui,
    playback: &PlaybackSession,
    active: &ActivePlayback,
    settings: &Settings,
    dock_w: f32,
    total_h: f32,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let show_ab = active.supports_ab_and_jumps();
    let is_metadata = !show_ab;
    let meta_fmt = metadata_track_format(active);
    let ultra_narrow = dock_w < 420.0;
    let compact_ab = dock_w < 540.0;
    let inline_volume = dock_w >= 680.0;
    let icon_jumps = dock_w >= 600.0;
    let show_silence_note = dock_w >= 760.0;

    let right_margin = if ultra_narrow {
        theme::SPACE_1
    } else if compact_ab {
        theme::SPACE_2
    } else {
        theme::SPACE_3
    };
    let left_margin = if is_metadata && right_margin < theme::SPACE_2 {
        theme::SPACE_2
    } else {
        right_margin
    };
    let full_inner_w = (dock_w - left_margin - right_margin).max(160.0);
    let inner_w = theme::round_down_grid(full_inner_w).max(160.0);
    let inner_h = (total_h - 2.0 * theme::SPACE_1).max(theme::CONTROL_HEIGHT);
    let close_label = if is_metadata {
        "再生を停止して閉じる"
    } else {
        "試聴を停止して閉じる"
    };
    let close_tip = if is_metadata {
        "再生を停止して閉じる (Esc)"
    } else {
        "試聴を停止して閉じる (Esc)"
    };

    let rect = Frame::new()
        .fill(p.bg_surface)
        .inner_margin(Margin {
            left: left_margin as i8,
            right: right_margin as i8,
            top: theme::SPACE_1 as i8,
            bottom: theme::SPACE_1 as i8,
        })
        .show(ui, |ui| {
            ui.set_width(full_inner_w);
            ui.set_max_width(full_inner_w);
            ui.set_min_height(inner_h);

            with_playback_region(ui, playback, is_metadata, inner_w, inner_h, |ui| {
                ui.spacing_mut().item_spacing.y = theme::SPACE_2; // 8 pt between Row 1 and Row 2

                if ultra_narrow {
                    // Tier D (< 380 pt, e.g. V5/V7 while 320 pt foreground drawer is open):
                    // Convert Row 1: Play + [前|後] + [冒頭][末尾] + [✕]
                    // Tag Edit Row 1: Play + Track Name + [FMT] + [✕]
                    // Row 2: SeekBar + CurrentTime + [Vol Popover]
                    let gap = theme::SPACE_1;
                    ui.horizontal(|ui| {
                        ui.set_min_height(theme::CONTROL_HEIGHT);
                        ui.spacing_mut().item_spacing.x = gap;
                        dock_play_pause_button(ui, playback, active, actions);
                        if show_ab {
                            ab_mode_segmented_switch(ui, active, settings, true, actions);
                            jump_buttons(ui, active, false, 40.0, actions);
                        } else {
                            let badge_extra = if meta_fmt.is_some() {
                                FORMAT_BADGE_WIDTH + gap
                            } else {
                                0.0
                            };
                            let name_w =
                                (inner_w - theme::CONTROL_HEIGHT * 2.0 - gap * 2.0 - badge_extra)
                                    .max(40.0);
                            ui.allocate_ui_with_layout(
                                vec2(name_w, theme::CONTROL_HEIGHT),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.set_width(name_w);
                                    ui.set_max_width(name_w);
                                    let short_name = middle_ellipsis_to_width(
                                        ui,
                                        &active.file_name,
                                        theme::font_emphasis(),
                                        name_w,
                                    );
                                    let lbl = ui.add(
                                        egui::Label::new(theme::text_emphasis(
                                            short_name,
                                            p.text_primary,
                                        ))
                                        .truncate()
                                        .show_tooltip_when_elided(false),
                                    );
                                    theme::hover_text(lbl, &active.file_name);
                                },
                            );
                            if let Some(fmt) = meta_fmt {
                                dock_format_badge(ui, fmt);
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let close = icon_button_with_tooltip(
                                ui,
                                close_label,
                                close_tip,
                                true,
                                Sense::click(),
                                paint_close,
                            );
                            if close.clicked() {
                                actions.push(Action::Playback(PlaybackCommand::Stop));
                            }
                        });
                    });

                    ui.horizontal(|ui| {
                        ui.set_min_height(theme::CONTROL_HEIGHT);
                        ui.spacing_mut().item_spacing.x = gap;
                        let time_w = 48.0;
                        let seek_w = theme::round_down_grid(
                            (inner_w - time_w - VOLUME_BUTTON_WIDTH - 2.0 * gap).max(48.0),
                        );
                        silence_seek_bar(ui, playback, active, seek_w, actions);
                        time_readout(
                            ui,
                            &format_playback_time_ms(active.position_ms()),
                            time_w,
                            p.text_primary,
                            true,
                            true,
                        );
                        volume_popover_button(ui, playback, is_metadata, actions);
                    });
                    return;
                }

                // Tiers A / B / C (>= 380 pt):
                // Convert Row 1: [Play/Pause] [Track Name (+ optional silence summary)] ... [A/B] [冒頭][末尾] [Vol] [✕]
                // Tag Edit Row 1: [Play/Pause] [Track Name] [WAV/MP3/OGG/FLAC] ... [Vol] [✕]
                let group_gap = if inline_volume {
                    theme::SPACE_2
                } else {
                    theme::SPACE_1
                };
                let multi_fmt = completed_output_formats(active).len() > 1;
                let ab_total_w = if !show_ab {
                    0.0
                } else if compact_ab {
                    36.0 + theme::SPACE_1 + if multi_fmt { 48.0 } else { 36.0 }
                } else {
                    64.0 + theme::SPACE_1 + if multi_fmt { 112.0 } else { 64.0 }
                };
                let jump_btn_w = if icon_jumps { 68.0 } else { 44.0 };
                let jump_total_w = if show_ab {
                    jump_btn_w * 2.0 + theme::SPACE_1
                } else {
                    0.0
                };
                let vol_total_w = if inline_volume {
                    VOLUME_BUTTON_WIDTH + theme::SPACE_1 + 64.0
                } else {
                    VOLUME_BUTTON_WIDTH
                };
                let close_w = theme::CONTROL_HEIGHT;

                let right_total_w = ab_total_w
                    + if show_ab { group_gap } else { 0.0 }
                    + jump_total_w
                    + if show_ab { group_gap } else { 0.0 }
                    + vol_total_w
                    + group_gap
                    + close_w;
                let left_fixed_w = theme::CONTROL_HEIGHT + group_gap;
                let title_budget = (inner_w - left_fixed_w - right_total_w - group_gap).max(48.0);

                ui.horizontal(|ui| {
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = group_gap;

                    dock_play_pause_button(ui, playback, active, actions);

                    // Track title (+ format badge in Tag Edit, or factual silence/output note in Convert)
                    ui.allocate_ui_with_layout(
                        vec2(title_budget, theme::CONTROL_HEIGHT),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(title_budget);
                            ui.set_max_width(title_budget);
                            ui.spacing_mut().item_spacing.x = theme::SPACE_2;

                            if let Some(fmt) = meta_fmt {
                                let show_badge =
                                    title_budget >= FORMAT_BADGE_WIDTH + theme::SPACE_2 + 64.0;
                                let name_w = if show_badge {
                                    (title_budget - FORMAT_BADGE_WIDTH - theme::SPACE_2).max(64.0)
                                } else {
                                    title_budget
                                };
                                let short_name = middle_ellipsis_to_width(
                                    ui,
                                    &active.file_name,
                                    theme::font_emphasis(),
                                    name_w,
                                );
                                let lbl = ui.add(
                                    egui::Label::new(theme::text_emphasis(
                                        short_name,
                                        p.text_primary,
                                    ))
                                    .truncate()
                                    .show_tooltip_when_elided(false),
                                );
                                theme::hover_text(lbl, &active.file_name);
                                if show_badge {
                                    dock_format_badge(ui, fmt);
                                }
                            } else {
                                let note_opt = show_silence_note
                                    .then(|| dock_status_note_for(ui, active, settings))
                                    .flatten();

                                if let Some((full_note, short_note, note_color)) = note_opt {
                                    let full_w = theme::text_width(
                                        ui,
                                        theme::text_small(&full_note, note_color),
                                    )
                                    .ceil();
                                    let short_w = theme::text_width(
                                        ui,
                                        theme::text_small(&short_note, note_color),
                                    )
                                    .ceil();
                                    let chosen = if title_budget >= full_w + theme::SPACE_2 + 120.0
                                    {
                                        Some((full_note, full_w))
                                    } else if title_budget >= short_w + theme::SPACE_2 + 112.0 {
                                        Some((short_note, short_w))
                                    } else {
                                        None
                                    };
                                    if let Some((note_text, note_w)) = chosen {
                                        let name_w =
                                            (title_budget - note_w - theme::SPACE_2).max(80.0);
                                        let short_name = middle_ellipsis_to_width(
                                            ui,
                                            &active.file_name,
                                            theme::font_emphasis(),
                                            name_w,
                                        );
                                        let lbl = ui.add(
                                            egui::Label::new(theme::text_emphasis(
                                                short_name,
                                                p.text_primary,
                                            ))
                                            .truncate()
                                            .show_tooltip_when_elided(false),
                                        );
                                        theme::hover_text(lbl, &active.file_name);
                                        ui.add(
                                            egui::Label::new(theme::text_small(
                                                &note_text, note_color,
                                            ))
                                            .truncate()
                                            .show_tooltip_when_elided(false),
                                        );
                                    } else {
                                        let short_name = middle_ellipsis_to_width(
                                            ui,
                                            &active.file_name,
                                            theme::font_emphasis(),
                                            title_budget,
                                        );
                                        let lbl = ui.add(
                                            egui::Label::new(theme::text_emphasis(
                                                short_name,
                                                p.text_primary,
                                            ))
                                            .truncate()
                                            .show_tooltip_when_elided(false),
                                        );
                                        theme::hover_text(lbl, &active.file_name);
                                    }
                                } else {
                                    let short_name = middle_ellipsis_to_width(
                                        ui,
                                        &active.file_name,
                                        theme::font_emphasis(),
                                        title_budget,
                                    );
                                    let lbl = ui.add(
                                        egui::Label::new(theme::text_emphasis(
                                            short_name,
                                            p.text_primary,
                                        ))
                                        .truncate()
                                        .show_tooltip_when_elided(false),
                                    );
                                    theme::hover_text(lbl, &active.file_name);
                                }
                            }
                        },
                    );

                    // Right-side controls laid out in natural left-to-right Tab order inside an exact box
                    ui.allocate_ui_with_layout(
                        vec2(right_total_w, theme::CONTROL_HEIGHT),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(right_total_w);
                            ui.spacing_mut().item_spacing.x = group_gap;

                            if show_ab {
                                ab_mode_segmented_switch(ui, active, settings, compact_ab, actions);
                                jump_buttons(ui, active, icon_jumps, jump_btn_w, actions);
                            }

                            if inline_volume {
                                inline_volume_controls(ui, playback, is_metadata, actions);
                            } else {
                                volume_popover_button(ui, playback, is_metadata, actions);
                            }

                            let close = icon_button_with_tooltip(
                                ui,
                                close_label,
                                close_tip,
                                true,
                                Sense::click(),
                                paint_close,
                            );
                            if close.clicked() {
                                actions.push(Action::Playback(PlaybackCommand::Stop));
                            }
                        },
                    );
                });

                // Row 2: [0:00.5] [Silence-Zone Waveform Seek Bar] [4:11.0]
                let time_w = if active.duration_ms() >= 3_600_000 {
                    56.0
                } else {
                    44.0
                };
                let row2_gap = if compact_ab {
                    theme::SPACE_1
                } else {
                    theme::SPACE_2
                };
                let seek_w =
                    theme::round_down_grid((inner_w - 2.0 * time_w - 2.0 * row2_gap).max(64.0));
                let pos_str = format_playback_time_ms(active.position_ms());
                let dur_str = if active.sample_rate > 0 {
                    format_playback_time_ms(active.duration_ms())
                } else {
                    "0:00.0".to_owned()
                };

                ui.horizontal(|ui| {
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = row2_gap;

                    time_readout(ui, &pos_str, time_w, p.text_primary, false, compact_ab);
                    silence_seek_bar(ui, playback, active, seek_w, actions);
                    time_readout(ui, &dur_str, time_w, p.text_secondary, true, compact_ab);
                });
            });
        })
        .response
        .rect;

    theme::hline_hair(ui, rect.x_range(), rect.top(), p.line_control);
}

/// Play / Pause toggle button at the left edge of the dock (`32×32`, never `p.signal` fill).
fn dock_play_pause_button(
    ui: &mut Ui,
    playback: &PlaybackSession,
    active: &ActivePlayback,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let is_playing = playback.status == PlaybackStatus::Playing;
    let is_loading = playback.status == PlaybackStatus::Loading;
    let label = if is_playing {
        "一時停止"
    } else if is_loading {
        "読み込み中"
    } else {
        "再生"
    };
    let (rect, response) = ui.allocate_exact_size(
        vec2(theme::CONTROL_HEIGHT, theme::CONTROL_HEIGHT),
        Sense::click(),
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));

    let (fill, stroke, icon_color) = if is_playing {
        (
            p.bg_selected,
            Stroke::new(theme::STROKE_FOCUS, p.signal),
            p.signal,
        )
    } else if response.hovered() {
        (
            p.bg_raised,
            Stroke::new(theme::hair(ui.ctx()), p.signal),
            p.text_primary,
        )
    } else {
        (
            p.bg_raised,
            Stroke::new(theme::hair(ui.ctx()), p.line_control),
            p.text_primary,
        )
    };

    ui.painter().rect(
        rect,
        theme::RADIUS_CONTROL,
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );
    if is_playing {
        paint_pause(ui, rect.center(), icon_color);
    } else if is_loading {
        paint_loading_dots(ui, rect.center(), p.signal);
    } else {
        paint_play(ui, rect.center(), icon_color);
    }
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    let tip = format!(
        "{}：{} (P / Ctrl+Space)",
        active.file_name,
        if is_playing { "一時停止" } else { "再生" }
    );
    if theme::hover_text(response, tip).clicked() && !is_loading {
        actions.push(Action::Playback(PlaybackCommand::TogglePlayPause));
    }
}

/// `[変換前 | 変換後]` segmented radio group (`Role::RadioGroup`, `4 px` gap for `H9`,
/// `bg.selected` + 2 px `signal` stroke for active segment — NEVER `p.signal` fill!).
fn ab_mode_segmented_switch(
    ui: &mut Ui,
    active: &ActivePlayback,
    settings: &Settings,
    compact: bool,
    actions: &mut Vec<Action>,
) {
    let is_before = active.mode == PlaybackMode::Before;
    let can_after = active.can_select_after();
    let outputs = completed_output_formats(active);
    let multi_fmt = outputs.len() > 1;
    let selected_completed_fmt = match &active.context {
        ActivePlaybackContext::ConvertCompleted {
            selected_format, ..
        } => Some(*selected_format),
        _ => None,
    };

    let before_display = if compact { "前" } else { "変換前" };
    let after_display = if let Some(fmt) = selected_completed_fmt {
        if multi_fmt {
            if compact {
                "後".to_owned()
            } else {
                format!("変換後 ({})", fmt.extension().to_uppercase())
            }
        } else if compact {
            "後".to_owned()
        } else {
            "変換後".to_owned()
        }
    } else if compact {
        "後".to_owned()
    } else {
        "変換後".to_owned()
    };

    let before_a11y = "変換前（元の音）";
    let after_a11y = match selected_completed_fmt {
        Some(fmt) if can_after => {
            format!("変換後（出力ファイル・{}）", fmt.extension().to_uppercase())
        }
        _ => "変換後（無音調整後）".to_owned(),
    };

    let before_w = if compact { 36.0 } else { 64.0 };
    let after_w = if compact {
        if multi_fmt {
            48.0
        } else {
            36.0
        }
    } else if multi_fmt {
        112.0
    } else {
        64.0
    };

    let lossy_selected = settings.formats.contains(OutputFormatKind::Mp3)
        || settings.formats.contains(OutputFormatKind::Ogg);
    let after_tip = if !can_after {
        active
            .after_disabled_reason_ja()
            .unwrap_or("変換後の出力ファイルがありません")
    } else if matches!(active.context, ActivePlaybackContext::ConvertQueued { .. })
        && lossy_selected
    {
        VIRTUAL_PREVIEW_LOSSY_NOTE_JA
    } else if selected_completed_fmt.is_some() {
        "変換で出力された実ファイルを試聴します (B)"
    } else {
        "無音調整と自動フェードの結果を試聴します (B)"
    };

    let group = UiBuilder::new()
        .accessibility_role(Role::RadioGroup)
        .accessibility_label("試聴の切り替え");

    ui.scope_builder(group, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_1; // 4 px gap (H9)

            let before_resp = ab_radio_segment(
                ui,
                before_display,
                before_a11y,
                before_w,
                is_before,
                true,
                false,
                "元の WAV ファイルをそのまま試聴します (B)",
            );
            if before_resp.clicked() && !is_before {
                actions.push(Action::Playback(PlaybackCommand::SetMode(
                    PlaybackMode::Before,
                )));
            }

            let after_resp = ab_radio_segment(
                ui,
                &after_display,
                &after_a11y,
                after_w,
                !is_before && can_after,
                can_after,
                multi_fmt,
                after_tip,
            );
            if multi_fmt && can_after {
                if after_resp.clicked() && is_before {
                    if let Some(fmt) = selected_completed_fmt {
                        actions.push(Action::Playback(PlaybackCommand::SelectOutputFormat(fmt)));
                    }
                }
                egui::Popup::menu(&after_resp).show(|ui| {
                    ui.set_min_width(180.0);
                    for fmt in &outputs {
                        let is_selected = active.mode == PlaybackMode::AfterOutput(*fmt);
                        let lbl = if is_selected {
                            format!("変換後 ({})（選択中）", fmt.extension().to_uppercase())
                        } else {
                            format!("変換後 ({})", fmt.extension().to_uppercase())
                        };
                        if menu_item_button(ui, &lbl, true).clicked() {
                            actions
                                .push(Action::Playback(PlaybackCommand::SelectOutputFormat(*fmt)));
                            egui::Popup::close_all(ui.ctx());
                        }
                    }
                    theme::snap_popup_size(ui);
                });
            } else if after_resp.clicked() && is_before && can_after {
                let next_mode = match selected_completed_fmt {
                    Some(fmt) => PlaybackMode::AfterOutput(fmt),
                    None => PlaybackMode::AfterVirtual,
                };
                actions.push(Action::Playback(PlaybackCommand::SetMode(next_mode)));
            }

            // Standard WAI-ARIA RadioGroup Left/Right arrow switching when focused
            if can_after && (before_resp.has_focus() || after_resp.has_focus()) {
                let focused_id = if before_resp.has_focus() {
                    before_resp.id
                } else {
                    after_resp.id
                };
                let arrows = EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                };
                ui.memory_mut(|memory| memory.set_focus_lock_filter(focused_id, arrows));
                let switched = ui.input_mut(|input| {
                    input.consume_key(Modifiers::NONE, Key::ArrowLeft)
                        || input.consume_key(Modifiers::NONE, Key::ArrowRight)
                });
                if switched {
                    actions.push(Action::Playback(PlaybackCommand::ToggleBeforeAfter));
                    if before_resp.has_focus() {
                        after_resp.request_focus();
                    } else {
                        before_resp.request_focus();
                    }
                }
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn ab_radio_segment(
    ui: &mut Ui,
    display_text: &str,
    a11y_label: &str,
    width: f32,
    selected: bool,
    enabled: bool,
    has_dropdown: bool,
    tip: &str,
) -> Response {
    let p = theme::palette(ui.ctx());
    let width = theme::round_up_grid(width).max(theme::CONTROL_HEIGHT);
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
        response.widget_info(|| {
            WidgetInfo::selected(Role::RadioButton, ui.is_enabled(), selected, a11y_label)
        });
        describe(&response, tip);

        let (fill, stroke, text_color) = if !ui.is_enabled() {
            (
                p.bg_surface,
                Stroke::new(theme::hair(ui.ctx()), p.line_hair),
                p.text_disabled,
            )
        } else if selected {
            // Active emphasis: bg.selected + 2 px signal stroke (NEVER p.signal fill; A9/A20/A23)
            (
                p.bg_selected,
                Stroke::new(theme::STROKE_FOCUS, p.signal),
                p.text_primary,
            )
        } else if response.hovered() {
            (
                p.bg_raised,
                Stroke::new(theme::hair(ui.ctx()), p.signal),
                p.text_primary,
            )
        } else {
            (
                p.bg_raised,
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
        let font = theme::font_small();
        if has_dropdown {
            let caret_reserve = 14.0;
            let text_rect = Rect::from_min_max(
                pos2(rect.left() + 4.0, rect.top()),
                pos2(
                    (rect.right() - caret_reserve).max(rect.left() + 8.0),
                    rect.bottom(),
                ),
            );
            let clipped = painter.with_clip_rect(text_rect);
            clipped.text(
                text_rect.center() + vec2(0.0, 0.5),
                Align2::CENTER_CENTER,
                display_text,
                font,
                text_color,
            );
            paint_dropdown_caret(
                ui,
                pos2(rect.right() - 9.0, rect.center().y + 0.5),
                text_color,
            );
        } else {
            let clipped = painter.with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
            clipped.text(
                rect.center() + vec2(0.0, 0.5),
                Align2::CENTER_CENTER,
                display_text,
                font,
                text_color,
            );
        }
        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, tip)
    })
    .inner
}

/// `[冒頭]` and `[末尾]` 1-click jump buttons (with geometric icons on wider docks).
fn jump_buttons(
    ui: &mut Ui,
    active: &ActivePlayback,
    with_icons: bool,
    btn_width: f32,
    actions: &mut Vec<Action>,
) {
    let enabled = active.sample_rate > 0;
    let disabled_reason = (!enabled).then_some("曲の読み込みが完了すると移動できます");

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;

        let head = dock_jump_button(
            ui,
            "冒頭",
            "冒頭から試聴",
            btn_width,
            with_icons.then_some(JumpIcon::Head),
            enabled,
            disabled_reason,
            "冒頭（0:00.0）から試聴 ([)",
        );
        if head.clicked() {
            actions.push(Action::Playback(PlaybackCommand::JumpHead));
        }

        let tail = dock_jump_button(
            ui,
            "末尾",
            "末尾付近から試聴",
            btn_width,
            with_icons.then_some(JumpIcon::Tail),
            enabled,
            disabled_reason,
            "末尾の無音とフェード付近から試聴 (])",
        );
        if tail.clicked() {
            actions.push(Action::Playback(PlaybackCommand::JumpTail));
        }
    });
}

#[derive(Clone, Copy)]
enum JumpIcon {
    Head,
    Tail,
}

#[allow(clippy::too_many_arguments)]
fn dock_jump_button(
    ui: &mut Ui,
    display_text: &str,
    a11y_label: &str,
    width: f32,
    icon: Option<JumpIcon>,
    enabled: bool,
    disabled_reason: Option<&str>,
    tip: &str,
) -> Response {
    let p = theme::palette(ui.ctx());
    let width = theme::round_up_grid(width).max(theme::CONTROL_HEIGHT);
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), a11y_label));

        let (fill, border, fg) = if !ui.is_enabled() {
            (p.bg_surface, p.line_hair, p.text_disabled)
        } else if response.hovered() {
            (p.bg_overlay, p.signal, p.text_primary)
        } else {
            (p.bg_raised, p.line_control, p.text_primary)
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            Stroke::new(theme::hair(ui.ctx()), border),
            egui::StrokeKind::Inside,
        );

        let clipped = painter.with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
        if let Some(kind) = icon {
            let icon_center = pos2(rect.left() + 14.0, rect.center().y);
            match kind {
                JumpIcon::Head => paint_jump_head(ui, icon_center, fg),
                JumpIcon::Tail => paint_jump_tail(ui, icon_center, fg),
            }
            clipped.text(
                pos2(rect.left() + 26.0, rect.center().y + 0.5),
                Align2::LEFT_CENTER,
                display_text,
                theme::font_small(),
                fg,
            );
        } else {
            clipped.text(
                rect.center() + vec2(0.0, 0.5),
                Align2::CENTER_CENTER,
                display_text,
                theme::font_small(),
                fg,
            );
        }

        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }

        let effective_tip = if ui.is_enabled() {
            tip
        } else {
            disabled_reason.unwrap_or(tip)
        };
        describe(&response, effective_tip);
        theme::hover_text(response, effective_tip)
    })
    .inner
}

fn dock_action_button_width(ui: &Ui, text: &str, emphasis: bool) -> f32 {
    let font = if emphasis {
        theme::font_emphasis()
    } else {
        theme::font_small()
    };
    let w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
        .size()
        .x;
    theme::round_up_grid(w + theme::SPACE_4).max(theme::CONTROL_HEIGHT)
}

fn dock_text_button(
    ui: &mut Ui,
    display_text: &str,
    a11y_label: &str,
    width: f32,
    enabled: bool,
    disabled_reason: Option<&str>,
) -> Response {
    dock_jump_button(
        ui,
        display_text,
        a11y_label,
        width,
        None,
        enabled,
        disabled_reason,
        a11y_label,
    )
}

/// Inline `[Mute 32] [4] [Volume Slider 64]` used when `dock_w >= 680 pt`.
fn inline_volume_controls(
    ui: &mut Ui,
    playback: &PlaybackSession,
    is_metadata: bool,
    actions: &mut Vec<Action>,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
        mute_button(ui, playback, actions);
        volume_slider(ui, playback, is_metadata, 64.0, actions);
    });
}

/// Shared 64×32 neutral volume/mute icon+text button for the playback dock (v3 §5.2, A23, M4).
/// Always displays a visible Japanese text label alongside the speaker icon (never `Tone::Primary` fill).
fn dock_volume_labeled_button(
    ui: &mut Ui,
    display_text: &str,
    a11y_label: &str,
    tooltip: &str,
    active_border: bool,
    volume: f32,
    muted: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(
        vec2(VOLUME_BUTTON_WIDTH, theme::CONTROL_HEIGHT),
        Sense::click(),
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, a11y_label));
    let hovered = response.hovered();
    let (fill, border, text_color, icon_color) = if active_border {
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
    let galley = painter.layout_no_wrap(display_text.to_owned(), theme::font_body(), text_color);
    let content_w = 16.0 + theme::GAP_INLINE + galley.size().x;
    let start_x = rect.center().x - content_w * 0.5;
    paint_volume(
        ui,
        pos2(start_x + 8.0, rect.center().y),
        volume,
        muted,
        icon_color,
    );
    painter.galley(
        pos2(
            start_x + 16.0 + theme::GAP_INLINE,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_color,
    );
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    theme::hover_text(response, tooltip)
}

fn mute_button(ui: &mut Ui, playback: &PlaybackSession, actions: &mut Vec<Action>) {
    let (display_text, label) = if playback.muted {
        ("解除", "ミュート解除")
    } else {
        ("消音", "ミュート")
    };
    let pct = (playback.volume * 100.0).round() as u32;
    let tip = if playback.muted {
        format!("ミュートを解除 (M)（設定音量 {pct}%）")
    } else {
        format!("ミュートにする (M)（現在の音量 {pct}%）")
    };
    let resp = dock_volume_labeled_button(
        ui,
        display_text,
        label,
        &tip,
        playback.muted,
        playback.volume,
        playback.muted,
    );
    if resp.clicked() {
        actions.push(Action::Playback(PlaybackCommand::ToggleMute));
    }
}

/// Compact `64×32` volume button (`[🔊 音量]`) opening a 4 px-grid popover on narrower docks (`< 680 pt` / `V4`).
fn volume_popover_button(
    ui: &mut Ui,
    playback: &PlaybackSession,
    is_metadata: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let vol_noun = if is_metadata {
        "再生音量"
    } else {
        "試聴音量"
    };
    let pct = (playback.volume * 100.0).round() as u32;
    let tip = if playback.muted {
        format!("{vol_noun}：ミュート（{pct}%）")
    } else {
        format!("{vol_noun}：{pct}%")
    };
    let resp = dock_volume_labeled_button(
        ui,
        "音量",
        &format!("{vol_noun}を調整"),
        &tip,
        playback.muted,
        playback.volume,
        playback.muted,
    );

    egui::Popup::menu(&resp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                mute_button(ui, playback, actions);
                volume_slider(ui, playback, is_metadata, 112.0, actions);
                let readout = if playback.muted {
                    "0%".to_owned()
                } else {
                    format!("{pct}%")
                };
                time_readout(ui, &readout, 40.0, p.text_secondary, true, true);
            });
            theme::snap_popup_size(ui);
        });
}

/// Custom-painted slim `W × 32 pt` volume slider (`Role::Slider` `"試聴音量"` / `"再生音量"`, zero stroked rects).
fn volume_slider(
    ui: &mut Ui,
    playback: &PlaybackSession,
    is_metadata: bool,
    width: f32,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let vol_noun = if is_metadata {
        "再生音量"
    } else {
        "試聴音量"
    };
    let width = theme::round_up_grid(width).max(theme::CONTROL_HEIGHT);
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click_and_drag());
    let effective = playback.effective_gain();
    let pct = (effective * 100.0).round();

    response.widget_info(|| WidgetInfo::slider(true, f64::from(pct), vol_noun));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        let value_str = if playback.muted {
            format!("ミュート（{}%）", (playback.volume * 100.0).round() as u32)
        } else {
            format!("{}%", pct as u32)
        };
        node.set_value(value_str);
        node.set_description(format!(
            "ドラッグまたは上下左右キーで{vol_noun}を調整します"
        ));
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(100.0);
        node.set_numeric_value_step(5.0);
        node.add_action(AccessAction::SetValue);
        node.add_action(AccessAction::Increment);
        node.add_action(AccessAction::Decrement);
    });

    // Track geometry with 6 px horizontal inset so thumb stays inside bounds
    let inset = 6.0;
    let track_left = rect.left() + inset;
    let track_right = (rect.right() - inset).max(track_left + 1.0);
    let track_span = track_right - track_left;

    // Pointer click / drag
    if response.clicked() || response.dragged_by(egui::PointerButton::Primary) {
        if let Some(pos) = response.interact_pointer_pos() {
            let frac = ((pos.x - track_left) / track_span).clamp(0.0, 1.0);
            actions.push(Action::Playback(PlaybackCommand::SetVolume(frac)));
        }
    }

    // Keyboard Up/Down/Left/Right (+/-5%, Shift +/-10%; design §4.1)
    if response.has_focus() {
        let arrows = EventFilter {
            vertical_arrows: true,
            horizontal_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, arrows));
        let mut delta = 0.0_f32;
        ui.input_mut(|input| {
            for (mods, key, mult) in [
                (Modifiers::SHIFT, Key::ArrowUp, 2.0),
                (Modifiers::SHIFT, Key::ArrowRight, 2.0),
                (Modifiers::SHIFT, Key::ArrowDown, -2.0),
                (Modifiers::SHIFT, Key::ArrowLeft, -2.0),
                (Modifiers::NONE, Key::ArrowUp, 1.0),
                (Modifiers::NONE, Key::ArrowRight, 1.0),
                (Modifiers::NONE, Key::ArrowDown, -1.0),
                (Modifiers::NONE, Key::ArrowLeft, -1.0),
            ] {
                while input.consume_key(mods, key) {
                    delta += VOLUME_STEP * mult;
                }
            }
        });
        if delta.abs() > f32::EPSILON {
            actions.push(Action::Playback(PlaybackCommand::StepVolume(delta)));
            response.request_focus();
        }
    }

    // AccessKit SetValue / Increment / Decrement
    let (inc, dec, set_val) = ui.input(|input| {
        let set_val = input
            .accesskit_action_requests(response.id, AccessAction::SetValue)
            .filter_map(|req| match req.data {
                Some(egui::accesskit::ActionData::NumericValue(v)) => Some(v),
                _ => None,
            })
            .last();
        (
            input.num_accesskit_action_requests(response.id, AccessAction::Increment),
            input.num_accesskit_action_requests(response.id, AccessAction::Decrement),
            set_val,
        )
    });
    if let Some(v) = set_val {
        actions.push(Action::Playback(PlaybackCommand::SetVolume(
            (v as f32 / 100.0).clamp(0.0, 1.0),
        )));
    } else if inc != dec {
        let delta = (inc as f32 - dec as f32) * VOLUME_STEP;
        actions.push(Action::Playback(PlaybackCommand::StepVolume(delta)));
    }

    // Paint slim horizontal track + filled bar + crisp circular thumb (zero stroked rects -> H2 clean)
    let painter = ui.painter();
    let cy = rect.center().y;
    let rail = Rect::from_min_max(pos2(track_left, cy - 1.5), pos2(track_right, cy + 1.5));
    painter.rect_filled(rail, theme::RADIUS_NONE, p.line_hair);

    let thumb_x = track_left + track_span * effective;
    if thumb_x > track_left {
        let filled = Rect::from_min_max(pos2(track_left, cy - 1.5), pos2(thumb_x, cy + 1.5));
        painter.rect_filled(filled, theme::RADIUS_NONE, p.signal);
    }

    let thumb_radius = if response.hovered() || response.dragged() {
        5.5
    } else {
        4.5
    };
    let thumb_color = if playback.muted {
        p.line_control
    } else if response.hovered() || response.dragged() {
        p.signal
    } else {
        p.text_primary
    };
    painter.circle_filled(pos2(thumb_x, cy), thumb_radius, thumb_color);

    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    theme::hover_text(
        response,
        format!(
            "{vol_noun}：{}%（ドラッグまたは上下キーで調整）",
            pct as u32
        ),
    );
}

/// Tabular numeral timestamp label inside an exact fixed-width box (A12).
fn time_readout(
    ui: &mut Ui,
    text: &str,
    width: f32,
    color: Color32,
    right_align: bool,
    small: bool,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::hover());
    let font = if small {
        theme::font_num_small()
    } else {
        theme::font_num_table()
    };
    let (pos, align) = if right_align {
        (
            pos2(rect.right(), rect.center().y + 0.5),
            Align2::RIGHT_CENTER,
        )
    } else {
        (
            pos2(rect.left(), rect.center().y + 0.5),
            Align2::LEFT_CENTER,
        )
    };
    ui.painter().text(pos, align, text, font, color);
}

// ---------------------------------------------------------------------------
// Silence-Zone Visualized Waveform Seek Bar (design §2.4, A7, B3, H2)
// ---------------------------------------------------------------------------

/// Seek bar sharing the visual grammar of `labeled_silence_ruler`:
/// - `32 pt` hit target (`A7`), inner `20 pt` track (`bg.base`), zero stroked rects (`H2`)
/// - Dashed head/tail silence zones with minimum `4 pt` visible edge mark when silence > 0
/// - Cut-line ticks (`signal`) in `Before` mode showing where silence will be trimmed
/// - 160-bin waveform peak envelope (played = `signal`, unplayed = `line.control`),
///   dynamically projected with `cos²` fade curve in `AfterVirtual` mode
/// - Crisp `2×24 pt` `text.primary` playhead with `bg.surface` halo and `focus_ring_haloed`
fn silence_seek_bar(
    ui: &mut Ui,
    playback: &PlaybackSession,
    active: &ActivePlayback,
    width: f32,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let width = theme::round_down_grid(width).max(theme::CONTROL_HEIGHT);
    let enabled = active.sample_rate > 0 && active.total_frames > 0;
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), sense);

    let pos_ms = active.position_ms();
    let dur_ms = active.duration_ms();
    let spoken_value = format!(
        "{} / {}",
        format_spoken_time_ms(pos_ms),
        format_spoken_time_ms(dur_ms)
    );
    response.widget_info(|| WidgetInfo::slider(enabled, pos_ms as f64, "再生位置"));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_value(spoken_value);
        node.set_description(if enabled {
            "クリックやドラッグ、または左右キーで再生位置を移動します"
        } else {
            "曲を読み込み中です"
        });
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(dur_ms as f64);
        node.set_numeric_value_step(SEEK_STEP_MS as f64);
        if enabled {
            node.add_action(AccessAction::SetValue);
            node.add_action(AccessAction::Increment);
            node.add_action(AccessAction::Decrement);
        }
    });

    // Inner track rect (20 pt tall centered inside 32 pt hit area)
    let track = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 6.0),
        pos2(rect.right(), rect.bottom() - 6.0),
    );

    // Handle pointer click & drag (linear coordinate mapping preserves exact seek accuracy)
    if enabled && (response.clicked() || response.dragged_by(egui::PointerButton::Primary)) {
        if let Some(pos) = response.interact_pointer_pos() {
            let frac = ((pos.x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0);
            let target_frame = ((frac as f64) * (active.total_frames as f64)).round() as u64;
            actions.push(Action::Playback(PlaybackCommand::SeekFrame(
                target_frame.min(active.total_frames),
            )));
        }
    }

    // Handle keyboard navigation when focused (design §4.1: ←/→ ±2s, Shift ±10s, Home/End)
    if enabled && response.has_focus() {
        let arrows = EventFilter {
            horizontal_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, arrows));
        let mut seek_key_handled = false;
        ui.input_mut(|input| {
            if input.consume_key(Modifiers::NONE, Key::Home) {
                actions.push(Action::Playback(PlaybackCommand::SeekFrame(0)));
                seek_key_handled = true;
            } else if input.consume_key(Modifiers::NONE, Key::End) {
                actions.push(Action::Playback(PlaybackCommand::SeekFrame(
                    active.total_frames,
                )));
                seek_key_handled = true;
            } else {
                for (mods, key, delta) in [
                    (Modifiers::SHIFT, Key::ArrowRight, SEEK_STEP_COARSE_MS),
                    (Modifiers::SHIFT, Key::ArrowLeft, -SEEK_STEP_COARSE_MS),
                    (Modifiers::NONE, Key::ArrowRight, SEEK_STEP_MS),
                    (Modifiers::NONE, Key::ArrowLeft, -SEEK_STEP_MS),
                ] {
                    while input.consume_key(mods, key) {
                        actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(delta)));
                        seek_key_handled = true;
                    }
                }
            }
        });
        if seek_key_handled {
            response.request_focus();
        }
    }

    // Handle AccessKit SetValue / Increment / Decrement
    if enabled {
        let (inc, dec, set_ms) = ui.input(|input| {
            let set_ms = input
                .accesskit_action_requests(response.id, AccessAction::SetValue)
                .filter_map(|req| match req.data {
                    Some(egui::accesskit::ActionData::NumericValue(v)) => Some(v),
                    _ => None,
                })
                .last();
            (
                input.num_accesskit_action_requests(response.id, AccessAction::Increment),
                input.num_accesskit_action_requests(response.id, AccessAction::Decrement),
                set_ms,
            )
        });
        if let Some(target_ms) = set_ms {
            let ms_u64 = target_ms.max(0.0).round() as u64;
            let target_frame = frames_for_duration(ms_u64, u64::from(active.sample_rate));
            actions.push(Action::Playback(PlaybackCommand::SeekFrame(
                target_frame.min(active.total_frames),
            )));
        } else if inc != dec {
            let delta = (inc as i64 - dec as i64) * SEEK_STEP_MS;
            actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(delta)));
        }
    }

    // --- Paint ---
    let painter = ui.painter();
    let hair_w = theme::hair(ui.ctx());
    let mid_y = theme::snap_hairline(ui, track.center().y);
    let has_waveform = active.analysis.is_some();

    let progress = if active.total_frames > 0 {
        (active.position_frames as f32 / active.total_frames as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let playhead_x = track.left() + track.width() * progress;

    // 1–2. Analyzed WAV waveform container vs sleek borderless scrub track for MP3/OGG/FLAC/Tag Edit
    let (wav_mode, show_cut_markers) = match active.mode {
        PlaybackMode::Before => (Some(WavTimelineMode::Before), active.can_select_after()),
        PlaybackMode::AfterVirtual => (Some(WavTimelineMode::AfterVirtual), false),
        PlaybackMode::AfterOutput(_) => (Some(WavTimelineMode::Before), false),
    };
    if let (Some(summary), Some(tl_mode)) = (active.analysis.as_ref(), wav_mode) {
        // Flat track background + crisp 1 px hairline frame (zero stroked Shape::Rect -> H2 clean)
        painter.rect_filled(track, theme::RADIUS_ARTWORK, p.bg_base);
        theme::hline_hair(ui, track.x_range(), track.top(), p.line_hair);
        theme::hline_hair(ui, track.x_range(), track.bottom(), p.line_hair);
        theme::vline_hair(ui, track.left(), track.y_range(), p.line_hair);
        theme::vline_hair(ui, track.right(), track.y_range(), p.line_hair);
        paint_analyzed_waveform(
            ui,
            track,
            mid_y,
            playhead_x,
            summary,
            tl_mode,
            show_cut_markers,
        );
    } else {
        // Sleek 4 pt studio progress rail (zero empty container chrome for non-waveform tracks)
        let rail = Rect::from_min_max(
            pos2(track.left(), mid_y - 2.0),
            pos2(track.right(), mid_y + 2.0),
        );
        painter.rect_filled(rail, theme::RADIUS_ARTWORK, p.line_control);
        if playhead_x > rail.left() {
            let played = Rect::from_min_max(
                pos2(rail.left(), mid_y - 2.0),
                pos2(playhead_x.min(rail.right()), mid_y + 2.0),
            );
            painter.rect_filled(played, theme::RADIUS_ARTWORK, p.signal);
        }
    }

    // 3. Subtle pointer hover hairline preview
    if enabled && response.hovered() && !response.dragged() {
        if let Some(hover_pos) = response.hover_pos() {
            let hx = hover_pos.x.clamp(track.left(), track.right());
            let (hy_top, hy_bot) = if has_waveform {
                (track.top() + 1.0, track.bottom() - 1.0)
            } else {
                (mid_y - 7.0, mid_y + 7.0)
            };
            theme::vline_hair(ui, hx, egui::Rangef::new(hy_top, hy_bot), p.text_tertiary);
        }
    }

    // 4. Crisp playhead needle in text.primary with 1 px bg.surface halo
    if enabled || playback.status == PlaybackStatus::Playing {
        let head_x = playhead_x.clamp(track.left() + 1.0, track.right() - 1.0);
        let (head_top, head_bot) = if has_waveform {
            (rect.top() + 4.0, rect.bottom() - 4.0)
        } else {
            (rect.top() + 7.0, rect.bottom() - 7.0)
        };
        let halo_rect = Rect::from_min_max(
            pos2(head_x - 1.0 - hair_w, head_top),
            pos2(head_x + 1.0 + hair_w, head_bot),
        );
        painter.rect_filled(halo_rect, theme::RADIUS_NONE, p.bg_surface);
        let needle_rect =
            Rect::from_min_max(pos2(head_x - 1.0, head_top), pos2(head_x + 1.0, head_bot));
        painter.rect_filled(needle_rect, theme::RADIUS_NONE, p.text_primary);
    }

    if enabled && (response.hovered() || response.dragged()) {
        ui.ctx().set_cursor_icon(if response.dragged() {
            egui::CursorIcon::ResizeHorizontal
        } else {
            egui::CursorIcon::PointingHand
        });
    }

    // Focus ring with surface halo so it stays visible across signal waveform bars (§2.4)
    if response.has_focus() {
        theme::focus_ring_haloed(ui, rect, theme::RADIUS_CONTROL);
    }

    if enabled {
        theme::hover_text(
            response,
            "クリックまたはドラッグで再生位置を移動（左右キーで 2 秒移動）",
        );
    }
}

/// Paints dashed head/tail silence zones, optional cut markers (`Before`) or fade onset tick
/// (`AfterVirtual`), and 2 px filled vertical waveform bars (`H2`-clean: zero stroked rects).
fn paint_analyzed_waveform(
    ui: &Ui,
    track: Rect,
    mid_y: f32,
    playhead_x: f32,
    summary: &PlaybackAnalysisSummary,
    tl_mode: WavTimelineMode,
    can_after: bool,
) {
    let p = theme::palette(ui.ctx());
    let painter = ui.painter().with_clip_rect(track);
    let hair_w = theme::hair(ui.ctx());

    let total_frames = summary.total_frames_for(tl_mode);
    if total_frames == 0 {
        return;
    }

    let (head_frames, tail_frames) = summary.silence_zones_for(tl_mode);
    let span = track.width().max(1.0);
    let raw_head_x = track.left() + (head_frames as f32 / total_frames as f32) * span;
    let raw_tail_x = track.right() - (tail_frames as f32 / total_frames as f32) * span;

    // Guarantee at least 4 pt visible silence mark when silence > 0 ms (design §2.4)
    let vis_head_x = if head_frames > 0 {
        raw_head_x.max(track.left() + 4.0).min(track.right())
    } else {
        track.left()
    };
    let vis_tail_x = if tail_frames > 0 {
        raw_tail_x.min(track.right() - 4.0).max(vis_head_x)
    } else {
        track.right()
    };

    // A. Silence zones (bg.surface fill + dashed center line + crisp boundary hairlines)
    let edge_color = if tl_mode == WavTimelineMode::AfterVirtual {
        p.signal
    } else {
        p.line_control
    };
    for (x0, x1) in [(track.left(), vis_head_x), (vis_tail_x, track.right())] {
        if x1 - x0 >= 1.0 {
            let zone = Rect::from_x_y_ranges(x0..=x1, (track.top() + 1.0)..=(track.bottom() - 1.0));
            painter.rect_filled(zone, theme::RADIUS_NONE, p.bg_surface);
            painter.extend(Shape::dashed_line(
                &[pos2(x0, mid_y), pos2(x1, mid_y)],
                Stroke::new(hair_w, p.line_control),
                3.0,
                3.0,
            ));
        }
    }

    // B. 160-bin waveform peak envelope (2 px filled vertical bars, played = signal, unplayed = line.control).
    // On standard/narrow tracks (<= 640 pt) we downsample up to 160 bins at >= 3 px pitch; on
    // wide/FHD tracks (> 640 pt, e.g. V9 1920x1080) we linearly interpolate the 160-bin envelope
    // to maintain a uniform ~4 px studio pitch (2 px bar + 2 px breath) instead of wide comb gaps.
    let envelope = summary.envelope_for(tl_mode);
    let bar_w = 2.0_f32;
    let bar_count = if span > envelope.len() as f32 * 4.0 {
        ((span / 4.0).floor() as usize).clamp(envelope.len(), 400)
    } else {
        ((span / 3.0).floor() as usize).clamp(1, envelope.len())
    };
    let max_half_h = (track.height() * 0.5 - 2.0).max(3.0);

    for i in 0..bar_count {
        let bx = track.left() + (i as f32 + 0.5) * (span / bar_count as f32);
        // Skip interior bars inside pure silence zones so dashed silence line reads crisply
        if (head_frames > 0 && bx < vis_head_x - 1.0) || (tail_frames > 0 && bx > vis_tail_x + 1.0)
        {
            continue;
        }
        let peak_f = if bar_count <= envelope.len() {
            let bin_start = (i * envelope.len()) / bar_count;
            let bin_end = (((i + 1) * envelope.len()) / bar_count)
                .max(bin_start + 1)
                .min(envelope.len());
            f32::from(
                envelope[bin_start..bin_end]
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0),
            )
        } else {
            let pos = ((i as f32 + 0.5) / bar_count as f32) * (envelope.len() - 1) as f32;
            let lo = (pos.floor() as usize).min(envelope.len() - 1);
            let hi = (lo + 1).min(envelope.len() - 1);
            let frac = pos - lo as f32;
            f32::from(envelope[lo]) * (1.0 - frac) + f32::from(envelope[hi]) * frac
        };
        if peak_f < 0.5 && summary.is_all_silent() {
            continue;
        }
        // Perceptual curve (sqrt) makes quiet tails & cos² fade-outs clearly readable
        let norm = (peak_f / 255.0).sqrt();
        let half_h = (norm * max_half_h).max(1.5);
        let color = if bx <= playhead_x {
            p.signal
        } else {
            p.line_control
        };
        let bar_rect = Rect::from_min_max(
            pos2(bx - bar_w * 0.5, mid_y - half_h),
            pos2(bx + bar_w * 0.5, mid_y + half_h),
        );
        painter.rect_filled(bar_rect, theme::RADIUS_NONE, color);
    }

    // C. Boundary hairlines & cut-line / fade-onset ticks
    if head_frames > 0 {
        theme::vline_hair(
            ui,
            vis_head_x,
            egui::Rangef::new(track.top() + 1.0, track.bottom() - 1.0),
            edge_color,
        );
    }
    if tail_frames > 0 {
        theme::vline_hair(
            ui,
            vis_tail_x,
            egui::Rangef::new(track.top() + 1.0, track.bottom() - 1.0),
            edge_color,
        );
    }

    // Cut markers in Before mode when normalization is enabled (design §2.4)
    if tl_mode == WavTimelineMode::Before && can_after {
        for (has_zone, x) in [(head_frames > 0, vis_head_x), (tail_frames > 0, vis_tail_x)] {
            if has_zone {
                let top_tick = Rect::from_min_max(
                    pos2(x - 1.0, track.top() + 1.0),
                    pos2(x + 1.0, track.top() + 4.0),
                );
                let bot_tick = Rect::from_min_max(
                    pos2(x - 1.0, track.bottom() - 4.0),
                    pos2(x + 1.0, track.bottom() - 1.0),
                );
                painter.rect_filled(top_tick, theme::RADIUS_NONE, p.signal);
                painter.rect_filled(bot_tick, theme::RADIUS_NONE, p.signal);
            }
        }
    }

    // Auto-fade onset marker in AfterVirtual mode when auto fade-out is applied (design §2.4)
    if tl_mode == WavTimelineMode::AfterVirtual {
        if let Some((fade_start, _)) = summary.fade_range_after() {
            let fade_x = track.left() + (fade_start as f32 / total_frames as f32) * span;
            if fade_x > vis_head_x + 2.0 && fade_x < vis_tail_x - 2.0 {
                let top_tick = Rect::from_min_max(
                    pos2(fade_x - 1.0, track.top() + 1.0),
                    pos2(fade_x + 1.0, track.top() + 4.0),
                );
                painter.rect_filled(top_tick, theme::RADIUS_NONE, p.signal);
            }
        }
    }
}

/// Completed output formats attached to `active` (empty for queued / metadata tracks).
fn completed_output_formats(active: &ActivePlayback) -> Vec<OutputFormatKind> {
    match &active.context {
        ActivePlaybackContext::ConvertCompleted { outputs, .. } => {
            outputs.iter().map(|o| o.format).collect()
        }
        _ => Vec::new(),
    }
}

/// Optional factual summary note `(full, short, color)` shown beside the track name on wide docks.
fn dock_status_note_for(
    ui: &Ui,
    active: &ActivePlayback,
    settings: &Settings,
) -> Option<(String, String, Color32)> {
    let p = theme::palette(ui.ctx());
    if active
        .analysis
        .as_ref()
        .is_some_and(PlaybackAnalysisSummary::is_all_silent)
    {
        return Some((
            ALL_SILENT_NOTICE_JA.to_owned(),
            "無音のみ".to_owned(),
            p.warning_text,
        ));
    }
    match (&active.context, active.mode) {
        (ActivePlaybackContext::ConvertQueued { .. }, PlaybackMode::Before) => {
            let summary = active.analysis.as_ref()?;
            let sr = u64::from(summary.sample_rate.max(1));
            let head_ms = crate::audio::normalize::ms_for_frames(summary.detected_head_frames, sr);
            let tail_ms = crate::audio::normalize::ms_for_frames(summary.detected_tail_frames, sr);
            let full = format!("元 冒頭 {head_ms} ms ／ 末尾 {tail_ms} ms");
            let short = format!("元 {head_ms} / {tail_ms} ms");
            Some((full, short, p.text_tertiary))
        }
        (
            ActivePlaybackContext::ConvertQueued {
                normalize: Some(cfg),
                ..
            },
            PlaybackMode::AfterVirtual,
        ) => {
            let fade_applied = active.analysis.as_ref().is_some_and(|a| a.fade_out_applied);
            let lossy = settings.formats.contains(OutputFormatKind::Mp3)
                || settings.formats.contains(OutputFormatKind::Ogg);
            let mut full = format!("冒頭 {} ms ／ 末尾 {} ms", cfg.head_ms, cfg.tail_ms);
            let mut short = format!("{} / {} ms", cfg.head_ms, cfg.tail_ms);
            if fade_applied {
                full.push_str("（フェード適用）");
                short.push_str("＋フェード");
            } else if lossy {
                full.push_str("（無音とフェードの試聴）");
            }
            Some((full, short, p.text_secondary))
        }
        (ActivePlaybackContext::ConvertCompleted { .. }, PlaybackMode::Before) => {
            if let Some(summary) = active.analysis.as_ref() {
                let sr = u64::from(summary.sample_rate.max(1));
                let head_ms =
                    crate::audio::normalize::ms_for_frames(summary.detected_head_frames, sr);
                let tail_ms =
                    crate::audio::normalize::ms_for_frames(summary.detected_tail_frames, sr);
                let full = format!("元 冒頭 {head_ms} ms ／ 末尾 {tail_ms} ms");
                let short = format!("元 {head_ms} / {tail_ms} ms");
                Some((full, short, p.text_tertiary))
            } else {
                Some((
                    "元の WAV".to_owned(),
                    "元の WAV".to_owned(),
                    p.text_tertiary,
                ))
            }
        }
        (ActivePlaybackContext::ConvertCompleted { .. }, PlaybackMode::AfterOutput(fmt)) => {
            let label = format!("実出力（{}）", fmt.extension().to_uppercase());
            Some((label.clone(), label, p.text_secondary))
        }
        _ => None,
    }
}
