//! Convert settings panel (left pane >= 900 pt, foreground drawer < 900 pt),
//! compact 2-row narrow settings bar, TagAdjust summary bar, labeled silence ruler,
//! 2×2 format cards, and detail settings panel (`docs/ARCHITECTURE.md` §11 & §29).
//!
//! Widgets write straight into [`Settings`], whose types clamp every value.

use egui::accesskit::{Action as AccessAction, Role, Toggled};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    pos2, vec2, Align, Align2, Color32, EventFilter, Frame, Key, Layout, Margin, Modifiers, Rect,
    Response, RichText, Sense, Shape, Stroke, Ui, UiBuilder, WidgetInfo,
};

use super::metadata_inspector::{id3v2_policy_label, wav_tag_policy_label};
use super::queue::{
    button, button_width, describe, icon_button, icon_text_button_width, icon_text_toggle_button,
    paint_chevron, paint_close, paint_gear, paint_info, paint_warning, toggle_button, Tone,
};
use super::theme;
use super::{Action, ConvertViewMode, Run};
use crate::audio::mp3::{Mp3CbrKbps, Mp3VbrQuality};
use crate::metadata::model::{Id3v2VersionPolicy, OggMetadataMode, WavTagPolicy};
use crate::pipeline::{OggQuality, OutputFormatKind};
use crate::session::{FadeOut, FormatSet, Mp3Mode, Session, Settings, SilenceMs};

/// Four output formats with 1-line always-visible purpose copy (v2 §2.4, AC6, AC12).
pub(super) const FORMATS: [(OutputFormatKind, &str, &str); 4] = [
    (OutputFormatKind::Wav, "WAV", "無劣化・編集用のまま"),
    (OutputFormatKind::Mp3, "MP3", "広く再生できる圧縮"),
    (OutputFormatKind::Ogg, "OGG", "容量を抑える圧縮"),
    (OutputFormatKind::Flac, "FLAC", "無劣化で容量を圧縮"),
];

/// Value-explicit silence quick chips replacing the old dropdown (v2 §2.3, AC14).
pub(super) const SILENCE_CHIPS: [(u32, u32, &str, &str, &str); 3] = [
    (
        250,
        500,
        "短め 250/500",
        "短め 250/500",
        "冒頭 250 ms、末尾 500 ms に設定",
    ),
    (
        500,
        1000,
        "標準 500/1000",
        "標準 500/1000",
        "冒頭 500 ms、末尾 1000 ms に設定",
    ),
    (
        1000,
        2000,
        "ゆったり 1000/2000",
        "長め 1000/2000",
        "冒頭 1000 ms、末尾 2000 ms に設定",
    ),
];

/// Top-of-panel purpose quick presets (v2 §2.2 #3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuickPurpose {
    StandardWav,
    DeliveryMaster,
    LightOgg,
}

impl QuickPurpose {
    pub(super) const ALL: [Self; 3] = [Self::StandardWav, Self::DeliveryMaster, Self::LightOgg];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::StandardWav => "標準 (WAV)",
            Self::DeliveryMaster => "配信マスター",
            Self::LightOgg => "軽量 OGG",
        }
    }

    pub(super) const fn description(self) -> &'static str {
        match self {
            Self::StandardWav => {
                "WAV のまま前後の無音をそろえる標準設定（冒頭 500 ms、末尾 1000 ms）"
            }
            Self::DeliveryMaster => {
                "WAV、MP3 320 kbps、FLAC をまとめて作成（冒頭 500 ms、末尾 1000 ms）"
            }
            Self::LightOgg => "容量を抑えた軽量 OGG 出力（タグなし、冒頭 500 ms、末尾 1000 ms）",
        }
    }

    pub(super) fn matches(self, s: &Settings) -> bool {
        let std_silence = s.normalize_enabled
            && s.head_ms.get() == 500
            && s.tail_ms.get() == 1000
            && s.fade_out.is_none();
        match self {
            Self::StandardWav => {
                std_silence
                    && s.formats == FormatSet::only(OutputFormatKind::Wav)
                    && s.append_suffix
                    && s.copy_metadata
                    && !s.keep_c2pa
                    && s.metadata_options.wav_tag_policy == WavTagPolicy::Id3AndListInfoSync
                    && s.metadata_options.id3v2_version == Id3v2VersionPolicy::Preserve
            }
            Self::DeliveryMaster => {
                let want = FormatSet::only(OutputFormatKind::Wav)
                    .with(OutputFormatKind::Mp3)
                    .with(OutputFormatKind::Flac);
                std_silence
                    && s.formats == want
                    && s.mp3_mode == Mp3Mode::Cbr
                    && s.mp3_kbps == Mp3CbrKbps::Kbps320
                    && s.append_suffix
                    && s.copy_metadata
                    && !s.keep_c2pa
                    && s.metadata_options.wav_tag_policy == WavTagPolicy::Id3AndListInfoSync
                    && s.metadata_options.id3v2_version == Id3v2VersionPolicy::Preserve
            }
            Self::LightOgg => {
                std_silence
                    && s.formats == FormatSet::only(OutputFormatKind::Ogg)
                    && s.ogg_quality.value() == 3
                    && !s.ogg_mono
                    && s.metadata_options.ogg_metadata_mode == OggMetadataMode::None
                    && s.append_suffix
                    && !s.keep_c2pa
            }
        }
    }
}

const OGG_QUALITIES: [(u8, &str); 3] = [
    (1, "容量優先（q1）"),
    (3, "バランス（q3、推奨）"),
    (5, "音質優先（q5）"),
];

/// Joins selected output formats with `、` (satisfies C8 without middot chains).
pub(super) fn format_list_label(formats: FormatSet) -> String {
    formats
        .iter()
        .map(|k| match k {
            OutputFormatKind::Wav => "WAV",
            OutputFormatKind::Mp3 => "MP3",
            OutputFormatKind::Ogg => "OGG",
            OutputFormatKind::Flac => "FLAC",
        })
        .collect::<Vec<_>>()
        .join("、")
}

/// Splits the live output filename example into `(stem, protected_suffix)` so ellipsis
/// shortens only the filename stem while keeping `.nomayeah.ext` and `（ほか N 形式）` readable.
fn example_output_filename_parts(session: &Session, settings: &Settings) -> (String, String) {
    let (base_stem, same_as_input) = session
        .preview_output_stem(settings)
        .unwrap_or_else(|| ("song".to_owned(), true));
    let first_fmt = settings
        .formats
        .iter()
        .next()
        .unwrap_or(OutputFormatKind::Wav);
    let ext = first_fmt.extension();
    let mut suffix = if settings.append_suffix {
        format!(".nomayeah.{ext}")
    } else if first_fmt == OutputFormatKind::Wav && settings.output_dir.is_none() && same_as_input {
        format!(" (2).{ext}")
    } else {
        format!(".{ext}")
    };
    let count = settings.formats.iter().count();
    if count > 1 {
        suffix.push_str(&format!("（ほか {} 形式）", count - 1));
    }
    (base_stem, suffix)
}

/// Plain-Japanese summary of the silence normalization settings (used in `SC-11` / `SC-12` read-only cards).
pub(super) fn silence_summary_text(settings: &Settings) -> String {
    if !settings.normalize_enabled {
        return "オフ（無音はそのまま）".to_owned();
    }
    let mut text = format!(
        "冒頭 {} ms、末尾 {} ms",
        settings.head_ms.get(),
        settings.tail_ms.get()
    );
    if settings.fade_out.is_some() {
        text.push_str("（自動フェードアウトあり）");
    }
    text
}

/// Plain-Japanese summary of the selected output formats with codec options.
pub(super) fn format_detail_summary_text(settings: &Settings) -> String {
    let mut parts = Vec::new();
    for kind in settings.formats.iter() {
        match kind {
            OutputFormatKind::Wav => parts.push("WAV".to_owned()),
            OutputFormatKind::Mp3 => {
                let detail = match settings.mp3_mode {
                    Mp3Mode::Cbr => format!("MP3（CBR {} kbps）", settings.mp3_kbps.as_kbps()),
                    Mp3Mode::Vbr => format!("MP3（VBR q{}）", settings.mp3_vbr_quality.value()),
                };
                parts.push(detail);
            }
            OutputFormatKind::Ogg => {
                let mono = if settings.ogg_mono {
                    "、モノラル"
                } else {
                    ""
                };
                parts.push(format!("OGG（q{}{mono}）", settings.ogg_quality.value()));
            }
            OutputFormatKind::Flac => parts.push("FLAC".to_owned()),
        }
    }
    parts.join("、")
}

/// Concise summary of detail settings for `SC-11` / `SC-12` read-only cards (C8-compliant).
pub(super) fn advanced_summary_text(settings: &Settings) -> String {
    let mut parts = Vec::new();
    parts.push(if settings.append_suffix {
        "出力名に .nomayeah を付与"
    } else {
        ".nomayeah なし"
    });
    parts.push(if settings.keep_c2pa {
        "C2PA を保持"
    } else {
        "C2PA を自動除去"
    });
    if settings.formats.contains(OutputFormatKind::Ogg) {
        parts.push(match settings.metadata_options.ogg_metadata_mode {
            OggMetadataMode::None => "OGG タグなし",
            OggMetadataMode::TextOnly => "OGG テキストタグ",
            OggMetadataMode::Full => "OGG タグと画像",
        });
    }
    parts.join(" ／ ")
}

/// Read-only "変換中の設定" summary replacing disabled interactive settings controls while
/// Planning, Running, or Stopping (v2 §2.5, AC9).
fn show_running_settings_summary(
    ui: &mut Ui,
    session: &Session,
    active_settings: &Settings,
    run: Run,
    narrow_drawer_open: Option<&mut bool>,
) {
    let p = theme::palette(ui.ctx());
    let in_drawer = narrow_drawer_open.is_some();
    if let Some(open) = narrow_drawer_open {
        ui.horizontal(|ui| {
            ui.label(theme::text_heading("変換中の設定", p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, "変換設定を閉じる", true, paint_close).clicked() {
                    *open = false;
                }
            });
        });
        compact_divider(ui);
    }

    ui.spacing_mut().scroll = theme::scroll_style();
    let area = egui::ScrollArea::vertical()
        .id_salt("convert-running-summary-scroll")
        .auto_shrink([false, false]);
    theme::show_following_focus(area, ui, |ui| {
        let inner_w = theme::round_down_grid(ui.available_width()).max(200.0);
        ui.set_width(inner_w);
        ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;

        let accent = if run == Run::Stopping {
            p.warning
        } else {
            p.signal
        };
        let card_rect = Frame::new()
            .fill(p.bg_raised)
            .corner_radius(theme::RADIUS_CONTROL)
            .inner_margin(Margin {
                left: theme::SPACE_3 as i8,
                right: theme::SPACE_3 as i8,
                top: theme::SPACE_2 as i8,
                bottom: theme::SPACE_2 as i8,
            })
            .show(ui, |ui| {
                ui.set_width((inner_w - theme::SPACE_6).max(120.0));
                ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
                if !in_drawer {
                    ui.label(theme::text_emphasis("変換中の設定", p.text_primary));
                }
                small(
                    ui,
                    "変換が終わるか停止するまで設定は変更できません。",
                    p.text_secondary,
                );
            })
            .response
            .rect;
        ui.painter().rect_filled(
            Rect::from_min_max(
                card_rect.left_top(),
                pos2(card_rect.left() + 3.0, card_rect.bottom()),
            ),
            theme::RADIUS_NONE,
            accent,
        );

        readonly_summary_item(ui, "無音正規化", &silence_summary_text(active_settings));
        readonly_summary_item(ui, "出力形式", &format_detail_summary_text(active_settings));

        let dest_text = match &active_settings.output_dir {
            Some(dir) => dir.to_string_lossy().into_owned(),
            None => "入力と同じフォルダー".to_owned(),
        };
        let dest_short = super::confirm::middle_ellipsis_to_width(
            ui,
            &dest_text,
            theme::font_body(),
            inner_w.max(120.0),
        );
        let dest_tip = if active_settings.output_dir.is_some() {
            dest_text
        } else {
            super::queue::default_destination_tooltip(session)
        };
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
            ui.label(theme::text_small("出力先フォルダー", p.text_tertiary));
            theme::hover_text(
                ui.label(theme::text_body(dest_short, p.text_primary)),
                dest_tip,
            );
        });

        readonly_summary_item(ui, "詳細設定", &advanced_summary_text(active_settings));
        if active_settings.formats.contains(OutputFormatKind::Wav) {
            readonly_summary_item(
                ui,
                "WAV タグ書き込み方式",
                wav_tag_policy_label(active_settings.metadata_options.wav_tag_policy),
            );
        }
        if active_settings.formats.contains(OutputFormatKind::Wav)
            || active_settings.formats.contains(OutputFormatKind::Mp3)
        {
            readonly_summary_item(
                ui,
                "ID3v2 バージョン",
                id3v2_policy_label(active_settings.metadata_options.id3v2_version),
            );
        }
    });
}

fn readonly_summary_item(ui: &mut Ui, label: &str, value: &str) {
    let p = theme::palette(ui.ctx());
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        ui.label(theme::text_small(label, p.text_tertiary));
        ui.add(egui::Label::new(theme::text_body_wrap(value, p.text_primary)).wrap());
    });
}

/// Left-hand Conversion Settings Panel (>= 900 pt docked pane, < 900 pt foreground drawer; v2 §2.1–§2.4).
/// Sized so all 5 sections fit in `1120×760 @ 100%` without vertical scrolling while remaining
/// safely scrollable on shorter heights (e.g. `1120×760 @ 115%`).
/// While Planning / Running / Stopping (`SC-12`), replaces all disabled interactive controls with
/// a clean read-only 「変換中の設定」 summary card (v2 §2.5, AC9).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_convert_settings_panel(
    ui: &mut Ui,
    session: &Session,
    settings: &mut Settings,
    run: Run,
    advanced_open: &mut bool,
    narrow_drawer_open: Option<&mut bool>,
    format_guard_hint: &mut bool,
    actions: &mut Vec<Action>,
) {
    if run.locked() {
        *format_guard_hint = false;
        let active = session.active_settings(settings);
        show_running_settings_summary(ui, session, active, run, narrow_drawer_open);
        return;
    }
    if !settings.formats.is_single() {
        *format_guard_hint = false;
    }

    let p = theme::palette(ui.ctx());
    let locked = false;

    if let Some(open) = narrow_drawer_open {
        ui.horizontal(|ui| {
            ui.label(theme::text_heading("変換設定", p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, "変換設定を閉じる", true, paint_close).clicked() {
                    *open = false;
                }
            });
        });
        section_divider(ui);
    }

    ui.spacing_mut().scroll = theme::scroll_style();
    let area = egui::ScrollArea::vertical()
        .id_salt("convert-settings-panel-scroll")
        .auto_shrink([false, false]);
    theme::show_following_focus(area, ui, |ui| {
        let inner_w = theme::round_down_grid(ui.available_width()).max(200.0);
        ui.set_width(inner_w);
        // Zero implicit vertical spacing so every gap obeys the v3 semantic hierarchy:
        // GAP_INLINE (4) < GAP_RELATED (8) < GAP_GROUP (16) < GAP_SECTION (24).
        ui.spacing_mut().item_spacing.y = 0.0;

        // 1. Purpose quick presets ("用途から選ぶ", v3 §3.3 — duplicate summary line removed)
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_HEIGHT);
            ui.label(theme::text_emphasis("用途から選ぶ", p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let manage = button(ui, "管理…", Tone::Neutral, !locked);
                ui.ctx().accesskit_node_builder(manage.id, |node| {
                    node.set_label("プリセットの登録・管理");
                });
                describe(&manage, "プリセットの登録、削除、一覧を開きます");
                if manage.clicked() {
                    actions.push(Action::OpenPresetModal);
                }
            });
        });
        ui.add_space(theme::GAP_RELATED);

        let chip_gap = theme::GAP_RELATED;
        let (w1, w2, w3) = split_three_widths_grid(inner_w, chip_gap, [28, 32, 40]);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = chip_gap;
            for (purpose, width) in QuickPurpose::ALL.into_iter().zip([w1, w2, w3]) {
                let active = purpose.matches(settings);
                let resp = sized_chip_button(
                    ui,
                    purpose.label(),
                    purpose.label(),
                    purpose.description(),
                    width,
                    active,
                    !locked,
                );
                if resp.clicked() {
                    actions.push(Action::ApplyQuickPurpose(purpose));
                }
            }
        });

        section_divider(ui);

        // 2. Silence normalization block (v3 §3.3 & §4.3: unified 44 pt checkbox+description,
        //    no full-width parentheses, no duplicate values under the ruler)
        silence_toggle_header(ui, &mut settings.normalize_enabled, !locked, inner_w);
        ui.add_space(theme::GAP_RELATED);

        // 3-zone labeled silence preview ruler (52 pt normally, 68 pt when > 2000 ms)
        labeled_silence_ruler(ui, settings, !locked, inner_w);
        ui.add_space(theme::GAP_RELATED);

        // Direct head / tail numeric inputs
        let norm_enabled = !locked && settings.normalize_enabled;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
            let lbl_color = if norm_enabled {
                p.text_secondary
            } else {
                p.text_disabled
            };
            ui.label(theme::text_body("冒頭", lbl_color));
            let _ =
                silence_inline_input(ui, "冒頭の無音 (ms)", &mut settings.head_ms, norm_enabled);
            ui.label(theme::text_small("ms", p.text_tertiary));
            ui.add_space(theme::GAP_GROUP - theme::GAP_INLINE);
            ui.label(theme::text_body("末尾", lbl_color));
            let _ =
                silence_inline_input(ui, "末尾の無音 (ms)", &mut settings.tail_ms, norm_enabled);
            ui.label(theme::text_small("ms", p.text_tertiary));
        });
        ui.add_space(theme::GAP_RELATED);

        // Value-explicit silence quick chips (v2 §2.3, AC14; weights [28, 32, 40] keep all three
        // full labels unclipped on V5, and measure with the exact paint font `font_small` so
        // scrollbar-narrowed states cleanly fall back to `short_label` without clipping).
        let (sw1, sw2, sw3) = split_three_widths_grid(inner_w, chip_gap, [28, 32, 40]);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = chip_gap;
            for ((head, tail, full_label, short_label, desc), width) in
                SILENCE_CHIPS.into_iter().zip([sw1, sw2, sw3])
            {
                let active = settings.normalize_enabled
                    && settings.head_ms.get() == head
                    && settings.tail_ms.get() == tail;
                let text_w = ui
                    .painter()
                    .layout_no_wrap(
                        full_label.to_owned(),
                        theme::font_small(),
                        Color32::PLACEHOLDER,
                    )
                    .size()
                    .x;
                let shown = if text_w + 8.0 <= width {
                    full_label
                } else {
                    short_label
                };
                let chip_tip = if norm_enabled {
                    desc
                } else {
                    "無音正規化がオフのため変更できません"
                };
                let resp =
                    sized_chip_button(ui, shown, full_label, chip_tip, width, active, norm_enabled);
                if resp.clicked() {
                    settings.head_ms = SilenceMs::new(head);
                    settings.tail_ms = SilenceMs::new(tail);
                }
            }
        });

        section_divider(ui);

        // 3. 2×2 Output Format Cards (each 52 pt tall, 8 pt gap; v3 §3.3 & §4.3)
        let fmt_title = "出力する形式";
        let fmt_sub = "複数選べます";
        let measure_small = |s: &str| {
            ui.painter()
                .layout_no_wrap(s.to_owned(), theme::font_small(), Color32::PLACEHOLDER)
                .size()
                .x
        };
        let title_w = ui
            .painter()
            .layout_no_wrap(
                fmt_title.to_owned(),
                theme::font_emphasis(),
                Color32::PLACEHOLDER,
            )
            .size()
            .x;
        let sub_w = measure_small(fmt_sub);
        let hint = if settings.formats.is_single() {
            let left_w = title_w + theme::GAP_RELATED + sub_w;
            if left_w + theme::GAP_RELATED + measure_small("他を選ぶと外せます") <= inner_w
            {
                Some("他を選ぶと外せます")
            } else if left_w + theme::GAP_RELATED + measure_small("1 つ以上必要") <= inner_w {
                Some("1 つ以上必要")
            } else {
                None
            }
        } else {
            None
        };
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = theme::LINE_HEIGHT_BODY;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                ui.label(theme::text_emphasis(fmt_title, p.text_primary));
                ui.label(theme::text_small(fmt_sub, p.text_tertiary));
                if let Some(hint_text) = hint {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::text_small(hint_text, p.text_tertiary));
                    });
                }
            });
        });
        ui.add_space(theme::GAP_RELATED);

        let card_gap = theme::GAP_RELATED;
        let card_w = theme::round_down_grid((inner_w - card_gap) / 2.0).max(96.0);
        for (row_idx, row_pair) in FORMATS.as_chunks::<2>().0.iter().enumerate() {
            if row_idx > 0 {
                ui.add_space(card_gap);
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = card_gap;
                for &(kind, label, purpose) in row_pair {
                    let mut checked = settings.formats.contains(kind);
                    let last = checked && settings.formats.is_single();
                    let resp = format_card_toggle(
                        ui,
                        label,
                        purpose,
                        &mut checked,
                        !locked,
                        !last,
                        card_w,
                    );
                    if resp.changed() {
                        settings.formats = if checked {
                            settings.formats.with(kind)
                        } else {
                            settings.formats.without(kind)
                        };
                        *format_guard_hint = false;
                    } else if resp.clicked() && last {
                        *format_guard_hint = true;
                    }
                }
            });
        }
        if *format_guard_hint && settings.formats.is_single() {
            ui.add_space(theme::GAP_INLINE);
            show_format_guard_hint(ui);
        }

        section_divider(ui);

        // 4. Consolidated Output Folder & Detail Settings (v3 §3.3, §10 #3:
        //    Row 1: heading `出力先と詳細` + `詳細設定…` (gear icon+text).
        //    Row 2: full-width folder path (readable without heavy truncation).
        //    Row 3: inline `入力と同じに戻す` (when custom) + `変更…` (zero vertical jump on custom dir).
        let adv_btn_label = "詳細設定…";
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_HEIGHT);
            ui.label(theme::text_emphasis("出力先と詳細", p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                let adv_resp =
                    icon_text_toggle_button(ui, adv_btn_label, *advanced_open, true, paint_gear);
                ui.ctx().accesskit_node_builder(adv_resp.id, |node| {
                    node.set_label("詳細設定…");
                    node.set_expanded(*advanced_open);
                    node.add_action(AccessAction::Expand);
                    node.add_action(AccessAction::Collapse);
                });
                let adv_tip = if *advanced_open {
                    "詳細設定パネルを閉じます"
                } else {
                    "出力ファイル名、音質、フェード、C2PA などの詳細設定を開きます"
                };
                describe(&adv_resp, adv_tip);
                let ak_req = ui.input(|input| {
                    if input.has_accesskit_action_request(adv_resp.id, AccessAction::Expand) {
                        Some(true)
                    } else if input
                        .has_accesskit_action_request(adv_resp.id, AccessAction::Collapse)
                    {
                        Some(false)
                    } else {
                        None
                    }
                });
                if theme::hover_text(adv_resp, adv_tip).clicked() {
                    *advanced_open = !*advanced_open;
                }
                if let Some(req) = ak_req {
                    *advanced_open = req;
                }
            });
        });
        ui.add_space(theme::GAP_INLINE);

        match &settings.output_dir {
            Some(dir) => {
                let full = dir.to_string_lossy().into_owned();
                ui.horizontal(|ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                    let change_w = button_width(ui, "変更…", Tone::Neutral);
                    let reset_w = button_width(ui, "入力と同じに戻す", Tone::Neutral);
                    let path_budget =
                        (inner_w - change_w - reset_w - 2.0 * theme::GAP_RELATED).max(48.0);
                    let max_text_w = (path_budget - 2.0).max(32.0);
                    let measure_path = |s: &str| {
                        ui.painter()
                            .layout_no_wrap(
                                s.to_owned(),
                                theme::font_emphasis(),
                                Color32::PLACEHOLDER,
                            )
                            .size()
                            .x
                    };
                    let short = if measure_path(&full) <= max_text_w {
                        full.clone()
                    } else if let Some(leaf) = dir.file_name().map(|n| n.to_string_lossy()) {
                        let tail = format!("…\\{leaf}");
                        if measure_path(&tail) <= max_text_w {
                            tail
                        } else {
                            super::confirm::middle_ellipsis_to_width(
                                ui,
                                &tail,
                                theme::font_emphasis(),
                                max_text_w,
                            )
                        }
                    } else {
                        super::confirm::middle_ellipsis_to_width(
                            ui,
                            &full,
                            theme::font_emphasis(),
                            max_text_w,
                        )
                    };
                    ui.allocate_ui_with_layout(
                        vec2(path_budget, theme::CONTROL_HEIGHT),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(path_budget);
                            ui.set_max_width(path_budget);
                            let lbl = ui.add(
                                egui::Label::new(theme::text_emphasis(short, p.text_primary))
                                    .truncate()
                                    .show_tooltip_when_elided(false),
                            );
                            theme::hover_text(lbl, &full);
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                        let change_resp = button(ui, "変更…", Tone::Neutral, !locked);
                        ui.ctx().accesskit_node_builder(change_resp.id, |node| {
                            node.set_label("出力先フォルダーを変更");
                        });
                        describe(&change_resp, "出力先のフォルダーを選びます");
                        if change_resp.clicked() {
                            actions.push(Action::PickOutputDir);
                        }
                        if button(ui, "入力と同じに戻す", Tone::Neutral, !locked).clicked()
                        {
                            actions.push(Action::SetOutputDir(None));
                        }
                    });
                });
            }
            None => {
                let tip = super::queue::default_destination_tooltip(session);
                ui.horizontal(|ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
                    theme::hover_text(
                        ui.label(theme::text_body("入力と同じフォルダー", p.text_primary)),
                        &tip,
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let change_resp = button(ui, "変更…", Tone::Neutral, !locked);
                        ui.ctx().accesskit_node_builder(change_resp.id, |node| {
                            node.set_label("出力先フォルダーを変更");
                        });
                        describe(&change_resp, "出力先のフォルダーを選びます");
                        if change_resp.clicked() {
                            actions.push(Action::PickOutputDir);
                        }
                    });
                });
            }
        }
        ui.add_space(theme::GAP_INLINE);

        let (example_stem, example_suffix) = example_output_filename_parts(session, settings);
        let example_prefix = "出力名の例: ";
        let example_full = format!("{example_prefix}{example_stem}{example_suffix}");
        let prefix_w = ui
            .painter()
            .layout_no_wrap(
                example_prefix.to_owned(),
                theme::font_small(),
                Color32::PLACEHOLDER,
            )
            .size()
            .x;
        let name_budget = (inner_w - prefix_w).max(60.0);
        let suffix_w = ui
            .painter()
            .layout_no_wrap(
                example_suffix.clone(),
                theme::font_body(),
                Color32::PLACEHOLDER,
            )
            .size()
            .x;
        let short_name = if suffix_w + 24.0 <= name_budget {
            let short_stem = super::confirm::middle_ellipsis_to_width(
                ui,
                &example_stem,
                theme::font_body(),
                name_budget - suffix_w,
            );
            format!("{short_stem}{example_suffix}")
        } else {
            super::confirm::middle_ellipsis_to_width(
                ui,
                &format!("{example_stem}{example_suffix}"),
                theme::font_body(),
                name_budget,
            )
        };
        let mut example_job = egui::text::LayoutJob::default();
        example_job.append(
            example_prefix,
            0.0,
            egui::TextFormat {
                font_id: theme::font_small(),
                color: p.text_tertiary,
                line_height: Some(theme::LINE_HEIGHT_BODY),
                ..Default::default()
            },
        );
        example_job.append(
            &short_name,
            0.0,
            egui::TextFormat {
                font_id: theme::font_body(),
                color: p.text_secondary,
                line_height: Some(theme::LINE_HEIGHT_BODY),
                ..Default::default()
            },
        );
        theme::hover_text(ui.label(example_job), &example_full);
        ui.add_space(theme::GAP_INLINE);

        let (suffix_short, suffix_tip) = if settings.append_suffix {
            (
                "末尾 .nomayeah で元のファイルと区別",
                "元のファイルと区別するため末尾に .nomayeah を付けます（詳細設定でオフにできます）",
            )
        } else {
            (
                "既存ファイルは上書きせず別名で出力",
                "元のファイルは上書きせず別のファイル名で出力します。",
            )
        };
        let suffix_display =
            super::confirm::middle_ellipsis_to_width(ui, suffix_short, theme::font_body(), inner_w);
        theme::hover_text(
            ui.label(theme::text_body(suffix_display, p.text_tertiary)),
            suffix_tip,
        );
    });
}

/// Compact 2-row narrow settings bar (< 900 pt; v2 §2.1, B1, B2).
/// Row 1: format toggles + 「無音・詳細を設定…」 drawer button.
/// Row 2: silence summary + output destination summary + 「変更…」.
#[allow(clippy::too_many_arguments)]
pub(super) fn show_narrow_convert_bar(
    ui: &mut Ui,
    session: &Session,
    settings: &mut Settings,
    run: Run,
    compact_vertical: bool,
    settings_drawer_open: &mut bool,
    advanced_open: &mut bool,
    format_guard_hint: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let locked = run.locked();
    if locked || !settings.formats.is_single() {
        *format_guard_hint = false;
    }
    let avail = ui.available_width();
    let ultra_narrow = avail < 520.0;
    let compact_height = ui.ctx().content_rect().height() <= 400.0;
    // v3 §3.4: 12 pt between Row 1 and Row 2 on normal heights; preserve 4 pt compact rhythm
    // on <= 400 pt (B1) and 8 pt when a playback dock shares height on <= 600 pt (SC-17 V1 >= 6 rows).
    ui.spacing_mut().item_spacing.y = if compact_height {
        theme::GAP_INLINE
    } else if compact_vertical {
        theme::GAP_RELATED
    } else {
        theme::SPACE_3
    };

    // While Planning / Running / Stopping (`SC-12`), replace disabled format & destination
    // controls with a read-only summary bar (v2 §2.5, AC9).
    if locked {
        let active = session.active_settings(settings);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            ui.label(theme::text_emphasis("変換中の設定", p.signal));
            let fmts = format_list_label(active.formats);
            let silence = if active.normalize_enabled {
                format!("{}/{} ms", active.head_ms.get(), active.tail_ms.get())
            } else {
                "無音そのまま".to_owned()
            };
            let btn_open = *settings_drawer_open || *advanced_open;
            let btn_lbl = if btn_open {
                "設定を閉じる"
            } else {
                "設定を見る"
            };
            let btn_w = button_width(ui, btn_lbl, Tone::Neutral);
            let summary_w = (avail - 84.0 - btn_w - 3.0 * theme::SPACE_2).max(40.0);
            let summary = format!("{fmts} ／ 無音 {silence}");
            let short = super::confirm::middle_ellipsis_to_width(
                ui,
                &summary,
                theme::font_small(),
                summary_w,
            );
            theme::hover_text(ui.label(theme::text_small(short, p.text_primary)), &summary);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let resp = toggle_button(ui, btn_lbl, btn_open, true);
                describe(&resp, "現在実行中の変換設定を読み取り専用で確認します");
                if resp.clicked() {
                    if btn_open {
                        *settings_drawer_open = false;
                        *advanced_open = false;
                    } else {
                        *settings_drawer_open = true;
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            let lock_msg = "変換が終わるか停止するまで設定は変更できません";
            let short = super::confirm::middle_ellipsis_to_width(
                ui,
                lock_msg,
                theme::font_small(),
                avail.max(80.0),
            );
            theme::hover_text(
                ui.label(theme::text_small(short, p.text_secondary)),
                lock_msg,
            );
        });
        return;
    }

    // Row 1: Format toggles + settings drawer trigger
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
        let fmt_w = if ultra_narrow { 52.0 } else { 60.0 };
        for (kind, label, description) in FORMATS {
            let mut checked = settings.formats.contains(kind);
            let last = checked && settings.formats.is_single();
            let resp =
                format_toggle_button(ui, label, description, &mut checked, !locked, !last, fmt_w);
            if resp.changed() {
                settings.formats = if checked {
                    settings.formats.with(kind)
                } else {
                    settings.formats.without(kind)
                };
                *format_guard_hint = false;
            } else if resp.clicked() && last {
                *format_guard_hint = true;
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let open = *settings_drawer_open || *advanced_open;
            let btn_text = if open {
                "設定を閉じる"
            } else if ultra_narrow {
                "無音・設定…"
            } else {
                "無音・詳細を設定…"
            };
            let resp = icon_text_toggle_button(ui, btn_text, open, true, paint_gear);
            ui.ctx().accesskit_node_builder(resp.id, |node| {
                node.set_label("無音・詳細を設定…");
                node.set_expanded(open);
                node.add_action(AccessAction::Expand);
                node.add_action(AccessAction::Collapse);
            });
            let ak_req = ui.input(|input| {
                if input.has_accesskit_action_request(resp.id, AccessAction::Expand) {
                    Some(true)
                } else if input.has_accesskit_action_request(resp.id, AccessAction::Collapse) {
                    Some(false)
                } else {
                    None
                }
            });
            if resp.clicked() {
                if open {
                    *settings_drawer_open = false;
                    *advanced_open = false;
                } else {
                    *settings_drawer_open = true;
                }
            }
            if let Some(req) = ak_req {
                *settings_drawer_open = req;
                if !req {
                    *advanced_open = false;
                }
            }
        });
    });

    // Row 2: Silence summary | Output destination + 「変更…」
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
        let silence_text = if !settings.normalize_enabled {
            "無音 そのまま".to_owned()
        } else if ultra_narrow {
            format!(
                "無音 {}/{} ms",
                settings.head_ms.get(),
                settings.tail_ms.get()
            )
        } else {
            format!(
                "冒頭 {} ms ／ 末尾 {} ms",
                settings.head_ms.get(),
                settings.tail_ms.get()
            )
        };
        let silence_resp = ui.label(if ultra_narrow {
            theme::text_small(&silence_text, p.text_primary)
        } else {
            theme::text_body(&silence_text, p.text_primary)
        });
        let (sep_rect, _) = ui.allocate_exact_size(vec2(1.0, 16.0), Sense::hover());
        theme::vline_hair(ui, sep_rect.center().x, sep_rect.y_range(), p.line_hair);

        let has_custom = settings.output_dir.is_some();
        let show_inline_reset = has_custom && !ultra_narrow;
        let prefix = ui.label(theme::text_small("出力先", p.text_tertiary));
        let change_w = button_width(ui, "変更…", Tone::Neutral);
        let reset_w = if show_inline_reset {
            button_width(ui, "入力と同じに戻す", Tone::Neutral) + theme::GAP_RELATED
        } else {
            0.0
        };
        let used = silence_resp.rect.width()
            + 1.0
            + prefix.rect.width()
            + change_w
            + reset_w
            + 5.0 * theme::GAP_RELATED
            + 4.0;
        let path_budget = (avail - used).max(40.0);

        match &settings.output_dir {
            Some(dir) => {
                let full = dir.to_string_lossy().into_owned();
                let font = if ultra_narrow {
                    theme::font_small()
                } else {
                    theme::font_body()
                };
                let short = super::confirm::middle_ellipsis_to_width(ui, &full, font, path_budget);
                let lbl = if ultra_narrow {
                    theme::text_small(short, p.text_primary)
                } else {
                    theme::text_body(short, p.text_primary)
                };
                theme::hover_text(ui.label(lbl), &full);
            }
            None => {
                let tip = super::queue::default_destination_tooltip(session);
                let font = if ultra_narrow {
                    theme::font_small()
                } else {
                    theme::font_body()
                };
                let short = super::confirm::middle_ellipsis_to_width(
                    ui,
                    "入力と同じフォルダー",
                    font,
                    path_budget,
                );
                let lbl = if ultra_narrow {
                    theme::text_small(short, p.text_secondary)
                } else {
                    theme::text_body(short, p.text_secondary)
                };
                theme::hover_text(ui.label(lbl), &tip);
            }
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            let change_resp = button(ui, "変更…", Tone::Neutral, !locked);
            ui.ctx().accesskit_node_builder(change_resp.id, |node| {
                node.set_label("出力先フォルダーを変更");
            });
            describe(&change_resp, "出力先のフォルダーを選びます");
            if change_resp.clicked() {
                actions.push(Action::PickOutputDir);
            }
            if show_inline_reset && button(ui, "入力と同じに戻す", Tone::Neutral, !locked).clicked()
            {
                actions.push(Action::SetOutputDir(None));
            }
        });
    });

    if *format_guard_hint
        && settings.formats.is_single()
        && !*settings_drawer_open
        && !*advanced_open
    {
        show_format_guard_hint(ui);
    }
}

/// Immediate inline feedback when the user clicks the sole selected output format trying to uncheck it.
fn show_format_guard_hint(ui: &mut Ui) {
    const MSG: &str = "1 つ以上必要です。先にほかの形式を選んでください。";
    let p = theme::palette(ui.ctx());
    ui.scope_builder(UiBuilder::new().accessibility_role(Role::Status), |ui| {
        ui.spacing_mut().interact_size.y = theme::LINE_HEIGHT_BODY;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
            let text_max_w = (ui.available_width() - 14.0 - theme::GAP_INLINE).max(80.0);
            let rich = theme::text_body_fitted(ui, MSG, text_max_w, p.warning_text);
            let single_w = ui
                .painter()
                .layout_no_wrap(MSG.to_owned(), theme::font_body(), Color32::PLACEHOLDER)
                .size()
                .x;
            let icon_h = if single_w <= text_max_w {
                theme::LINE_HEIGHT_BODY
            } else {
                theme::LINE_HEIGHT_BODY_WRAP
            };
            let (icon_r, _) = ui.allocate_exact_size(vec2(14.0, icon_h), Sense::hover());
            paint_warning(ui, icon_r.center(), 5.5, p.warning);
            ui.add(egui::Label::new(rich).wrap());
        });
    });
}

/// Compact 40 pt top summary strip shown when `ConvertViewMode::TagAdjust` is expanded
/// so the left panel collapses without causing 3-column compression (v2 §2.1 #4, §2.6).
pub(super) fn show_tag_adjust_summary_bar(
    ui: &mut Ui,
    settings: &Settings,
    advanced_open: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let avail = ui.available_width();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_3;
        let back_label = if avail < 520.0 {
            "← 変換設定"
        } else {
            "← 変換設定に戻る"
        };
        let back = button(ui, back_label, Tone::Neutral, true);
        ui.ctx().accesskit_node_builder(back.id, |node| {
            node.set_label("変換設定に戻る");
        });
        if back.clicked() {
            actions.push(Action::SetConvertMode(ConvertViewMode::ConvertFocus));
        }

        let adv_w = icon_text_button_width(
            ui,
            "詳細設定…",
            if *advanced_open {
                Tone::Primary
            } else {
                Tone::Neutral
            },
        );
        let summary_budget = (avail - back.rect.width() - adv_w - 3.0 * theme::SPACE_3).max(40.0);
        let fmts = format_list_label(settings.formats);
        let silence = if settings.normalize_enabled {
            format!(
                "無音 {}/{} ms",
                settings.head_ms.get(),
                settings.tail_ms.get()
            )
        } else {
            "無音 そのまま".to_owned()
        };
        let dest = match &settings.output_dir {
            Some(dir) => dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.to_string_lossy().into_owned()),
            None => "入力と同じ".to_owned(),
        };
        let summary = format!("形式: {fmts} ／ {silence} ／ 出力先: {dest}");
        let short = super::confirm::middle_ellipsis_to_width(
            ui,
            &summary,
            theme::font_small(),
            summary_budget,
        );
        theme::hover_text(
            ui.label(theme::text_small(short, p.text_secondary)),
            &summary,
        );

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let adv = icon_text_toggle_button(ui, "詳細設定…", *advanced_open, true, paint_gear);
            ui.ctx().accesskit_node_builder(adv.id, |node| {
                node.set_expanded(*advanced_open);
                node.add_action(AccessAction::Expand);
                node.add_action(AccessAction::Collapse);
            });
            if adv.clicked() {
                *advanced_open = !*advanced_open;
            }
        });
    });
}

fn split_three_widths_grid(total: f32, gap: f32, weights: [u32; 3]) -> (f32, f32, f32) {
    let usable = theme::round_down_grid((total - 2.0 * gap).max(96.0));
    let sum = (weights[0] + weights[1] + weights[2]) as f32;
    let w1 = theme::round_down_grid(usable * weights[0] as f32 / sum).max(32.0);
    let w2 = theme::round_down_grid(usable * weights[1] as f32 / sum).max(32.0);
    let w3 = theme::round_down_grid((usable - w1 - w2).max(32.0));
    (w1, w2, w3)
}

/// Combined 44 pt checkbox + 14 px description control for "無音を整える" (v3 §2.2, §3.3, §4.3).
/// Keeps the 16×16 checkbox, 14 px heading, 12 px sub-tag (`無音正規化`), and 14 px description
/// within a single clickable 44 pt block (4 px internal gap, zero gap inversion).
fn silence_toggle_header(ui: &mut Ui, value: &mut bool, enabled: bool, width: f32) -> Response {
    let p = theme::palette(ui.ctx());
    let w = theme::round_down_grid(width).max(160.0);
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, mut response) = ui.allocate_exact_size(vec2(w, 44.0), Sense::click());
        if response.clicked() {
            *value = !*value;
            response.mark_changed();
        }
        response.widget_info(|| {
            WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *value, "無音正規化を適用")
        });
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_toggled(if *value {
                Toggled::True
            } else {
                Toggled::False
            });
            node.set_description(
                "曲の冒頭と末尾の無音を指定した長さに自動で切り詰め・補完します。",
            );
        });

        let painter = ui.painter();
        let top_row_cy = rect.top() + 10.0;
        let box_rect = Rect::from_min_size(pos2(rect.left(), rect.top() + 2.0), vec2(16.0, 16.0));
        let (box_fill, box_border) = if !ui.is_enabled() {
            (p.bg_surface, p.line_hair)
        } else if *value {
            (p.signal, p.signal)
        } else if response.hovered() {
            (p.bg_overlay, p.signal)
        } else {
            (p.bg_raised, p.line_control)
        };
        painter.rect(
            box_rect,
            theme::RADIUS_CONTROL,
            box_fill,
            Stroke::new(theme::hair(ui.ctx()), box_border),
            egui::StrokeKind::Inside,
        );
        if *value {
            let c = box_rect.center();
            let check_color = if ui.is_enabled() {
                p.signal_on
            } else {
                p.text_disabled
            };
            painter.add(Shape::line(
                vec![
                    c + vec2(-3.5, 0.0),
                    c + vec2(-1.0, 2.8),
                    c + vec2(3.8, -2.8),
                ],
                Stroke::new(theme::STROKE_FOCUS, check_color),
            ));
        }

        let title_x = box_rect.right() + theme::GAP_RELATED;
        let title_color = if ui.is_enabled() {
            p.text_primary
        } else {
            p.text_disabled
        };
        let title_galley = painter.layout_no_wrap(
            "無音を整える".to_owned(),
            theme::font_emphasis(),
            title_color,
        );
        let title_w = title_galley.size().x;
        painter.galley(
            pos2(title_x, top_row_cy - title_galley.size().y * 0.5),
            title_galley,
            title_color,
        );

        let tag_x = title_x + title_w + theme::GAP_RELATED;
        if tag_x + 48.0 <= rect.right() {
            painter.text(
                pos2(tag_x, top_row_cy),
                Align2::LEFT_CENTER,
                "無音正規化",
                theme::font_small(),
                if ui.is_enabled() {
                    p.text_tertiary
                } else {
                    p.text_disabled
                },
            );
        }

        let note = if *value {
            "前後の無音を指定した長さにそろえます。"
        } else {
            "オフのため、無音の長さは変えません。"
        };
        let note_color = if ui.is_enabled() {
            p.text_secondary
        } else {
            p.text_disabled
        };
        let mut note_job = egui::text::LayoutJob::single_section(
            note.to_owned(),
            TextFormat::simple(theme::font_body(), note_color),
        );
        note_job.wrap.max_width = w;
        note_job.wrap.max_rows = 1;
        note_job.wrap.overflow_character = Some('…');
        let note_galley = painter.layout_job(note_job);
        let note_cy = rect.top() + 20.0 + theme::GAP_INLINE + 10.0;
        painter.galley(
            pos2(rect.left(), note_cy - note_galley.size().y * 0.5),
            note_galley,
            note_color,
        );

        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        response
    })
    .inner
}

fn compact_divider(ui: &mut Ui) {
    section_divider(ui);
}

/// Fixed-width 32 px tall chip button on the 4 px grid (A7, B3).
fn sized_chip_button(
    ui: &mut Ui,
    display_text: &str,
    a11y_label: &str,
    description: &str,
    width: f32,
    active: bool,
    enabled: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let width = theme::round_down_grid(width).max(theme::CONTROL_HEIGHT);
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::click());
        response.widget_info(|| {
            WidgetInfo::selected(Role::Button, ui.is_enabled(), active, a11y_label)
        });
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_description(description);
        });
        let (fill, border, text_color, stroke_w) = if !ui.is_enabled() {
            (
                p.bg_surface,
                p.line_hair,
                p.text_disabled,
                theme::hair(ui.ctx()),
            )
        } else if active {
            (p.bg_raised, p.signal, p.signal, theme::hair(ui.ctx()))
        } else if response.hovered() {
            (
                p.bg_raised,
                p.line_control,
                p.text_primary,
                theme::hair(ui.ctx()),
            )
        } else {
            (
                p.bg_surface,
                p.line_control,
                p.text_secondary,
                theme::hair(ui.ctx()),
            )
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            Stroke::new(stroke_w, border),
            egui::StrokeKind::Inside,
        );
        if active && ui.is_enabled() {
            let bar = Rect::from_min_max(
                pos2(rect.left() + 1.0, rect.bottom() - 2.0),
                pos2(rect.right() - 1.0, rect.bottom()),
            );
            painter.rect_filled(bar, theme::RADIUS_NONE, p.signal);
        }
        let font = theme::font_small();
        let clipped = painter.with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
        clipped.text(
            rect.center() + vec2(0.0, 0.5),
            Align2::CENTER_CENTER,
            display_text,
            font,
            text_color,
        );
        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, description)
    })
    .inner
}

/// 2×2 output format toggle card (`152×56 pt` at 344 pt panel, `140×56 pt` at 320 pt; v2 §2.4, §3.3, AC6).
/// Clearly interactive (checkbox + bordered raised card + 2 px signal border when selected) in contrast
/// to borderless row output states in the track sheet.
fn format_card_toggle(
    ui: &mut Ui,
    label: &str,
    purpose: &str,
    checked: &mut bool,
    enabled: bool,
    removable: bool,
    width: f32,
) -> Response {
    let p = theme::palette(ui.ctx());
    let description = if removable {
        purpose.to_owned()
    } else {
        format!("ほかの形式を選ぶと外せます（{purpose}／出力形式は 1 つ以上必要です）")
    };
    ui.add_enabled_ui(enabled, |ui| {
        let size = vec2(theme::round_down_grid(width), 52.0);
        let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
        if response.clicked() && (removable || !*checked) {
            *checked = !*checked;
            response.mark_changed();
        }
        response.widget_info(|| {
            WidgetInfo::selected(
                Role::CheckBox,
                ui.is_enabled() && removable,
                *checked,
                label,
            )
        });
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_toggled(if *checked {
                Toggled::True
            } else {
                Toggled::False
            });
            node.set_description(description.as_str());
        });

        let active_enabled = ui.is_enabled();
        let (fill, border, border_w, title_color, desc_color) = if !active_enabled {
            (
                p.bg_surface,
                p.line_hair,
                theme::hair(ui.ctx()),
                p.text_disabled,
                p.text_disabled,
            )
        } else if *checked {
            (
                p.bg_raised,
                p.signal,
                theme::STROKE_FOCUS,
                p.text_primary,
                p.text_secondary,
            )
        } else if response.hovered() {
            (
                p.bg_raised,
                p.line_control,
                theme::hair(ui.ctx()),
                p.text_primary,
                p.text_secondary,
            )
        } else {
            (
                p.bg_surface,
                p.line_control,
                theme::hair(ui.ctx()),
                p.text_primary,
                p.text_secondary,
            )
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            Stroke::new(border_w, border),
            egui::StrokeKind::Inside,
        );

        // 16×16 checkbox square (whitelisted in B3/H2) on top-left of card.
        // When this is the sole selected format (`!removable`), use a distinct hollow-checked
        // box plus a top-right padlock icon so the user can tell before clicking that another
        // format must be chosen before unchecking this one.
        let sole_locked = active_enabled && *checked && !removable;
        let box_rect = Rect::from_min_size(
            pos2(rect.left() + 10.0, rect.top() + theme::GAP_RELATED),
            vec2(16.0, 16.0),
        );
        let (box_fill, box_border) = if !active_enabled {
            (p.bg_surface, p.line_hair)
        } else if sole_locked {
            (p.bg_surface, p.signal)
        } else if *checked {
            (p.signal, p.signal)
        } else {
            (p.bg_raised, p.line_control)
        };
        painter.rect(
            box_rect,
            theme::RADIUS_ARTWORK,
            box_fill,
            Stroke::new(theme::hair(ui.ctx()), box_border),
            egui::StrokeKind::Inside,
        );
        if *checked {
            let c = box_rect.center();
            let check_color = if !active_enabled {
                p.text_disabled
            } else if sole_locked {
                p.signal
            } else {
                p.signal_on
            };
            painter.add(Shape::line(
                vec![
                    c + vec2(-3.5, 0.0),
                    c + vec2(-1.0, 2.8),
                    c + vec2(3.8, -2.8),
                ],
                Stroke::new(theme::STROKE_FOCUS, check_color),
            ));
        }

        // Format name beside checkbox
        painter.text(
            pos2(box_rect.right() + 8.0, box_rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme::font_emphasis(),
            title_color,
        );

        // Crisp vector padlock on the sole selected format card (disappears once >= 2 formats are selected)
        if sole_locked {
            paint_lock(
                ui,
                pos2(rect.right() - 16.0, box_rect.center().y),
                p.text_secondary,
                fill,
            );
        }

        // Always-visible 1-line purpose description at bottom of card (v3 §3.3: top 8 + 20 + gap 4 + 16 + bottom 4 = 52)
        let clipped = painter.with_clip_rect(rect.shrink2(vec2(8.0, 2.0)));
        clipped.text(
            pos2(rect.left() + 10.0, rect.bottom() - 12.0),
            Align2::LEFT_CENTER,
            purpose,
            theme::font_small(),
            desc_color,
        );

        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, description)
    })
    .inner
}

/// Crisp geometric padlock icon drawn without stroked rects (H2-compliant) to mark the
/// sole selected output format card until another format is selected.
fn paint_lock(ui: &Ui, center: egui::Pos2, color: Color32, keyhole_bg: Color32) {
    let painter = ui.painter();
    let body = Rect::from_center_size(center + vec2(0.0, 2.0), vec2(10.0, 7.0));
    painter.rect_filled(body, theme::RADIUS_ARTWORK, color);
    painter.circle_filled(body.center(), 1.2, keyhole_bg);
    let shackle = vec![
        pos2(center.x - 2.6, body.top() + 0.2),
        pos2(center.x - 2.6, center.y - 3.6),
        pos2(center.x - 1.2, center.y - 5.0),
        pos2(center.x + 1.2, center.y - 5.0),
        pos2(center.x + 2.6, center.y - 3.6),
        pos2(center.x + 2.6, body.top() + 0.2),
    ];
    painter.add(Shape::line(shackle, Stroke::new(theme::STROKE_ICON, color)));
}

/// Compact format toggle button for the narrow top bar (< 900 pt; A7, B3).
fn format_toggle_button(
    ui: &mut Ui,
    label: &str,
    description: &str,
    checked: &mut bool,
    enabled: bool,
    removable: bool,
    width: f32,
) -> Response {
    let p = theme::palette(ui.ctx());
    let description = if removable {
        description.to_owned()
    } else {
        format!("{description}\n出力形式は 1 つ以上必要です。最後の 1 つの形式は外せません。ほかの形式を選ぶと外せます。")
    };
    ui.add_enabled_ui(enabled, |ui| {
        let size = vec2(width, theme::CONTROL_HEIGHT);
        let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
        if response.clicked() && (removable || !*checked) {
            *checked = !*checked;
            response.mark_changed();
        }
        response.widget_info(|| {
            WidgetInfo::selected(
                Role::CheckBox,
                ui.is_enabled() && removable,
                *checked,
                label,
            )
        });
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_toggled(if *checked {
                Toggled::True
            } else {
                Toggled::False
            });
            node.set_description(description.as_str());
        });

        let (fill, border, text_color) = if *checked {
            (p.bg_raised, p.signal, p.text_primary)
        } else if response.hovered() && ui.is_enabled() {
            (p.bg_raised, p.line_control, p.text_primary)
        } else {
            (p.bg_surface, p.line_control, p.text_secondary)
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            theme::RADIUS_CONTROL,
            fill,
            Stroke::new(theme::hair(ui.ctx()), border),
            egui::StrokeKind::Inside,
        );

        if *checked {
            let check_color = if ui.is_enabled() && !removable {
                p.text_secondary
            } else {
                p.signal
            };
            let c = pos2(rect.left() + 9.0, rect.center().y + 1.5);
            painter.add(Shape::line(
                vec![
                    c + vec2(-2.6, 0.0),
                    c + vec2(-0.6, 2.2),
                    c + vec2(2.8, -2.2),
                ],
                Stroke::new(theme::STROKE_ICON, check_color),
            ));
            let bar = Rect::from_min_max(
                pos2(rect.left() + 1.0, rect.bottom() - 2.0),
                pos2(rect.right() - 1.0, rect.bottom()),
            );
            painter.rect_filled(bar, theme::RADIUS_NONE, p.signal);
            theme::paint_badge_text(
                painter,
                pos2(rect.left() + 17.0, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                text_color,
            );
        } else {
            theme::paint_badge_text(
                painter,
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                text_color,
            );
        }

        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }
        theme::hover_text(response, description)
    })
    .inner
}

/// One exact length beside the ruler: the head's on its left, the tail's on its right,
/// so the ruler between them says which is which (§4.8).
fn silence_inline_input(
    ui: &mut Ui,
    accessible_label: &str,
    value: &mut SilenceMs,
    enabled: bool,
) -> f32 {
    let mut ms = value.get();
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            ui.add_sized(
                [64.0, theme::CONTROL_HEIGHT],
                egui::DragValue::new(&mut ms)
                    .range(0..=SilenceMs::MAX)
                    .speed(50.0)
                    .custom_parser(parse_ms),
            )
        })
        .inner;
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_label(accessible_label);
    });
    if response.changed() {
        *value = SilenceMs::new(ms);
    }
    theme::hover_text(response, accessible_label).rect.width()
}

// ---------------------------------------------------------------------------
// Labeled Silence Ruler (無音定規 v2, §2.3, AC13)
// ---------------------------------------------------------------------------

/// Lengths the ruler draws to scale; a longer one is typed and pins its knob to the end.
pub(super) const RULER_RANGE_MS: u32 = 2000;
/// Each side's 0–2000 ms scale takes this share of the ruler; the middle stays sound.
const RULER_SIDE_SHARE: f32 = 0.40;
/// Arrow keys move a knob by 50 ms, Shift+arrow by 250 ms (§2.3).
const RULER_STEP_MS: u32 = 50;
const RULER_JUMP_MS: u32 = 250;
/// Fixed height of the v3 labeled silence ruler (4 px grid):
/// Top 16 pt zone/overflow labels + 4 pt `GAP_INLINE` + 32 pt band (28 pt bar + protruding 32 pt knobs) = 52 pt.
/// Values past `RULER_RANGE_MS` (2000 ms) render `{ms} ms（上限超）` in place on the top row so
/// the left panel height never jumps or sprouts a scrollbar at V6/V5 (v3 §3.3, M1).
const LABELED_RULER_HEIGHT: f32 = 52.0;
const LABELED_BAND_TOP: f32 = 22.0;
const LABELED_BAND_HEIGHT: f32 = 28.0;
const LABELED_TOP_Y: f32 = 8.0;

/// Where the ruler puts a length: the head scale runs right from the left end,
/// the tail scale left from the right end, each over 0–2000 ms (§4.8).
#[derive(Debug, Clone, Copy)]
pub(super) struct RulerScale {
    left: f32,
    right: f32,
    side: f32,
}

impl RulerScale {
    pub(super) fn new(left: f32, right: f32) -> Self {
        Self {
            left,
            right,
            side: (right - left) * RULER_SIDE_SHARE,
        }
    }

    fn offset(self, ms: u32) -> f32 {
        self.side * ms.min(RULER_RANGE_MS) as f32 / RULER_RANGE_MS as f32
    }

    pub(super) fn head_x(self, ms: u32) -> f32 {
        self.left + self.offset(ms)
    }

    pub(super) fn tail_x(self, ms: u32) -> f32 {
        self.right - self.offset(ms)
    }

    /// The length at `distance` points from a scale's outer end, in 50 ms steps.
    fn ms_at(self, distance: f32) -> u32 {
        let ms = (distance / self.side).clamp(0.0, 1.0) * RULER_RANGE_MS as f32;
        (ms / RULER_STEP_MS as f32).round() as u32 * RULER_STEP_MS
    }
}

/// One of the ruler's two knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Knob {
    Head,
    Tail,
}

impl Knob {
    const fn name(self) -> &'static str {
        match self {
            Self::Head => "冒頭の無音",
            Self::Tail => "末尾の無音",
        }
    }

    /// The knob's x for a length.
    fn x(self, scale: RulerScale, ms: u32) -> f32 {
        match self {
            Self::Head => scale.head_x(ms),
            Self::Tail => scale.tail_x(ms),
        }
    }

    /// The length a pointer at `x` asks for.
    fn ms_at(self, scale: RulerScale, x: f32) -> u32 {
        match self {
            Self::Head => scale.ms_at(x - scale.left),
            Self::Tail => scale.ms_at(scale.right - x),
        }
    }
}

/// The v2 3-zone labeled silence ruler (§2.3, AC13):
/// Top row names `冒頭の無音` / `曲の音` / `末尾の無音`, middle 28 px band renders dashed
/// silent regions + brand-gradient sound region with interactive 32×32 drag handles, and
/// bottom row displays the exact active `ms` values matching the adjacent number inputs.
fn labeled_silence_ruler(ui: &mut Ui, settings: &mut Settings, enabled: bool, width: f32) {
    let normalize = settings.normalize_enabled;
    let description = if normalize {
        format!(
            "仕上がりの無音の長さ。冒頭 {} ミリ秒、末尾 {} ミリ秒",
            settings.head_ms.get(),
            settings.tail_ms.get()
        )
    } else {
        "仕上がりの無音の長さ。無音正規化はオフで、無音はそのまま".to_owned()
    };
    let group = UiBuilder::new()
        .accessibility_role(Role::Group)
        .accessibility_label("無音定規");
    ui.scope_builder(group, |ui| {
        ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
            node.set_description(description);
        });
        let w = theme::round_down_grid(width).max(160.0);
        let (rect, _) = ui.allocate_exact_size(vec2(w, LABELED_RULER_HEIGHT), Sense::hover());
        // Half a knob's hit area inside each end, so a knob at 0 ms stays clickable.
        let inset = theme::CONTROL_HEIGHT / 2.0;
        let scale = RulerScale::new(rect.left() + inset, rect.right() - inset);
        let band_center_y = rect.top() + LABELED_BAND_TOP + LABELED_BAND_HEIGHT / 2.0;
        let active = enabled && normalize;
        let mut knobs = Vec::new();
        if normalize {
            for knob in [Knob::Head, Knob::Tail] {
                let value = match knob {
                    Knob::Head => &mut settings.head_ms,
                    Knob::Tail => &mut settings.tail_ms,
                };
                knobs.push((
                    knob,
                    ruler_knob(ui, band_center_y, scale, knob, value, active),
                ));
            }
        }
        paint_labeled_ruler(ui, rect, scale, settings, active, &knobs);
    });
}

/// One knob: a 32 × 32 hit area (A7) that drags, takes ←/→ (Shift: 250 ms) and the
/// screen reader's increment, decrement and set value. A value above 2000 ms
/// changes only on real movement, never on a click or focus.
fn ruler_knob(
    ui: &mut Ui,
    center_y: f32,
    scale: RulerScale,
    knob: Knob,
    value: &mut SilenceMs,
    enabled: bool,
) -> Response {
    let ms = value.get();
    let hit = Rect::from_center_size(
        pos2(knob.x(scale, ms), center_y),
        vec2(theme::CONTROL_HEIGHT, theme::CONTROL_HEIGHT),
    );
    let id = ui.scope_id().with(("silence-ruler-knob", knob.name()));
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let response = ui.interact(hit, id, sense);
    response.widget_info(|| WidgetInfo::slider(enabled, f64::from(ms), knob.name()));
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_value(format!("{ms} ミリ秒"));
        node.set_description("左右にドラッグするか矢印キーで無音の長さを調整します");
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(f64::from(SilenceMs::MAX));
        node.set_numeric_value_step(f64::from(RULER_STEP_MS));
        if enabled {
            node.add_action(AccessAction::SetValue);
            node.add_action(AccessAction::Increment);
            node.add_action(AccessAction::Decrement);
        }
    });
    if !enabled {
        return response;
    }

    let mut next = i64::from(ms);
    if response.dragged() && response.drag_delta().x != 0.0 {
        if let Some(pointer) = response.interact_pointer_pos() {
            next = i64::from(knob.ms_at(scale, pointer.x));
        }
    }
    if response.has_focus() {
        let arrows = EventFilter {
            horizontal_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(id, arrows));
        // The knob moves the way the arrow points: right lengthens the head, shortens the tail.
        let toward_right = match knob {
            Knob::Head => 1,
            Knob::Tail => -1,
        };
        let mut moved = false;
        ui.input_mut(|input| {
            // `consume_key` ignores an unrequested Shift, so Shift+arrow goes first.
            for (modifiers, key, step) in [
                (Modifiers::SHIFT, Key::ArrowRight, RULER_JUMP_MS),
                (Modifiers::SHIFT, Key::ArrowLeft, RULER_JUMP_MS),
                (Modifiers::NONE, Key::ArrowRight, RULER_STEP_MS),
                (Modifiers::NONE, Key::ArrowLeft, RULER_STEP_MS),
            ] {
                let direction = if key == Key::ArrowRight { 1 } else { -1 };
                while input.consume_key(modifiers, key) {
                    next += i64::from(step) * direction * toward_right;
                    moved = true;
                }
            }
        });
        if moved {
            ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
        }
    }
    // A screen reader's increment always lengthens, whichever way the knob moves.
    let (increments, decrements, set) = ui.input(|input| {
        let set = input
            .accesskit_action_requests(id, AccessAction::SetValue)
            .filter_map(|request| match request.data {
                Some(egui::accesskit::ActionData::NumericValue(value)) => Some(value),
                _ => None,
            })
            .last();
        (
            input.num_accesskit_action_requests(id, AccessAction::Increment),
            input.num_accesskit_action_requests(id, AccessAction::Decrement),
            set,
        )
    });
    next += (increments as i64 - decrements as i64) * i64::from(RULER_STEP_MS);
    if let Some(set) = set {
        next = set.round() as i64;
    }
    if next != i64::from(ms) {
        *value = SilenceMs::new(next.clamp(0, i64::from(SilenceMs::MAX)) as u32);
    }
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    theme::hover_text(
        response,
        format!(
            "{}：{} ms（ドラッグまたは左右キーで調整）",
            knob.name(),
            value.get()
        ),
    )
}

/// Draws the 3-tier labeled silence ruler (v2 §2.3, AC13, B7, C13-v2):
/// - Top: zone labels (`冒頭の無音` / `曲の音` / `末尾の無音`)
/// - Middle (28 px): dashed silent zones + brand-gradient sound band with rhythmic lines + knobs
/// - Bottom: exact current `ms` values (`500 ms`, `1000 ms`, or `3500 ms（上限超）`)
///
/// Uses dashed lines and filled rects (zero non-4px stroked rects for B3/H2 compliance).
fn paint_labeled_ruler(
    ui: &Ui,
    rect: Rect,
    scale: RulerScale,
    settings: &Settings,
    active: bool,
    knobs: &[(Knob, Response)],
) {
    let p = theme::palette(ui.ctx());
    let painter = ui.painter();
    let band = Rect::from_min_max(
        pos2(scale.left, rect.top() + LABELED_BAND_TOP),
        pos2(
            scale.right,
            rect.top() + LABELED_BAND_TOP + LABELED_BAND_HEIGHT,
        ),
    );
    let (line, ink, zone_color, val_color) = if active {
        (
            p.line_control,
            p.text_primary,
            p.text_secondary,
            p.text_primary,
        )
    } else {
        (
            p.text_disabled,
            p.text_disabled,
            p.text_disabled,
            p.text_disabled,
        )
    };
    let hair = |x: f32, top: f32, bottom: f32, color: Color32| {
        let x = theme::snap_hairline(ui, x);
        painter.vline(
            x,
            egui::Rangef::new(top, bottom),
            Stroke::new(theme::hair(ui.ctx()), color),
        );
    };

    if !settings.normalize_enabled {
        // Off state: single muted full-width bar + clear explanation (v2 §2.3, v3 §3.3)
        painter.text(
            pos2(rect.center().x, rect.top() + LABELED_TOP_Y),
            Align2::CENTER_CENTER,
            "無音はそのまま（長さは変えません）",
            theme::font_small(),
            p.text_secondary,
        );
        painter.rect_filled(band, theme::RADIUS_ARTWORK, p.bg_base);
        paint_sound(ui, band.shrink2(vec2(0.0, 6.0)), false);
        for x in [band.left(), band.right()] {
            hair(x, band.top(), band.bottom(), p.text_disabled);
        }
        return;
    }

    // 1. Top zone names (inline `{ms} ms（上限超）` when > 2000 ms so ruler height stays fixed at 52 pt)
    let head = settings.head_ms.get();
    let tail = settings.tail_ms.get();
    let top_y = rect.top() + LABELED_TOP_Y;
    if head > RULER_RANGE_MS {
        painter.text(
            pos2(band.left(), top_y),
            Align2::LEFT_CENTER,
            format!("{head} ms（上限超）"),
            theme::font_num_small(),
            val_color,
        );
    } else {
        painter.text(
            pos2(band.left(), top_y),
            Align2::LEFT_CENTER,
            "冒頭の無音",
            theme::font_small(),
            zone_color,
        );
    }
    painter.text(
        pos2(rect.center().x, top_y),
        Align2::CENTER_CENTER,
        "曲の音",
        theme::font_small(),
        if active {
            p.text_primary
        } else {
            p.text_disabled
        },
    );
    if tail > RULER_RANGE_MS {
        painter.text(
            pos2(band.right(), top_y),
            Align2::RIGHT_CENTER,
            format!("{tail} ms（上限超）"),
            theme::font_num_small(),
            val_color,
        );
    } else {
        painter.text(
            pos2(band.right(), top_y),
            Align2::RIGHT_CENTER,
            "末尾の無音",
            theme::font_small(),
            zone_color,
        );
    }

    // 2. Middle 28 px band: dashed silent zones + brand-gradient sound region with rhythm lines
    let head_x = scale.head_x(head);
    let tail_x = scale.tail_x(tail);
    let mid_y = theme::snap_hairline(ui, band.center().y);
    let top_line_y = theme::snap_hairline(ui, band.top() + 1.0);
    let bot_line_y = theme::snap_hairline(ui, band.bottom() - 1.0);
    let hair_stroke = Stroke::new(theme::hair(ui.ctx()), line);

    for (from, to) in [(band.left(), head_x), (tail_x, band.right())] {
        if to - from > 1.0 {
            let zone_rect = Rect::from_x_y_ranges(from..=to, band.y_range());
            painter.rect_filled(zone_rect, theme::RADIUS_NONE, p.bg_base);
            painter.extend(Shape::dashed_line(
                &[pos2(from, top_line_y), pos2(to, top_line_y)],
                hair_stroke,
                3.0,
                3.0,
            ));
            painter.extend(Shape::dashed_line(
                &[pos2(from, bot_line_y), pos2(to, bot_line_y)],
                hair_stroke,
                3.0,
                3.0,
            ));
            painter.extend(Shape::dashed_line(
                &[pos2(from, mid_y), pos2(to, mid_y)],
                hair_stroke,
                3.0,
                3.0,
            ));
        }
    }

    let sound_rect = Rect::from_x_y_ranges(head_x..=tail_x, band.y_range());
    paint_sound(ui, sound_rect, active);
    // Rhythmic vertical audio bars inside the sound region (v2 §2.3)
    let sound_w = sound_rect.width();
    if sound_w >= 16.0 {
        let count = ((sound_w / 7.0).floor() as usize).clamp(3, 24);
        let step = sound_w / (count + 1) as f32;
        let bar_color = if active { p.bg_base } else { p.bg_surface };
        for i in 1..=count {
            let t = i as f32 / (count + 1) as f32;
            let env = (t * std::f32::consts::PI).sin().powf(0.6);
            let micro = 0.55 + 0.45 * ((i as f32 * 2.1).sin().abs());
            let half_h = (9.5 * env * micro).max(2.5);
            let x = theme::snap_hairline(ui, sound_rect.left() + i as f32 * step);
            painter.vline(
                x,
                egui::Rangef::new(mid_y - half_h, mid_y + half_h),
                Stroke::new(theme::hair(ui.ctx()), bar_color),
            );
        }
    }

    // End brackets
    for x in [band.left(), band.right()] {
        hair(x, band.top(), band.bottom(), line);
    }

    // Knobs: crisp 8×32 px DAW-style drag handles (exact 4 px grid multiple) with vertical
    // grip ridges (`‖`), protruding 2 px above and below the 28 px band so direct drag
    // affordance is unmistakably visible against both Ink and Paper palettes.
    for (knob, response) in knobs {
        let ms = match knob {
            Knob::Head => head,
            Knob::Tail => tail,
        };
        let x = knob.x(scale, ms);
        let highlighted =
            active && (response.hovered() || response.dragged() || response.has_focus());
        let (handle_fill, handle_border, grip_color) = if !active {
            (p.bg_surface, p.text_disabled, p.text_disabled)
        } else if response.dragged() {
            (p.signal, p.signal, p.signal_on)
        } else if highlighted {
            (p.bg_overlay, p.signal, p.signal)
        } else {
            (p.bg_overlay, ink, ink)
        };
        let handle = Rect::from_center_size(pos2(x, band.center().y), vec2(8.0, 32.0));
        painter.rect(
            handle,
            theme::RADIUS_ARTWORK,
            handle_fill,
            Stroke::new(theme::STROKE_ICON, handle_border),
            egui::StrokeKind::Inside,
        );
        let grip_half_h = 5.5;
        let grip_stroke = Stroke::new(theme::hair(ui.ctx()), grip_color);
        for dx in [-1.5_f32, 1.5_f32] {
            let gx = theme::snap_hairline(ui, handle.center().x + dx);
            painter.vline(
                gx,
                egui::Rangef::new(band.center().y - grip_half_h, band.center().y + grip_half_h),
                grip_stroke,
            );
        }
        if ms > RULER_RANGE_MS {
            let inward = match knob {
                Knob::Head => 6.0,
                Knob::Tail => -6.0,
            };
            let pin_x = theme::snap_hairline(ui, x + inward);
            let pin = Rect::from_x_y_ranges(
                (pin_x - theme::STROKE_FOCUS / 2.0)..=(pin_x + theme::STROKE_FOCUS / 2.0),
                (band.top() - 2.0)..=(band.bottom() + 2.0),
            );
            painter.rect_filled(pin, theme::RADIUS_NONE, handle_border);
        }
        if response.has_focus() {
            theme::focus_ring_haloed(ui, response.rect, theme::RADIUS_CONTROL);
        }
    }
}

/// The sound between the silences: the brand gradient, the only gradient besides
/// the progress line (§5.2, C5).
fn paint_sound(ui: &Ui, rect: Rect, active: bool) {
    if rect.width() <= 0.0 {
        return;
    }
    let p = theme::palette(ui.ctx());
    let (from, to) = if active {
        (p.brand_from, p.brand_to)
    } else {
        (p.text_disabled, p.text_disabled)
    };
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), from);
    mesh.colored_vertex(rect.right_top(), to);
    mesh.colored_vertex(rect.right_bottom(), to);
    mesh.colored_vertex(rect.left_bottom(), from);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(Shape::mesh(mesh));
}

/// Detail settings panel rendered inside the right-hand 320 px drawer (§2.4).
/// Uses flat hairlines and spacing with zero nested bordered cards (C1).
/// Output folder selection is consolidated in the left Convert Settings panel (R7).
pub(super) fn show_advanced_panel(
    ui: &mut Ui,
    settings: &mut Settings,
    run: Run,
    advanced_open: &mut bool,
) {
    // Named as a dialog for assistive tech (§6.4), in the window's Tab order.
    let dialog = UiBuilder::new()
        .accessibility_role(Role::Dialog)
        .accessibility_label("詳細設定");
    ui.scope_builder(dialog, |ui| {
        show_advanced_panel_content(ui, settings, run, advanced_open);
    });
}

fn show_advanced_panel_content(
    ui: &mut Ui,
    settings: &mut Settings,
    run: Run,
    advanced_open: &mut bool,
) {
    let p = theme::palette(ui.ctx());
    let locked = run.locked();

    ui.horizontal(|ui| {
        ui.label(theme::text_heading("詳細設定", p.text_primary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if icon_button(ui, "詳細設定を閉じる", true, paint_close).clicked() {
                *advanced_open = false;
            }
        });
    });

    section_divider(ui);

    let area = egui::ScrollArea::vertical()
        .id_salt("convert-advanced-scroll")
        .auto_shrink([false, false]);
    theme::show_following_focus(area, ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;

        if locked {
            let lock_note = match run {
                Run::Ready => {
                    "確認画面では出力先フォルダーのみ「変更…」から変更できます。ほかの設定を変更するには「設定に戻る」を使ってください。"
                }
                Run::Planning | Run::Running | Run::Stopping => {
                    "変換が終わるか停止するまで設定は変更できません。"
                }
                Run::Idle => "",
            };
            if !lock_note.is_empty() {
                small(ui, lock_note, p.text_secondary);
                section_divider(ui);
            }
            // Read-only detail summary (zero gray disabled controls; v2 §2.5, AC9).
            let formats = settings.formats;
            readonly_summary_item(
                ui,
                "出力ファイル名",
                if settings.append_suffix {
                    "ファイル名に「.nomayeah」を付ける"
                } else {
                    "「.nomayeah」を付けない（既存ファイルは上書きしません）"
                },
            );
            if formats.contains(OutputFormatKind::Mp3) {
                let mp3_desc = match settings.mp3_mode {
                    Mp3Mode::Cbr => format!("CBR {} kbps", settings.mp3_kbps.as_kbps()),
                    Mp3Mode::Vbr => format!("VBR 音質 {}", settings.mp3_vbr_quality.value()),
                };
                readonly_summary_item(ui, "MP3 ビットレート", &mp3_desc);
            }
            if formats.contains(OutputFormatKind::Ogg) {
                let ogg_q = OGG_QUALITIES
                    .iter()
                    .find(|(q, _)| *q == settings.ogg_quality.value())
                    .map_or("", |(_, t)| t);
                let ogg_ch = if settings.ogg_mono {
                    "モノラル"
                } else {
                    "ステレオ維持"
                };
                readonly_summary_item(ui, "OGG 出力", &format!("{ogg_q}、{ogg_ch}"));
                let ogg_meta = match settings.metadata_options.ogg_metadata_mode {
                    OggMetadataMode::None => "なし（軽量出力の既定）",
                    OggMetadataMode::TextOnly => "テキストタグのみ (Vorbis Comment)",
                    OggMetadataMode::Full => "テキスト + ジャケット埋め込み",
                };
                readonly_summary_item(ui, "OGG タグ出力", ogg_meta);
            }
            readonly_summary_item(
                ui,
                "無音の判定しきい値",
                "-60 dBFS（この音量より小さい区間を無音とみなします）",
            );
            readonly_summary_item(
                ui,
                "自動フェードアウト",
                &match settings.fade_out.map(FadeOut::config) {
                    Some(c) => format!(
                        "オン（フェード長 {} ms、検出しきい値 {} dBFS）",
                        c.fade_len_ms, c.threshold_dbfs
                    ),
                    None => "オフ".to_owned(),
                },
            );
            if formats.contains(OutputFormatKind::Mp3) || formats.contains(OutputFormatKind::Flac) {
                readonly_summary_item(
                    ui,
                    "WAV メタデータをコピー",
                    if settings.copy_metadata {
                        "オン"
                    } else {
                        "オフ"
                    },
                );
            }
            readonly_summary_item(
                ui,
                "AI 来歴情報（C2PA）",
                if settings.keep_c2pa {
                    "保持する"
                } else {
                    "変換前に自動で除去"
                },
            );
            if formats.contains(OutputFormatKind::Wav) {
                readonly_summary_item(
                    ui,
                    "WAV タグ書き込み方式",
                    wav_tag_policy_label(settings.metadata_options.wav_tag_policy),
                );
            }
            if formats.contains(OutputFormatKind::Wav) || formats.contains(OutputFormatKind::Mp3) {
                readonly_summary_item(
                    ui,
                    "ID3v2 バージョン",
                    id3v2_policy_label(settings.metadata_options.id3v2_version),
                );
            }
            return;
        }

        // Output filename suffix
        heading(ui, "出力ファイル名");
        let suffix_resp = checkbox(
            ui,
            &mut settings.append_suffix,
            Some(theme::text_body(
                "ファイル名に「.nomayeah」を付ける",
                p.text_primary,
            )),
            !locked,
        );
        let suffix_note = "オフ: song.mp3 / song.ogg / song.flac。WAV は元ファイルを上書きせず song (2).wav になります。";
        describe(&suffix_resp, suffix_note);
        small(ui, suffix_note, p.text_secondary);

        // Format-specific options
        let formats = settings.formats;

        if formats.contains(OutputFormatKind::Mp3) {
            section_divider(ui);
            heading_with_info(
                ui,
                "MP3 ビットレート",
                "CBR（固定ビットレート）は再生互換性重視、VBR（可変ビットレート）は容量と音質のバランス重視です。",
            );
            let modes =
                "CBR（固定ビットレート）は再生互換性重視、VBR（可変ビットレート）は容量と音質のバランス重視です。";
            small(ui, modes, p.text_secondary);
            radio_group(
                ui,
                "MP3 ビットレートモード",
                modes,
                &mut settings.mp3_mode,
                [(Mp3Mode::Cbr, "CBR"), (Mp3Mode::Vbr, "VBR")],
                !locked,
            );
            match settings.mp3_mode {
                Mp3Mode::Cbr => {
                    let label = ui
                        .label(theme::text_small("ビットレート", p.text_secondary))
                        .id;
                    let mut chosen = settings.mp3_kbps;
                    ui.add_enabled_ui(!locked, |ui| {
                        theme::combo_box("mp3-kbps")
                            .width(ui.available_width())
                            .selected_text(format!("{} kbps", chosen.as_kbps()))
                            .show_ui(ui, |ui| {
                                for kbps in Mp3CbrKbps::ALL {
                                    ui.selectable_value(
                                        &mut chosen,
                                        kbps,
                                        format!("{} kbps", kbps.as_kbps()),
                                    );
                                }
                            })
                            .response
                            .labelled_by(label);
                    });
                    settings.mp3_kbps = chosen;
                }
                Mp3Mode::Vbr => {
                    let mut quality = settings.mp3_vbr_quality.value();
                    slider_row(
                        ui,
                        SliderSpec {
                            label: "VBR 音質",
                            range: 0.0..=9.0,
                            step: 1.0,
                            unit: "",
                            suffix: "（0 が最高、9 が最低）",
                            help: None,
                        },
                        &mut quality,
                        !locked,
                    );
                    if let Ok(quality) = Mp3VbrQuality::new(quality) {
                        settings.mp3_vbr_quality = quality;
                    }
                }
            }
        }

        if formats.contains(OutputFormatKind::Ogg) {
            section_divider(ui);
            heading(ui, "OGG 出力");
            let label = ui.label(theme::text_small("OGG 音質", p.text_secondary)).id;
            let current = settings.ogg_quality.value();
            let selected = OGG_QUALITIES
                .iter()
                .find(|(quality, _)| *quality == current)
                .map_or("", |(_, text)| text);
            let mut chosen = current;
            ui.add_enabled_ui(!locked, |ui| {
                theme::combo_box("ogg-quality")
                    .width(ui.available_width())
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for (quality, text) in OGG_QUALITIES {
                            ui.selectable_value(&mut chosen, quality, text);
                        }
                    })
                    .response
                    .labelled_by(label);
            });
            if let Ok(quality) = OggQuality::new(chosen) {
                settings.ogg_quality = quality;
            }
            checkbox(
                ui,
                &mut settings.ogg_mono,
                Some(theme::text_body("モノラルにする", p.text_primary)),
                !locked,
            );
            small(
                    ui,
                    "48 kHz を超える音源は 48 kHz に変換します。ループ素材は「無音正規化」をオフにすると元の長さを保てます。",
                    p.text_secondary,
                );
            let ogg_meta_lbl = ui
                .label(theme::text_small("OGG タグ出力", p.text_secondary))
                .id;
            ui.add_enabled_ui(!locked, |ui| {
                theme::combo_box("convert-ogg-meta-mode")
                    .width(ui.available_width())
                    .selected_text(match settings.metadata_options.ogg_metadata_mode {
                        OggMetadataMode::None => "なし（軽量出力の既定）",
                        OggMetadataMode::TextOnly => "テキストタグのみ (Vorbis Comment)",
                        OggMetadataMode::Full => "テキスト + ジャケット埋め込み",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut settings.metadata_options.ogg_metadata_mode,
                            OggMetadataMode::None,
                            "なし（軽量出力の既定）",
                        );
                        ui.selectable_value(
                            &mut settings.metadata_options.ogg_metadata_mode,
                            OggMetadataMode::TextOnly,
                            "テキストタグのみ (Vorbis Comment)",
                        );
                        ui.selectable_value(
                            &mut settings.metadata_options.ogg_metadata_mode,
                            OggMetadataMode::Full,
                            "テキスト + ジャケット埋め込み",
                        );
                    })
                    .response
                    .labelled_by(ogg_meta_lbl);
            });
            small(
                ui,
                "ファイル容量を抑えるため、既定は「なし（書き込まない）」です。",
                p.text_secondary,
            );
        }

        // Silence detection threshold reference + Auto fade-out (v2 §2.4 #3, AC12)
        section_divider(ui);
        heading_with_info(
            ui,
            "無音の判定しきい値（-60 dBFS）",
            "dBFS = デシベルフルスケール。0 が最大音量で、-60 dBFS はほとんど聞こえない静かな音量です。",
        );
        small(
            ui,
            "この音量より小さい区間を無音とみなして冒頭・末尾の長さをそろえます。",
            p.text_secondary,
        );
        ui.add_space(theme::SPACE_1);
        let fade_enabled = !locked && settings.normalize_enabled;
        let mut fading = settings.fade_out.is_some();
        if toggle_row(
            ui,
            "自動フェードアウト",
            "末尾に音が残っているとき、音量を滑らかに下げます",
            &mut fading,
            fade_enabled,
        )
        .changed()
        {
            settings.fade_out = fading.then(FadeOut::default);
        }
        if let Some(fade) = settings.fade_out.map(FadeOut::config) {
            let (mut length, mut threshold, mut window) =
                (fade.fade_len_ms, fade.threshold_dbfs, fade.detect_window_ms);
            let spec = |label, range, step, unit, help| SliderSpec {
                label,
                range,
                step,
                unit,
                suffix: "",
                help,
            };
            slider_row(
                ui,
                spec("フェード長", 500.0..=5_000.0, 100.0, "ms", None),
                &mut length,
                fade_enabled,
            );
            slider_row(
                    ui,
                    spec(
                        "検出しきい値",
                        -60.0..=0.0,
                        1.0,
                        "dBFS",
                        Some(
                            "dBFS = デシベルフルスケール。0 が最大音量で、値が低いほど静かな音を表します。",
                        ),
                    ),
                    &mut threshold,
                    fade_enabled,
                );
            slider_row(
                ui,
                spec("検出区間", 100.0..=2_000.0, 50.0, "ms", None),
                &mut window,
                fade_enabled,
            );
            settings.fade_out = Some(FadeOut::new(length, threshold, window));
        }

        // Metadata & C2PA
        section_divider(ui);
        heading_with_info(
            ui,
            "メタデータと C2PA",
            "C2PA = 生成 AI ツールなどが音声・画像ファイルへ記録する来歴情報です。",
        );
        if formats.contains(OutputFormatKind::Mp3) || formats.contains(OutputFormatKind::Flac) {
            toggle_row(
                ui,
                "WAV メタデータをコピー",
                "LIST/INFO や埋め込み ID3 を MP3・FLAC タグへ引き継ぎます",
                &mut settings.copy_metadata,
                !locked,
            );
        }
        if formats.contains(OutputFormatKind::Wav)
            || formats.contains(OutputFormatKind::Mp3)
            || formats.contains(OutputFormatKind::Flac)
            || (formats.contains(OutputFormatKind::Ogg)
                && settings.metadata_options.ogg_metadata_mode == OggMetadataMode::Full)
        {
            toggle_row(
                ui,
                "C2PA を残す",
                "オフ（既定）の場合、生成 AI ツールが付与した来歴データ（C2PA）を変換前に自動で取り除きます",
                &mut settings.keep_c2pa,
                !locked,
            );
        }
        if formats.contains(OutputFormatKind::Wav) {
            let wav_lbl = ui
                .label(theme::text_small("WAV タグ書き込み方式", p.text_secondary))
                .id;
            ui.add_enabled_ui(!locked, |ui| {
                theme::combo_box("convert-wav-tag-policy")
                    .width(ui.available_width())
                    .selected_text(wav_tag_policy_label(
                        settings.metadata_options.wav_tag_policy,
                    ))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut settings.metadata_options.wav_tag_policy,
                            WavTagPolicy::Id3AndListInfoSync,
                            wav_tag_policy_label(WavTagPolicy::Id3AndListInfoSync),
                        );
                        ui.selectable_value(
                            &mut settings.metadata_options.wav_tag_policy,
                            WavTagPolicy::Id3Only,
                            wav_tag_policy_label(WavTagPolicy::Id3Only),
                        );
                        ui.selectable_value(
                            &mut settings.metadata_options.wav_tag_policy,
                            WavTagPolicy::ListInfoOnly,
                            wav_tag_policy_label(WavTagPolicy::ListInfoOnly),
                        );
                    })
                    .response
                    .labelled_by(wav_lbl);
            });
            small(
                ui,
                "ソフト間の互換性を保つため、標準は ID3 と LIST INFO の両方へ同じタグを書きます。",
                p.text_secondary,
            );
            small(
                ui,
                "WAV 出力時は C2PA 以外のチャンクをバイト単位で保持します。",
                p.text_tertiary,
            );
        }
        if formats.contains(OutputFormatKind::Wav) || formats.contains(OutputFormatKind::Mp3) {
            let id3_lbl = ui
                .label(theme::text_small("ID3v2 バージョン", p.text_secondary))
                .id;
            ui.add_enabled_ui(!locked, |ui| {
                theme::combo_box("convert-id3-version")
                    .width(ui.available_width())
                    .selected_text(id3v2_policy_label(settings.metadata_options.id3v2_version))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut settings.metadata_options.id3v2_version,
                            Id3v2VersionPolicy::Preserve,
                            id3v2_policy_label(Id3v2VersionPolicy::Preserve),
                        );
                        ui.selectable_value(
                            &mut settings.metadata_options.id3v2_version,
                            Id3v2VersionPolicy::V24Utf8,
                            id3v2_policy_label(Id3v2VersionPolicy::V24Utf8),
                        );
                        ui.selectable_value(
                            &mut settings.metadata_options.id3v2_version,
                            Id3v2VersionPolicy::V23Utf16,
                            id3v2_policy_label(Id3v2VersionPolicy::V23Utf16),
                        );
                    })
                    .response
                    .labelled_by(id3_lbl);
            });
        }
        if formats.contains(OutputFormatKind::Flac) {
            small(
                    ui,
                    "FLAC では 8、16、24-bit の整数 PCM（96 kHz、8 ch まで）を無劣化で変換します。32-bit 音源は劣化を防ぐため変換しません。",
                    p.text_secondary,
                );
        }

        // Format reference (moved here from permanent strip per §4.9)
        section_divider(ui);
        heading(ui, "各形式の目安");
        for (_, name, desc) in FORMATS {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                ui.label(theme::text_emphasis(name, p.text_primary));
                ui.label(theme::text_small(desc, p.text_secondary));
            });
        }
    });
}

/// egui's own parser, but full-width ASCII (what the Japanese IME types) reads
/// as ASCII. Without this, `１２００` is dropped and the field keeps its old value.
pub(super) fn parse_ms(text: &str) -> Option<f64> {
    normalize_fullwidth_digits(text).parse().ok()
}

/// Normalizes full-width ASCII characters (and Unicode minus) typed with a Japanese IME
/// into ASCII so numeric fields never drop full-width digits (§4.4).
pub(super) fn normalize_fullwidth_digits(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '−' | 'ー' => '-',
            _ => c,
        })
        .collect()
}

/// Parses an unsigned integer allowing Japanese IME full-width digits (`０`..`９`).
pub(super) fn parse_fullwidth_u32(text: &str) -> Option<u32> {
    let normalized = normalize_fullwidth_digits(text);
    if normalized.is_empty() {
        return None;
    }
    normalized.parse().ok()
}

/// The `aria-expanded` toggle of a collapsible section (32 px tall, A7).
pub(super) fn disclosure(ui: &mut Ui, label: &str, open: &mut bool) {
    let p = theme::palette(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(
        vec2(
            ui.available_width().max(theme::CONTROL_HEIGHT),
            theme::CONTROL_HEIGHT,
        ),
        Sense::click(),
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_expanded(*open);
        node.add_action(AccessAction::Expand);
        node.add_action(AccessAction::Collapse);
    });
    let requested = ui.input(|input| {
        if input.has_accesskit_action_request(response.id, AccessAction::Expand) {
            Some(true)
        } else if input.has_accesskit_action_request(response.id, AccessAction::Collapse) {
            Some(false)
        } else {
            None
        }
    });
    if response.clicked() {
        *open = !*open;
    }
    if let Some(requested) = requested {
        *open = requested;
    }
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    let painter = ui.painter();
    painter.text(
        pos2(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        theme::font_emphasis(),
        p.text_primary,
    );
    let chevron = pos2(rect.right() - theme::SPACE_2, rect.center().y);
    paint_chevron(ui, chevron, *open, p.text_secondary);
}

/// WAI-ARIA radio group: only the selected option is a Tab stop, and the
/// arrow keys move the selection and the focus together.
fn radio_group<T: Copy + PartialEq, const N: usize>(
    ui: &mut Ui,
    name: &str,
    description: &str,
    value: &mut T,
    options: [(T, &str); N],
    enabled: bool,
) {
    let group = UiBuilder::new()
        .accessibility_role(Role::RadioGroup)
        .accessibility_label(name);
    ui.add_enabled_ui(enabled, |ui| {
        ui.scope_builder(group, |ui| {
            let id = ui.unique_id();
            ui.ctx()
                .accesskit_node_builder(id, |node| node.set_description(description));
            ui.horizontal(|ui| {
                let responses: Vec<Response> = options
                    .iter()
                    .map(|(option, label)| radio_pill(ui, label, *option == *value))
                    .collect();
                for (response, (option, _)) in responses.iter().zip(&options) {
                    if response.clicked() {
                        *value = *option;
                    }
                }
                let Some(focused) = responses.iter().position(Response::has_focus) else {
                    return;
                };
                let arrows = EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                };
                ui.memory_mut(|memory| memory.set_focus_lock_filter(responses[focused].id, arrows));
                let step = ui.input_mut(|input| {
                    let mut forward = input.consume_key(Modifiers::NONE, Key::ArrowRight);
                    forward |= input.consume_key(Modifiers::NONE, Key::ArrowDown);
                    let mut back = input.consume_key(Modifiers::NONE, Key::ArrowLeft);
                    back |= input.consume_key(Modifiers::NONE, Key::ArrowUp);
                    isize::from(forward) - isize::from(back)
                });
                if step != 0 && ui.is_enabled() {
                    let next = (focused as isize + step).rem_euclid(N as isize) as usize;
                    *value = options[next].0;
                    responses[next].request_focus();
                }
            });
        });
    });
}

fn radio_pill(ui: &mut Ui, label: &str, selected: bool) -> Response {
    let p = theme::palette(ui.ctx());
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        theme::font_emphasis(),
        Color32::PLACEHOLDER,
    );
    let width = theme::round_up_grid(galley.size().x + theme::SPACE_8).max(theme::CONTROL_HEIGHT);
    let size = vec2(width, theme::CONTROL_HEIGHT);
    let sense = if selected {
        Sense::click()
    } else {
        Sense::CLICK
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response
        .widget_info(|| WidgetInfo::selected(Role::RadioButton, ui.is_enabled(), selected, label));
    let (border, fill, text) = if selected {
        (p.signal, p.bg_raised, p.signal)
    } else if response.hovered() && ui.is_enabled() {
        (p.line_control, p.bg_raised, p.text_primary)
    } else {
        (p.line_control, p.bg_surface, p.text_secondary)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_CONTROL,
        fill,
        Stroke::new(theme::hair(ui.ctx()), border),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, text);
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    response
}

struct SliderSpec<'a> {
    label: &'a str,
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    unit: &'a str,
    suffix: &'a str,
    help: Option<&'a str>,
}

fn slider_row<N: egui::emath::Numeric + std::fmt::Display>(
    ui: &mut Ui,
    spec: SliderSpec<'_>,
    value: &mut N,
    enabled: bool,
) {
    let p = theme::palette(ui.ctx());
    let num = |color| TextFormat::simple(theme::font_num_small(), color);
    let mut reading = LayoutJob::default();
    reading.append(&value.to_string(), 0.0, num(p.text_primary));
    reading.append(spec.unit, 2.0, num(p.text_tertiary));
    reading.append(spec.suffix, 6.0, num(p.text_tertiary));
    let label = spread(ui, theme::text_small(spec.label, p.text_secondary), reading);
    let (start, end) = (*spec.range.start(), *spec.range.end());
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            let width = ui.available_width();
            let spacing = ui.spacing_mut();
            spacing.slider_width = width;
            spacing.interact_size.y = theme::CONTROL_HEIGHT;
            spacing.slider_rail_height = 4.0;
            // egui paints the handle from the control height / 2.5, then adds
            // expansion to each side. Fit a 20 × 24 handle in the 32 px control (B3).
            let handle_radius = theme::CONTROL_HEIGHT / 2.5;
            let handle_expansion = theme::SPACE_6 / 2.0 - handle_radius;
            let handle_aspect = (10.0 - handle_expansion) / handle_radius;
            let visuals = ui.visuals_mut();
            visuals.selection.bg_fill = p.signal;
            visuals.widgets.inactive.bg_fill = p.line_control;
            visuals.widgets.noninteractive.expansion = handle_expansion;
            for state in [
                &mut visuals.widgets.inactive,
                &mut visuals.widgets.hovered,
                &mut visuals.widgets.active,
            ] {
                state.fg_stroke = Stroke::new(theme::STROKE_FOCUS, p.signal);
                state.expansion = handle_expansion;
            }
            ui.add(
                egui::Slider::from_get_set(start..=end, |set| {
                    if let Some(new) = set {
                        *value = N::from_f64(new);
                    }
                    value.to_f64()
                })
                .step_by(spec.step)
                .trailing_fill(true)
                .handle_shape(egui::style::HandleShape::Rect {
                    aspect_ratio: handle_aspect,
                })
                .show_value(false),
            )
        })
        .inner
        .labelled_by(label);
    if let Some(help) = spec.help {
        describe(&response, help);
        small(ui, help, p.text_secondary);
    }
}

fn spread(ui: &mut Ui, left: RichText, mut right: LayoutJob) -> egui::Id {
    let avail = ui.available_width();
    let left_w = theme::text_width(ui, left.clone());
    let right_galley = ui.painter().layout_job(right.clone());
    let right_w = right_galley.size().x;
    if left_w + theme::SPACE_2 + right_w <= avail {
        ui.allocate_ui_with_layout(
            vec2(avail, 0.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                let left_id = ui.label(left).id;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(right_galley);
                });
                left_id
            },
        )
        .inner
    } else {
        right.wrap.max_width = avail;
        let wrapped_right = ui.painter().layout_job(right);
        ui.vertical(|ui| {
            ui.set_max_width(avail);
            let left_id = ui.add(egui::Label::new(left).wrap()).id;
            ui.label(wrapped_right);
            left_id
        })
        .inner
    }
}

/// A title and a description on the left, the 32×32 checkbox on the right.
fn toggle_row(
    ui: &mut Ui,
    title: &str,
    description: &str,
    value: &mut bool,
    enabled: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    ui.horizontal(|ui| {
        let text_width = (ui.available_width() - theme::CONTROL_HEIGHT - theme::SPACE_2).max(80.0);
        let title_id = ui
            .allocate_ui_with_layout(vec2(text_width, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let title = ui.label(theme::text_emphasis(title, p.text_primary));
                small(ui, description, p.text_secondary);
                title.id
            })
            .inner;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let response = checkbox(ui, value, None, enabled).labelled_by(title_id);
            describe(&response, description);
            response
        })
        .inner
    })
    .inner
}

/// A signal-filled checkbox guaranteed >= 32×32 hit target (A7, §6.6),
/// keeping WCAG contrast on both Ink and Paper.
pub(super) fn checkbox(
    ui: &mut Ui,
    value: &mut bool,
    text: Option<RichText>,
    enabled: bool,
) -> Response {
    checkbox_with_sense(ui, value, text, enabled, Sense::click())
}

/// [`checkbox`] with a chosen sense: a table row's box takes clicks but no Tab
/// stop, since the table's cell cursor toggles the row with Space (§6.3).
pub(super) fn checkbox_with_sense(
    ui: &mut Ui,
    value: &mut bool,
    text: Option<RichText>,
    enabled: bool,
    sense: Sense,
) -> Response {
    let p = theme::palette(ui.ctx());
    ui.add_enabled_ui(enabled, |ui| match text {
        None => {
            let (rect, mut response) =
                ui.allocate_exact_size(vec2(theme::CONTROL_HEIGHT, theme::CONTROL_HEIGHT), sense);
            if response.clicked() {
                *value = !*value;
                response.mark_changed();
            }
            response
                .widget_info(|| WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *value, ""));
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_toggled(if *value {
                    Toggled::True
                } else {
                    Toggled::False
                });
            });
            let box_rect = Rect::from_center_size(rect.center(), vec2(16.0, 16.0));
            let (fill, border) = if *value {
                (p.signal, p.signal)
            } else if response.hovered() && ui.is_enabled() {
                (p.bg_overlay, p.signal)
            } else {
                (p.bg_raised, p.line_control)
            };
            let painter = ui.painter();
            painter.rect(
                box_rect,
                theme::RADIUS_CONTROL,
                fill,
                Stroke::new(theme::hair(ui.ctx()), border),
                egui::StrokeKind::Inside,
            );
            if *value {
                let c = box_rect.center();
                painter.add(Shape::line(
                    vec![
                        c + vec2(-3.5, 0.0),
                        c + vec2(-1.0, 2.8),
                        c + vec2(3.8, -2.8),
                    ],
                    Stroke::new(theme::STROKE_FOCUS, p.signal_on),
                ));
            }
            if response.has_focus() {
                theme::focus_ring(ui, box_rect, theme::RADIUS_CONTROL);
            }
            response
        }
        Some(text) => {
            if *value {
                let hair = theme::hair(ui.ctx());
                let widgets = &mut ui.visuals_mut().widgets;
                for state in [
                    &mut widgets.inactive,
                    &mut widgets.hovered,
                    &mut widgets.active,
                ] {
                    state.bg_fill = p.signal;
                    state.bg_stroke = Stroke::new(hair, p.signal);
                    state.fg_stroke = Stroke::new(theme::STROKE_FOCUS, p.signal_on);
                }
            }
            let response = ui.add(egui::Checkbox::new(value, theme::grid_text(ui, text)));
            if response.has_focus() {
                theme::focus_ring(ui, response.rect, theme::RADIUS_CONTROL);
            }
            response
        }
    })
    .inner
}

pub(super) fn heading(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.ctx());
    ui.label(theme::text_emphasis(text, p.text_primary));
}

/// Section heading paired with a quiet 16×16 info (`i`) icon showing an in-place jargon tooltip (v3 §5.2, C7-v2).
fn heading_with_info(ui: &mut Ui, text: &str, explanation: &str) {
    let p = theme::palette(ui.ctx());
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = theme::LINE_HEIGHT_BODY;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
            ui.label(theme::text_emphasis(text, p.text_primary));
            let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
            resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, format!("{text}の説明")));
            let color = if resp.hovered() {
                p.text_primary
            } else {
                p.text_secondary
            };
            paint_info(ui, rect.center(), color);
            theme::hover_text(resp, explanation);
        });
    });
}

pub(super) fn small(ui: &mut Ui, text: &str, color: Color32) -> Response {
    ui.add(egui::Label::new(theme::text_body_wrap(text, color)).wrap())
}

/// Symmetric `GAP_SECTION` (24 pt) horizontal section divider (12 pt above + hairline + 12 pt below;
/// compensates for parent `item_spacing.y` so top and bottom air are always equal, v3 §3.1).
pub(super) fn section_divider(ui: &mut Ui) {
    let p = theme::palette(ui.ctx());
    let half = theme::GAP_SECTION * 0.5;
    let before = (half - ui.spacing().item_spacing.y).max(0.0);
    if before > 0.0 {
        ui.add_space(before);
    }
    let y = ui.cursor().top();
    theme::hline_hair(ui, ui.max_rect().x_range(), y, p.line_hair);
    ui.add_space(half);
}
