//! The Tag Edit inspector in the right-hand 320 px slot (an overlay below 900 px),
//! built like Convert's: the editing target, the artwork, the tags with their
//! `⋯` menus, the other tags, custom tags and the file diagnostics (design doc
//! §4.2, §4.4, §4.5). The artwork texture cache is shared by both workspaces.

use std::collections::HashMap;
use std::path::PathBuf;

use egui::accesskit::Role;
use egui::{
    vec2, Align, Align2, Context, Frame, Id, Layout, Margin, Rect, Sense, Stroke, TextureHandle,
    TextureOptions, Ui, WidgetInfo,
};

use super::metadata_table::metadata_track_playback_request;
use super::playback_bar::{row_play_button_with_verb, PlayVerb, RowPlayState};
use super::queue::{
    auto_notice_block, button, describe, icon_button, menu_item_button, paint_close, paint_image,
    paint_menu_dots, paint_warning, plain_c2pa_location_ja, toggle_button, Tone,
    TAG_ADJUST_PLAY_COL_MIN_WIDTH,
};
use super::settings::{checkbox, disclosure, heading, parse_fullwidth_u32, section_divider, small};
use super::theme;
use super::{Action, ArtworkPickerTarget};
use crate::format::{format_bytes, format_duration_short_ms};
use crate::metadata::actions::{evaluate_actions, TagAction};
use crate::metadata::artwork::decode_rgba_thumbnail;
use crate::metadata::edit::ExtractArtworkOptions;
use crate::metadata::model::{
    ArtworkOptimizeSpec, ArtworkSquareMode, ArtworkTargetFormat, FieldPatch, Id3v2VersionPolicy,
    ImageInput, PictureKind, PicturePatch, PictureSlot, TagPatch, TrackMetadata, WavTagPolicy,
};
use crate::session::metadata::{
    selected_custom_tags, ArtworkAttachMode, MetadataCommand, MetadataEntry, MetadataEntryId,
    MetadataSession, SelectedValue, StagedPictureOp,
};
use crate::session::playback::{PlaybackCommand, PlaybackSession, PlaybackTrackKey};

const MAX_CACHED_TEXTURES: usize = 64;
const MIXED_HINT: &str = "（曲ごとに異なる）";

/// Bounded cache of decoded cover artwork textures keyed by SHA-256 digest.
#[derive(Default)]
pub(super) struct ArtworkTextureCache {
    entries: HashMap<String, Option<TextureHandle>>,
    order: Vec<String>,
}

impl ArtworkTextureCache {
    pub(super) fn get_or_load(
        &mut self,
        ctx: &Context,
        slot: &PictureSlot,
    ) -> Option<&TextureHandle> {
        let key = &slot.sha256;
        if !self.entries.contains_key(key) {
            let loaded = slot.raw_bytes.as_deref().and_then(|bytes| {
                let (w, h, rgba) = decode_rgba_thumbnail(bytes, 256).ok()?;
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                Some(ctx.load_texture(format!("artwork-{key}"), image, TextureOptions::LINEAR))
            });
            if self.order.len() >= MAX_CACHED_TEXTURES {
                if let Some(evict) = self.order.first().cloned() {
                    self.order.remove(0);
                    self.entries.remove(&evict);
                }
            }
            self.order.push(key.clone());
            self.entries.insert(key.clone(), loaded);
        }
        self.entries.get(key).and_then(Option::as_ref)
    }

    pub(super) fn get_or_load_bytes(
        &mut self,
        ctx: &Context,
        key: &str,
        bytes: &[u8],
    ) -> Option<&TextureHandle> {
        if !self.entries.contains_key(key) {
            let loaded = decode_rgba_thumbnail(bytes, 256).ok().map(|(w, h, rgba)| {
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                ctx.load_texture(format!("artwork-{key}"), image, TextureOptions::LINEAR)
            });
            if self.order.len() >= MAX_CACHED_TEXTURES {
                if let Some(evict) = self.order.first().cloned() {
                    self.order.remove(0);
                    self.entries.remove(&evict);
                }
            }
            self.order.push(key.to_owned());
            self.entries.insert(key.to_owned(), loaded);
        }
        self.entries.get(key).and_then(Option::as_ref)
    }
}

/// Persistent UI state for the shared metadata inspector.
pub(super) struct InspectorState {
    pub advanced_open: bool,
    pub custom_open: bool,
    pub diagnostics_open: bool,
    pub selected_picture_index: usize,
    pub show_picture_strip: bool,
    pub add_picture_kind: PictureKind,
    pub optimize_open: bool,
    pub optimize_spec: ArtworkOptimizeSpec,
    pub optimize_max_dim_text: String,
    pub optimize_quality_text: String,
    pub extract_open: bool,
    pub extract_options: ExtractArtworkOptions,
    pub new_custom_key: String,
    pub new_custom_val: String,
    pub convert_advanced_open: bool,
    pub convert_custom_open: bool,
    pub convert_new_custom_key: String,
    pub convert_new_custom_val: String,
    pub textures: ArtworkTextureCache,
}

impl Default for InspectorState {
    fn default() -> Self {
        let optimize_spec = ArtworkOptimizeSpec {
            max_dimension: Some(1400),
            square_mode: ArtworkSquareMode::None,
            target_format: ArtworkTargetFormat::Jpeg,
            jpeg_quality: Some(90),
            strip_c2pa: true,
        };
        Self {
            advanced_open: false,
            custom_open: false,
            diagnostics_open: false,
            selected_picture_index: 0,
            show_picture_strip: false,
            add_picture_kind: PictureKind::CoverBack,
            optimize_open: false,
            optimize_spec,
            optimize_max_dim_text: "1400".to_owned(),
            optimize_quality_text: "90".to_owned(),
            extract_open: false,
            extract_options: ExtractArtworkOptions::default(),
            new_custom_key: String::new(),
            new_custom_val: String::new(),
            convert_advanced_open: false,
            convert_custom_open: false,
            convert_new_custom_key: String::new(),
            convert_new_custom_val: String::new(),
            textures: ArtworkTextureCache::default(),
        }
    }
}

impl InspectorState {
    pub(super) fn apply_artwork_preset(&mut self, spec: ArtworkOptimizeSpec) {
        self.optimize_max_dim_text = spec
            .max_dimension
            .map(|v| v.to_string())
            .unwrap_or_default();
        self.optimize_quality_text = spec.jpeg_quality.unwrap_or(85).to_string();
        self.optimize_spec = spec;
    }
}

/// A field's name over its input, with the amber dot when it changed and the
/// words 「消去予定」 when the save clears it, as Convert's inspector writes it (§4.5).
fn field_label(ui: &mut Ui, label: &str, changed: bool, cleared: bool) -> Id {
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
            let id = ui.label(theme::text_small(label, color)).id;
            if cleared {
                ui.label(theme::text_small("消去予定", p.danger));
            } else if changed {
                let (dot_rect, dot_resp) =
                    ui.allocate_exact_size(vec2(8.0, theme::LINE_HEIGHT_SMALL), Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), theme::CHANGE_DOT_RADIUS, p.edited);
                dot_resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, "変更あり"));
            }
            id
        })
        .inner
    })
    .inner
}

/// The Tag Edit inspector (§4.2, §4.4): what is being edited, the artwork, the
/// main tags, and the rest behind 「そのほかの項目」, in Convert's order and with
/// Convert's parts. Flat: the slot it sits in draws no frame (C1).
#[allow(clippy::too_many_arguments)]
pub(super) fn show_metadata_inspector(
    ui: &mut Ui,
    session: &MetadataSession,
    playback: &PlaybackSession,
    state: &mut InspectorState,
    wide: bool,
    narrow_open: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let busy = session.is_busy();
    let selected = session.all_selected_entries();

    // Header for the narrow overlay (< 900 px), as Convert's has.
    if !wide {
        ui.horizontal(|ui| {
            ui.label(theme::text_heading("タグの編集", p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, "タグの編集を閉じる", true, paint_close).clicked() {
                    *narrow_open = false;
                }
            });
        });
        section_divider(ui);
    }

    // The thin bar stays visible, so a cut-off field reads as more below, and a field Tab
    // moves to below the fold scrolls up into view (B1).
    ui.spacing_mut().scroll = theme::scroll_style();
    let area = egui::ScrollArea::vertical()
        .id_salt("metadata-inspector-scroll")
        .auto_shrink([false, false]);
    theme::show_following_focus(area, ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;

        // Editing target (§4.4): Tag Edit has no shared layer, so nothing selected
        // means nothing to edit yet.
        ui.label(theme::text_small("編集対象", p.text_tertiary));
        match selected.as_slice() {
            [] => {
                small(
                    ui,
                    "編集したい曲を表から選んでください。複数選ぶとまとめて編集できます。",
                    p.text_secondary,
                );
                if !session.items.is_empty() {
                    let dirty = session.items.iter().filter(|e| e.is_dirty()).count();
                    kv_row(
                        ui,
                        "曲",
                        &format!("{} 曲", session.items.len()),
                        p.text_primary,
                    );
                    if dirty > 0 {
                        kv_row(ui, "未保存", &format!("{dirty} 曲"), p.edited);
                    }
                }
                return;
            }
            [entry] => {
                // On narrow viewports (< 620 pt) where the table hides the Play column (V3/V4),
                // provide a direct 32×32 mini play trigger beside the single selected track name.
                if ui.ctx().content_rect().width() < TAG_ADJUST_PLAY_COL_MIN_WIDTH {
                    let row_w = ui.available_width();
                    ui.horizontal(|ui| {
                        ui.set_width(row_w);
                        ui.set_min_height(theme::CONTROL_HEIGHT);
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        let name_w = (row_w - theme::CONTROL_HEIGHT - theme::SPACE_2).max(60.0);
                        ui.allocate_ui_with_layout(
                            vec2(name_w, theme::CONTROL_HEIGHT),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_width(name_w);
                                ui.set_max_width(name_w);
                                theme::truncated_label(
                                    ui,
                                    theme::text_emphasis(&entry.file_name, p.text_primary),
                                );
                            },
                        );
                        let play_state = RowPlayState::for_track(
                            playback,
                            &PlaybackTrackKey::MetadataTrack(entry.id),
                        );
                        let play_reason = busy.then_some("処理中は再生できません");
                        let play_resp = row_play_button_with_verb(
                            ui,
                            &entry.file_name,
                            play_state,
                            PlayVerb::Play,
                            !busy,
                            play_reason,
                            Sense::click(),
                            false,
                        );
                        if play_resp.clicked() {
                            actions.push(Action::Playback(PlaybackCommand::PlayTrack(
                                metadata_track_playback_request(entry),
                            )));
                        }
                    });
                } else {
                    theme::truncated_label(
                        ui,
                        theme::text_emphasis(&entry.file_name, p.text_primary),
                    );
                }
                let full = entry.path.display().to_string();
                let short = super::confirm::middle_ellipsis_to_width(
                    ui,
                    &full,
                    theme::font_small(),
                    ui.available_width().max(120.0),
                );
                theme::hover_text(ui.label(theme::text_small(short, p.text_tertiary)), full);
            }
            many => {
                ui.label(theme::text_emphasis(
                    format!("選択した {} 曲", many.len()),
                    p.text_primary,
                ));
                let dirty = many.iter().filter(|e| e.is_dirty()).count();
                if dirty > 0 {
                    ui.label(theme::text_small(format!("未保存の曲 {dirty}"), p.edited));
                }
            }
        }
        section_divider(ui);

        metadata_artwork_section(ui, session, &selected, state, !busy, actions);
        section_divider(ui);

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;
            metadata_core_fields(ui, &selected, !busy, actions);
        });
        section_divider(ui);

        disclosure(ui, "そのほかの項目", &mut state.advanced_open);
        if state.advanced_open {
            ui.add_space(theme::GAP_RELATED);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;
                metadata_advanced_fields(ui, &selected, !busy, actions);
            });
        }
        section_divider(ui);

        let custom_map = selected_custom_tags(&selected);
        let custom_label = format!("拡張タグ ({} 件)", custom_map.len());
        disclosure(ui, &custom_label, &mut state.custom_open);
        if state.custom_open {
            ui.add_space(theme::GAP_RELATED);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = theme::GAP_GROUP;
                metadata_custom_tags_section(
                    ui,
                    &custom_map,
                    &mut state.new_custom_key,
                    &mut state.new_custom_val,
                    !busy,
                    actions,
                );
            });
        }
        section_divider(ui);

        let attention = selected
            .iter()
            .filter(|e| e.has_c2pa() || e.has_wav_sync_mismatch())
            .count();
        let diag_label = if attention > 0 {
            format!("ファイルの診断（注意 {attention} 件）")
        } else {
            "ファイルの診断".to_owned()
        };
        disclosure(ui, &diag_label, &mut state.diagnostics_open);
        if state.diagnostics_open {
            ui.add_space(theme::SPACE_1);
            metadata_diagnostics_section(
                ui,
                &selected,
                session.edit_settings.write.strip_c2pa,
                !busy,
                actions,
            );
        }
    });
}

/// A label and its value on one line, in both inspectors (C8).
pub(super) fn kv_row(ui: &mut Ui, key: &str, value: &str, value_color: egui::Color32) {
    let p = theme::palette(ui.ctx());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        ui.allocate_ui_with_layout(
            vec2(96.0, 18.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_width(96.0);
                theme::truncated_label(ui, theme::text_small(key, p.text_tertiary));
            },
        );
        ui.add(egui::Label::new(theme::text_small(value, value_color)).wrap());
    });
}

/// The artwork as Convert shows it (§4.2): a 72 px thumbnail that opens the file
/// dialog, its size and format on two lines, 「選ぶ」「貼り付け」 and a `⋯` menu
/// for everything else.
fn metadata_artwork_section(
    ui: &mut Ui,
    session: &MetadataSession,
    selected: &[&MetadataEntry],
    state: &mut InspectorState,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let target = ArtworkPickerTarget::MetadataSelected(ArtworkAttachMode::ReplaceFront);

    // Determine uniform / mixed artwork across selection
    let first_pics = &selected[0].draft.pictures;
    let all_same_pics = selected.iter().all(|e| {
        e.draft.pictures.len() == first_pics.len()
            && e.draft
                .pictures
                .iter()
                .zip(first_pics)
                .all(|(a, b)| a.sha256 == b.sha256 && a.picture_type == b.picture_type)
    });
    let any_c2pa_pic = selected
        .iter()
        .any(|e| e.draft.pictures.iter().any(|p| p.has_c2pa));
    let any_pic = selected.iter().any(|e| !e.draft.pictures.is_empty());
    let changed = selected
        .iter()
        .any(|e| e.snapshot.metadata.pictures_differ(&e.draft));
    let cleared = changed
        && !any_pic
        && selected
            .iter()
            .any(|e| !e.snapshot.metadata.pictures.is_empty());

    if !first_pics.is_empty() && state.selected_picture_index >= first_pics.len() {
        state.selected_picture_index = 0;
    }
    let preview_slot: Option<&PictureSlot> = if all_same_pics {
        first_pics
            .get(state.selected_picture_index)
            .or_else(|| first_pics.first())
    } else {
        None
    };

    field_label(ui, "ジャケット", changed, cleared);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_3;

        // 72 × 72 thumbnail slot (RADIUS_ARTWORK = 2 px, 4 px grid multiple; B3)
        let (thumb_rect, thumb_resp) = ui.allocate_exact_size(vec2(72.0, 72.0), Sense::click());
        thumb_resp.widget_info(|| {
            WidgetInfo::labeled(Role::Button, enabled, "ジャケット画像を選択またはドロップ")
        });
        describe(
            &thumb_resp,
            "クリックで画像ファイルを選びます。画像のドロップと Ctrl+V の貼り付けもできます。",
        );
        if thumb_resp.clicked() && enabled {
            actions.push(Action::PickArtworkFile {
                target: target.clone(),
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

        let dim_line;
        let mut format_line = String::new();
        match preview_slot {
            Some(slot) => {
                match state.textures.get_or_load(ui.ctx(), slot) {
                    Some(tex) => {
                        let inner = thumb_rect.shrink(2.0);
                        let size = tex.resolution_vec2();
                        let scale =
                            (inner.width() / size.x.max(1.0)).min(inner.height() / size.y.max(1.0));
                        egui::Image::new((tex.id(), size * scale))
                            .corner_radius(theme::RADIUS_ARTWORK)
                            .paint_at(ui, Rect::from_center_size(inner.center(), size * scale));
                    }
                    None => paint_image(ui, thumb_rect.center(), p.text_secondary),
                }
                dim_line = match (slot.width, slot.height) {
                    (Some(w), Some(h)) => format!("{w}×{h}"),
                    _ => "寸法不明".to_owned(),
                };
                format_line = format!(
                    "{} {}",
                    short_mime(&slot.mime_type),
                    format_bytes(slot.byte_len as u64)
                );
            }
            None if cleared => {
                paint_image(ui, thumb_rect.center(), p.danger);
                dim_line = "上書き保存するときに消す".to_owned();
            }
            None if any_pic => {
                paint_image(ui, thumb_rect.center(), p.text_secondary);
                dim_line = MIXED_HINT.to_owned();
            }
            None => {
                paint_image(ui, thumb_rect.center(), p.line_control);
                dim_line = "ジャケットなし".to_owned();
            }
        }

        // Right column next to the thumbnail: what it is, then the buttons
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::SPACE_1;
            let dim_color = if cleared {
                p.danger
            } else if preview_slot.is_some() {
                p.text_primary
            } else {
                p.text_tertiary
            };
            ui.label(theme::text_small(dim_line, dim_color));
            if !format_line.is_empty() {
                ui.label(theme::text_small(format_line, p.text_secondary));
            }
            if all_same_pics && first_pics.len() > 1 {
                ui.label(theme::text_small(
                    format!(
                        "{} 枚のうち {} 枚目",
                        first_pics.len(),
                        state.selected_picture_index + 1
                    ),
                    p.text_tertiary,
                ));
            }
            ui.add_space(theme::SPACE_1);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                if button(ui, "選ぶ", Tone::Neutral, enabled).clicked() {
                    actions.push(Action::PickArtworkFile {
                        target: target.clone(),
                    });
                }
                if button(ui, "貼り付け", Tone::Neutral, enabled).clicked() {
                    actions.push(Action::PasteClipboardArtwork {
                        target: target.clone(),
                    });
                }
                let more = icon_button(ui, "ジャケットの操作", enabled, paint_menu_dots);
                egui::Popup::menu(&more).show(|ui| {
                    ui.set_min_width(200.0);
                    let can_opt = enabled && any_pic;
                    let opt_btn = menu_item_button(ui, "最適化…", can_opt);
                    if !can_opt {
                        let reason = if !enabled {
                            "処理中は編集できません"
                        } else {
                            "ジャケット画像がないため実行できません"
                        };
                        describe(&opt_btn, reason);
                        theme::hover_text(opt_btn, reason);
                    } else if opt_btn.clicked() {
                        state.optimize_open = true;
                        state.extract_open = false;
                    }
                    let extract_btn = menu_item_button(ui, "画像を抽出…", can_opt);
                    if !can_opt {
                        let reason = if !enabled {
                            "処理中は編集できません"
                        } else {
                            "ジャケット画像がないため抽出できません"
                        };
                        describe(&extract_btn, reason);
                        theme::hover_text(extract_btn, reason);
                    } else if extract_btn.clicked() {
                        state.extract_open = true;
                        state.optimize_open = false;
                    }
                    let can_strip = enabled && all_same_pics;
                    let strip_btn = menu_item_button(ui, "裏表紙や追加の画像…", can_strip);
                    if !can_strip {
                        let reason = if !enabled {
                            "処理中は編集できません"
                        } else {
                            "選択中の曲でジャケット構成が異なるため表示できません"
                        };
                        describe(&strip_btn, reason);
                        theme::hover_text(strip_btn, reason);
                    } else if strip_btn.clicked() {
                        state.show_picture_strip = true;
                    }
                    let clear_btn = menu_item_button(ui, "このジャケットを消す", can_opt);
                    if !can_opt {
                        let reason = if !enabled {
                            "処理中は編集できません"
                        } else {
                            "消去するジャケット画像がありません"
                        };
                        describe(&clear_btn, reason);
                        theme::hover_text(clear_btn, reason);
                    } else if clear_btn.clicked() {
                        let op = if all_same_pics && first_pics.len() > 1 {
                            StagedPictureOp::RemoveIndex(state.selected_picture_index)
                        } else {
                            StagedPictureOp::ClearAll
                        };
                        actions.push(Action::Metadata(MetadataCommand::MutateSelectedPictures {
                            op,
                            description: "ジャケットを消す".to_owned(),
                        }));
                    }
                });
            });
        });
    });

    // C2PA indicator reflects current direct-edit write setting (`strip_c2pa`; v2 §2.4 #3, §3.2, AC7)
    if any_c2pa_pic {
        if session.edit_settings.write.strip_c2pa {
            auto_notice_block(
                ui,
                "画像内の AI 来歴情報（C2PA）を除去",
                Some("上書き保存するときに自動で取り除きます（確認画面で残すこともできます）"),
            );
        } else {
            attention_line(
                ui,
                "注意: 画像内の AI 来歴情報（C2PA）を上書き保存後も保持します",
            );
            small(
                ui,
                "現在の上書き保存設定では C2PA を除去しません（確認画面で除去に切り替えられます）。",
                p.text_secondary,
            );
        }
    }

    // Front, back and other pictures, flat under the artwork (C1)
    let strip_visible = all_same_pics && (first_pics.len() > 1 || state.show_picture_strip);
    if strip_visible {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(theme::SPACE_1, theme::SPACE_1);
            for (idx, pic) in first_pics.iter().enumerate() {
                let label = format!("{}: {}", idx + 1, picture_kind_label(pic.picture_type));
                let active = idx == state.selected_picture_index;
                if toggle_button(ui, &label, active, enabled).clicked() {
                    state.selected_picture_index = idx;
                }
            }
            if button(ui, "+ 画像を追加", Tone::Neutral, enabled).clicked() {
                actions.push(Action::PickArtworkFile {
                    target: ArtworkPickerTarget::MetadataSelected(ArtworkAttachMode::Add {
                        picture_type: state.add_picture_kind,
                        description: String::new(),
                    }),
                });
            }
        });
        if let Some(current_pic) = first_pics.get(state.selected_picture_index) {
            ui.horizontal(|ui| {
                let lbl = ui.label(theme::text_small("種類", p.text_secondary)).id;
                let mut kind = current_pic.picture_type;
                ui.add_enabled_ui(enabled, |ui| {
                    theme::combo_box("picture-kind-select")
                        .selected_text(theme::grid_text(ui, picture_kind_label(kind)))
                        .show_ui(ui, |ui| {
                            for option in COMMON_PICTURE_KINDS {
                                ui.selectable_value(&mut kind, option, picture_kind_label(option));
                            }
                            theme::snap_popup_size(ui);
                        })
                        .response
                        .labelled_by(lbl);
                });
                if kind != current_pic.picture_type {
                    actions.push(Action::Metadata(MetadataCommand::MutateSelectedPictures {
                        op: StagedPictureOp::ChangeKind {
                            index: state.selected_picture_index,
                            kind,
                        },
                        description: "ジャケット種別を変更".to_owned(),
                    }));
                }
            });
        }
    }

    // One-click optimization section (flat raised band, no nested border per C1)
    if state.optimize_open && any_pic {
        artwork_optimize_panel(ui, session, preview_slot, state, enabled, actions);
    }

    // Extract artwork section (flat raised band, no nested border per C1)
    if state.extract_open && any_pic {
        artwork_extract_panel(ui, state, enabled, actions);
    }
}

fn artwork_optimize_panel(
    ui: &mut Ui,
    session: &MetadataSession,
    preview_slot: Option<&PictureSlot>,
    state: &mut InspectorState,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    Frame::new()
        .fill(p.bg_raised)
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(Margin::same(theme::SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            heading(ui, "ジャケット最適化");
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                for (label, max_dim, q) in [
                    ("配信標準 1400px", 1400_u32, 90_u8),
                    ("軽量 800px", 800, 85),
                    ("ミニマル 500px", 500, 80),
                ] {
                    let active = state.optimize_spec.max_dimension == Some(max_dim)
                        && state.optimize_spec.target_format == ArtworkTargetFormat::Jpeg
                        && state.optimize_spec.jpeg_quality == Some(q);
                    if toggle_button(ui, label, active, enabled).clicked() {
                        state.apply_artwork_preset(ArtworkOptimizeSpec {
                            max_dimension: Some(max_dim),
                            square_mode: state.optimize_spec.square_mode,
                            target_format: ArtworkTargetFormat::Jpeg,
                            jpeg_quality: Some(q),
                            strip_c2pa: state.optimize_spec.strip_c2pa,
                        });
                    }
                }
            });

            ui.columns(2, |cols| {
                let lbl = cols[0]
                    .label(theme::text_small("最大辺 (px)", p.text_secondary))
                    .id;
                let resp = cols[0]
                    .add_enabled(
                        enabled,
                        egui::TextEdit::singleline(&mut state.optimize_max_dim_text)
                            .hint_text("1400"),
                    )
                    .labelled_by(lbl);
                if resp.changed() {
                    state.optimize_spec.max_dimension =
                        parse_fullwidth_u32(&state.optimize_max_dim_text)
                            .filter(|&v| v > 0)
                            .map(|v| v.min(crate::metadata::MAX_ARTWORK_DIMENSION));
                }

                let q_lbl = cols[1]
                    .label(theme::text_small("JPEG 品質", p.text_secondary))
                    .id;
                let q_resp = cols[1]
                    .add_enabled(
                        enabled && state.optimize_spec.target_format == ArtworkTargetFormat::Jpeg,
                        egui::TextEdit::singleline(&mut state.optimize_quality_text)
                            .hint_text("85"),
                    )
                    .labelled_by(q_lbl);
                if q_resp.changed() {
                    if let Some(q) = parse_fullwidth_u32(&state.optimize_quality_text) {
                        state.optimize_spec.jpeg_quality = Some(q.clamp(1, 100) as u8);
                    }
                }
            });

            ui.horizontal(|ui| {
                let fmt_lbl = ui.label(theme::text_small("出力形式", p.text_secondary)).id;
                ui.add_enabled_ui(enabled, |ui| {
                    theme::combo_box("opt-format")
                        .width(100.0)
                        .selected_text(theme::grid_text(
                            ui,
                            match state.optimize_spec.target_format {
                                ArtworkTargetFormat::Jpeg => "JPEG",
                                ArtworkTargetFormat::Png => "PNG",
                                ArtworkTargetFormat::Keep => "形式維持",
                            },
                        ))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut state.optimize_spec.target_format,
                                ArtworkTargetFormat::Jpeg,
                                "JPEG",
                            );
                            ui.selectable_value(
                                &mut state.optimize_spec.target_format,
                                ArtworkTargetFormat::Png,
                                "PNG",
                            );
                            ui.selectable_value(
                                &mut state.optimize_spec.target_format,
                                ArtworkTargetFormat::Keep,
                                "形式維持",
                            );
                            theme::snap_popup_size(ui);
                        })
                        .response
                        .labelled_by(fmt_lbl);
                });
            });

            // Its own line: beside 出力形式 it ran past the inspector and pushed every
            // field's ⋯ out of view (B1).
            ui.horizontal(|ui| {
                let sq_lbl = ui.label(theme::text_small("正方形", p.text_secondary)).id;
                ui.add_enabled_ui(enabled, |ui| {
                    theme::combo_box("opt-square")
                        .width(104.0)
                        .selected_text(theme::grid_text(
                            ui,
                            match state.optimize_spec.square_mode {
                                ArtworkSquareMode::None => "比率維持",
                                ArtworkSquareMode::CropCenter => "中央切り抜き",
                                ArtworkSquareMode::Pad => "余白を追加",
                            },
                        ))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut state.optimize_spec.square_mode,
                                ArtworkSquareMode::None,
                                "比率維持",
                            );
                            ui.selectable_value(
                                &mut state.optimize_spec.square_mode,
                                ArtworkSquareMode::CropCenter,
                                "中央切り抜き",
                            );
                            ui.selectable_value(
                                &mut state.optimize_spec.square_mode,
                                ArtworkSquareMode::Pad,
                                "余白を追加",
                            );
                            theme::snap_popup_size(ui);
                        })
                        .response
                        .labelled_by(sq_lbl);
                });
            });

            checkbox(
                ui,
                &mut state.optimize_spec.strip_c2pa,
                Some(theme::text_small("C2PA を除去する", p.text_primary)),
                enabled,
            );

            // Live estimated output size preview (§4.3.2)
            if let Some(slot) = preview_slot {
                let matching_est = session.optimize_estimate.as_ref().filter(|est| {
                    est.source_sha256 == slot.sha256 && est.spec == state.optimize_spec
                });
                if let Some(est) = matching_est {
                    let reduction = if est.before_bytes > 0 {
                        let delta = est.before_bytes as f64 - est.after_bytes as f64;
                        let pct = delta / est.before_bytes as f64 * 100.0;
                        if pct >= 0.0 {
                            format!("-{pct:.1}%")
                        } else {
                            format!("+{:.1}%", -pct)
                        }
                    } else {
                        "0%".to_owned()
                    };
                    // A size keeps its number and unit on one line: egui does not break
                    // at U+00A0, so a narrow panel wraps at the arrow instead.
                    let size = |bytes: usize| format_bytes(bytes as u64).replace(' ', "\u{a0}");
                    kv_row(
                        ui,
                        "推定サイズ",
                        &format!(
                            "{} → {}（{reduction}）",
                            size(est.before_bytes),
                            size(est.after_bytes),
                        ),
                        p.text_primary,
                    );
                    kv_row(
                        ui,
                        "仕上がり",
                        &format!(
                            "{}×{} {}",
                            est.width,
                            est.height,
                            short_mime(&est.mime_type)
                        ),
                        p.text_primary,
                    );
                } else if let Some(bytes) = slot.raw_bytes.clone() {
                    actions.push(Action::Metadata(
                        MetadataCommand::RequestEstimateArtworkOptimize {
                            source_sha256: slot.sha256.clone(),
                            bytes,
                            spec: state.optimize_spec.clone(),
                        },
                    ));
                    small(ui, "推定出力サイズを計算中…", p.text_secondary);
                }
            }

            ui.horizontal(|ui| {
                if button(ui, "最適化を適用", Tone::Neutral, enabled).clicked() {
                    actions.push(Action::Metadata(
                        MetadataCommand::RequestOptimizeSelectedArtwork {
                            spec: state.optimize_spec.clone(),
                        },
                    ));
                    state.optimize_open = false;
                }
                if button(ui, "閉じる", Tone::Neutral, true).clicked() {
                    state.optimize_open = false;
                }
            });
        });
}

fn artwork_extract_panel(
    ui: &mut Ui,
    state: &mut InspectorState,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    Frame::new()
        .fill(p.bg_raised)
        .corner_radius(theme::RADIUS_CONTROL)
        .inner_margin(Margin::same(theme::SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            heading(ui, "画像を抽出");
            small(
                ui,
                "各音声ファイルと同じフォルダーへ既存ファイルを上書きせず出力します。",
                p.text_secondary,
            );
            let lbl = ui
                .label(theme::text_small("ファイル名書式", p.text_secondary))
                .id;
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut state.extract_options.filename_template)
                    .hint_text("%_filename% または cover"),
            )
            .labelled_by(lbl);
            checkbox(
                ui,
                &mut state.extract_options.deduplicate_by_sha256,
                Some(theme::text_small(
                    "同一ジャケットは1回だけ抽出 (SHA-256)",
                    p.text_primary,
                )),
                enabled,
            );
            checkbox(
                ui,
                &mut state.extract_options.strip_c2pa,
                Some(theme::text_small(
                    "抽出画像から C2PA を除去する",
                    p.text_primary,
                )),
                enabled,
            );
            ui.horizontal(|ui| {
                if button(ui, "抽出", Tone::Neutral, enabled).clicked() {
                    actions.push(Action::Metadata(MetadataCommand::RequestExtractArtwork {
                        options: state.extract_options.clone(),
                    }));
                    state.extract_open = false;
                }
                if button(ui, "閉じる", Tone::Neutral, true).clicked() {
                    state.extract_open = false;
                }
            });
        });
}

/// The four tags Convert's inspector keeps in view (§4.2).
fn metadata_core_fields(
    ui: &mut Ui,
    selected: &[&MetadataEntry],
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    text_field_3state(
        ui,
        "タイトル",
        "title",
        selected,
        |m| m.title.as_ref(),
        |p, fp| p.title = fp,
        enabled,
        false,
        actions,
    );
    text_field_3state(
        ui,
        "アーティスト",
        "artist",
        selected,
        |m| m.artist.as_ref(),
        |p, fp| p.artist = fp,
        enabled,
        false,
        actions,
    );
    text_field_3state(
        ui,
        "アルバム",
        "album",
        selected,
        |m| m.album.as_ref(),
        |p, fp| p.album = fp,
        enabled,
        false,
        actions,
    );
    u32_field_3state(
        ui,
        "トラック",
        "track_number",
        selected,
        |m| m.track_number,
        |p, fp| p.track_number = fp,
        enabled,
        actions,
    );
}

/// Every other tag, behind 「そのほかの項目」 as in Convert's inspector (§4.2).
fn metadata_advanced_fields(
    ui: &mut Ui,
    selected: &[&MetadataEntry],
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    text_field_3state(
        ui,
        "アルバムアーティスト",
        "album_artist",
        selected,
        |m| m.album_artist.as_ref(),
        |p, fp| p.album_artist = fp,
        enabled,
        false,
        actions,
    );
    ui.columns(2, |cols| {
        u32_field_3state(
            &mut cols[0],
            "総トラック",
            "track_total",
            selected,
            |m| m.track_total,
            |p, fp| p.track_total = fp,
            enabled,
            actions,
        );
        text_field_3state(
            &mut cols[1],
            "年 / 日付",
            "date",
            selected,
            |m| m.date.as_ref(),
            |p, fp| p.date = fp,
            enabled,
            false,
            actions,
        );
    });
    ui.columns(2, |cols| {
        u32_field_3state(
            &mut cols[0],
            "ディスク",
            "disc_number",
            selected,
            |m| m.disc_number,
            |p, fp| p.disc_number = fp,
            enabled,
            actions,
        );
        u32_field_3state(
            &mut cols[1],
            "総ディスク",
            "disc_total",
            selected,
            |m| m.disc_total,
            |p, fp| p.disc_total = fp,
            enabled,
            actions,
        );
    });
    text_field_3state(
        ui,
        "ジャンル",
        "genre",
        selected,
        |m| m.genre.as_ref(),
        |p, fp| p.genre = fp,
        enabled,
        false,
        actions,
    );
    text_field_3state(
        ui,
        "作曲者",
        "composer",
        selected,
        |m| m.composer.as_ref(),
        |p, fp| p.composer = fp,
        enabled,
        false,
        actions,
    );
    ui.columns(2, |cols| {
        u32_field_3state(
            &mut cols[0],
            "BPM",
            "bpm",
            selected,
            |m| m.bpm,
            |p, fp| p.bpm = fp,
            enabled,
            actions,
        );
        text_field_3state(
            &mut cols[1],
            "キー",
            "initial_key",
            selected,
            |m| m.initial_key.as_ref(),
            |p, fp| p.initial_key = fp,
            enabled,
            false,
            actions,
        );
    });
    for (label, id, get, set) in [
        (
            "コメント",
            "comment",
            (|m: &TrackMetadata| m.comment.as_ref()) as fn(&TrackMetadata) -> Option<&String>,
            (|p: &mut TagPatch, fp| p.comment = fp) as fn(&mut TagPatch, FieldPatch<String>),
        ),
        (
            "著作権",
            "copyright",
            |m| m.copyright.as_ref(),
            |p, fp| p.copyright = fp,
        ),
        (
            "レーベル / 発行元",
            "publisher",
            |m| m.publisher.as_ref(),
            |p, fp| p.publisher = fp,
        ),
        ("ISRC", "isrc", |m| m.isrc.as_ref(), |p, fp| p.isrc = fp),
        (
            "エンコーダー",
            "encoder",
            |m| m.encoder.as_ref(),
            |p, fp| p.encoder = fp,
        ),
    ] {
        text_field_3state(ui, label, id, selected, get, set, enabled, false, actions);
    }
    text_field_3state(
        ui,
        "歌詞",
        "lyrics",
        selected,
        |m| m.lyrics.as_ref(),
        |p, fp| p.lyrics = fp,
        enabled,
        true,
        actions,
    );
}

/// One field's `⋯` menu (§4.5): 「このタグを消す」 and 「元に戻す」, which puts
/// each selected file's own value back in one Undo step. Words, not an ×,
/// because clearing the text and clearing the tag are different actions.
fn field_menu(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    changed: bool,
    clear: TagPatch,
    revert: Vec<(MetadataEntryId, TagPatch)>,
    actions: &mut Vec<Action>,
) {
    let menu = icon_button(ui, &format!("{label} の操作"), enabled, paint_menu_dots);
    egui::Popup::menu(&menu).show(|ui| {
        ui.set_min_width(156.0);
        // Read aloud with the field's name, as the bar has its own 「元に戻す」.
        let erase = menu_item_button(ui, "このタグを消す", enabled);
        name_menu_item(&erase, &format!("{label} を消す"));
        if erase.clicked() {
            actions.push(Action::Metadata(MetadataCommand::ApplyPatchToSelection {
                patch: Box::new(clear),
                description: format!("{label} を消す"),
                coalesce_key: None,
            }));
        }
        let can_revert = enabled && changed;
        let revert_item = menu_item_button(ui, "元に戻す", can_revert);
        name_menu_item(&revert_item, &format!("{label} を元に戻す"));
        if !can_revert {
            let reason = if !enabled {
                "処理中は編集できません"
            } else {
                "変更がないため元に戻せません"
            };
            describe(&revert_item, reason);
            theme::hover_text(revert_item, reason);
        } else if revert_item.clicked() {
            actions.push(Action::Metadata(MetadataCommand::ApplyPatchesToEntries {
                patches: revert,
                description: format!("{label} を元に戻す"),
            }));
        }
    });
}

/// Gives a menu item the name a screen reader says, beside the words it shows.
fn name_menu_item(response: &egui::Response, name: &str) {
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_label(name));
}

/// How a field reads across the selected files: its value, the hint in the empty
/// input, and the description read aloud (§4.5).
struct FieldLook {
    changed: bool,
    cleared: bool,
    /// The value the save clears, struck through over the input.
    struck: Option<String>,
    hint: egui::RichText,
    description: String,
}

impl FieldLook {
    fn of<T: PartialEq + Clone + ToString>(
        label: &str,
        drafts: &SelectedValue<T>,
        originals: &SelectedValue<T>,
        changed: bool,
        palette: &theme::Palette,
    ) -> Self {
        let cleared = changed
            && matches!(drafts, SelectedValue::Empty)
            && !matches!(originals, SelectedValue::Empty);
        let struck = match originals {
            SelectedValue::Uniform(value) if cleared => Some(value.to_string()),
            _ => None,
        };
        let (hint, description) = if cleared {
            (
                theme::text_small("上書き保存するときに消す", palette.danger),
                format!("{label}、変更あり、上書き保存するときに消す"),
            )
        } else {
            match drafts {
                SelectedValue::Mixed => (
                    theme::text_small(MIXED_HINT, palette.text_tertiary),
                    format!("{label}、曲ごとに異なる"),
                ),
                SelectedValue::Empty => (
                    theme::text_small("未入力", palette.text_tertiary),
                    format!("{label}、空"),
                ),
                SelectedValue::Uniform(_) if changed => (
                    theme::text_small("", palette.text_tertiary),
                    format!("{label}、変更あり"),
                ),
                SelectedValue::Uniform(_) => (
                    theme::text_small("", palette.text_tertiary),
                    format!("{label}、入力タグ"),
                ),
            }
        };
        Self {
            changed,
            cleared,
            struck,
            hint,
            description,
        }
    }

    /// The label row and the struck-through value the save clears.
    fn header(&self, ui: &mut Ui, label: &str) -> Id {
        let p = theme::palette(ui.ctx());
        let id = field_label(ui, label, self.changed, self.cleared);
        if let Some(value) = &self.struck {
            ui.label(
                egui::RichText::new(value)
                    .font(theme::font_small())
                    .color(p.text_tertiary)
                    .strikethrough(),
            );
        }
        id
    }
}

#[allow(clippy::too_many_arguments)]
fn text_field_3state<FGet, FSet>(
    ui: &mut Ui,
    label: &str,
    field_id: &str,
    selected: &[&MetadataEntry],
    get: FGet,
    set: FSet,
    enabled: bool,
    multiline: bool,
    actions: &mut Vec<Action>,
) where
    FGet: Fn(&TrackMetadata) -> Option<&String>,
    FSet: Fn(&mut TagPatch, FieldPatch<String>),
{
    let p = theme::palette(ui.ctx());
    let drafts = SelectedValue::from_options(selected.iter().map(|e| get(&e.draft)));
    let originals = SelectedValue::from_options(selected.iter().map(|e| get(&e.snapshot.metadata)));
    let changed = selected
        .iter()
        .any(|e| get(&e.draft) != get(&e.snapshot.metadata));
    let look = FieldLook::of(label, &drafts, &originals, changed, p);

    let mut text = match &drafts {
        SelectedValue::Uniform(v) => v.clone(),
        SelectedValue::Empty | SelectedValue::Mixed => String::new(),
    };
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        let label_id = look.header(ui, label);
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
                                    .hint_text(look.hint.clone()),
                            )
                        })
                    } else {
                        ui.add(
                            egui::TextEdit::singleline(&mut text)
                                .desired_width(input_w)
                                .min_size(vec2(input_w, theme::CONTROL_HEIGHT))
                                .align(Align2::LEFT_CENTER)
                                .hint_text(look.hint.clone()),
                        )
                    }
                })
                .inner
                .labelled_by(label_id);
            describe(&response, &look.description);

            if response.changed() {
                let mut patch = TagPatch::default();
                if text.is_empty() {
                    set(&mut patch, FieldPatch::Clear);
                } else {
                    set(&mut patch, FieldPatch::Set(text));
                }
                actions.push(Action::Metadata(MetadataCommand::ApplyPatchToSelection {
                    patch: Box::new(patch),
                    description: format!("{label} を編集"),
                    coalesce_key: Some(format!("sel:{field_id}")),
                }));
            }

            let mut clear = TagPatch::default();
            set(&mut clear, FieldPatch::Clear);
            let revert = selected
                .iter()
                .map(|entry| {
                    let mut patch = TagPatch::default();
                    set(
                        &mut patch,
                        get(&entry.snapshot.metadata)
                            .map_or(FieldPatch::Clear, |value| FieldPatch::Set(value.clone())),
                    );
                    (entry.id, patch)
                })
                .collect();
            field_menu(ui, label, enabled, changed, clear, revert, actions);
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn u32_field_3state<FGet, FSet>(
    ui: &mut Ui,
    label: &str,
    field_id: &str,
    selected: &[&MetadataEntry],
    get: FGet,
    set: FSet,
    enabled: bool,
    actions: &mut Vec<Action>,
) where
    FGet: Fn(&TrackMetadata) -> Option<u32>,
    FSet: Fn(&mut TagPatch, FieldPatch<u32>),
{
    let p = theme::palette(ui.ctx());
    let drafts_raw: Vec<Option<u32>> = selected.iter().map(|e| get(&e.draft)).collect();
    let originals_raw: Vec<Option<u32>> =
        selected.iter().map(|e| get(&e.snapshot.metadata)).collect();
    let drafts = SelectedValue::from_options(drafts_raw.iter().map(Option::as_ref));
    let originals = SelectedValue::from_options(originals_raw.iter().map(Option::as_ref));
    let changed = drafts_raw != originals_raw;
    let look = FieldLook::of(label, &drafts, &originals, changed, p);

    let mut text = match drafts {
        SelectedValue::Uniform(v) => v.to_string(),
        SelectedValue::Empty | SelectedValue::Mixed => String::new(),
    };
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
        let label_id = look.header(ui, label);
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
                        .hint_text(look.hint.clone()),
                )
                .labelled_by(label_id);
            describe(&response, &look.description);
            if response.changed() {
                let trimmed = text.trim();
                let field = if trimmed.is_empty() {
                    Some(FieldPatch::Clear)
                } else {
                    parse_fullwidth_u32(trimmed).map(FieldPatch::Set)
                };
                if let Some(field) = field {
                    let mut patch = TagPatch::default();
                    set(&mut patch, field);
                    actions.push(Action::Metadata(MetadataCommand::ApplyPatchToSelection {
                        patch: Box::new(patch),
                        description: format!("{label} を編集"),
                        coalesce_key: Some(format!("sel:{field_id}")),
                    }));
                }
            }

            let mut clear = TagPatch::default();
            set(&mut clear, FieldPatch::Clear);
            let revert = selected
                .iter()
                .zip(&originals_raw)
                .map(|(entry, original)| {
                    let mut patch = TagPatch::default();
                    set(
                        &mut patch,
                        original.map_or(FieldPatch::Clear, FieldPatch::Set),
                    );
                    (entry.id, patch)
                })
                .collect();
            field_menu(ui, label, enabled, changed, clear, revert, actions);
        });
    });
}

fn metadata_custom_tags_section(
    ui: &mut Ui,
    custom_map: &std::collections::BTreeMap<String, SelectedValue<String>>,
    new_key: &mut String,
    new_val: &mut String,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    if custom_map.is_empty() {
        small(ui, "拡張タグはありません。", p.text_tertiary);
    }
    for (key, agg) in custom_map {
        let mut val = match agg {
            SelectedValue::Uniform(v) => v.clone(),
            SelectedValue::Empty | SelectedValue::Mixed => String::new(),
        };
        let hint = match agg {
            SelectedValue::Mixed => theme::text_small(MIXED_HINT, p.text_tertiary),
            _ => theme::text_small("値（; で区切ると複数）", p.text_tertiary),
        };
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = theme::GAP_INLINE;
            let label_id = ui.label(theme::text_small(key, p.text_secondary)).id;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::GAP_INLINE;
                let input_w =
                    (ui.available_width() - theme::CONTROL_HEIGHT - theme::GAP_INLINE).max(60.0);
                let resp = ui
                    .add_enabled(
                        enabled,
                        egui::TextEdit::singleline(&mut val)
                            .desired_width(input_w)
                            .min_size(vec2(input_w, theme::CONTROL_HEIGHT))
                            .align(Align2::LEFT_CENTER)
                            .hint_text(hint),
                    )
                    .labelled_by(label_id);
                if resp.changed() {
                    let mut patch = TagPatch::default();
                    let parts: Vec<String> = val
                        .split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    patch.custom.insert(
                        key.clone(),
                        if parts.is_empty() {
                            FieldPatch::Clear
                        } else {
                            FieldPatch::Set(parts)
                        },
                    );
                    actions.push(Action::Metadata(MetadataCommand::ApplyPatchToSelection {
                        patch: Box::new(patch),
                        description: format!("拡張タグ {key} を編集"),
                        coalesce_key: Some(format!("sel:custom:{key}")),
                    }));
                }
                let menu = icon_button(ui, &format!("{key} の操作"), enabled, paint_menu_dots);
                egui::Popup::menu(&menu).show(|ui| {
                    ui.set_min_width(156.0);
                    if menu_item_button(ui, "このタグを消す", enabled).clicked() {
                        let mut patch = TagPatch::default();
                        patch.custom.insert(key.clone(), FieldPatch::Clear);
                        actions.push(Action::Metadata(MetadataCommand::ApplyPatchToSelection {
                            patch: Box::new(patch),
                            description: format!("拡張タグ {key} を消す"),
                            coalesce_key: None,
                        }));
                    }
                });
            });
        });
    }

    ui.add_space(theme::SPACE_1);
    let add_k_lbl = ui
        .label(theme::text_small("拡張タグを追加", p.text_secondary))
        .id;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
        ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(new_key)
                .desired_width(92.0)
                .min_size(vec2(92.0, theme::CONTROL_HEIGHT))
                .align(Align2::LEFT_CENTER)
                .hint_text("キー（例: MOOD）"),
        )
        .labelled_by(add_k_lbl);
        let val_w = (ui.available_width() - 56.0).max(60.0);
        let resp = ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(new_val)
                .desired_width(val_w)
                .min_size(vec2(val_w, theme::CONTROL_HEIGHT))
                .align(Align2::LEFT_CENTER)
                .hint_text("値"),
        );
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_label("新しい拡張タグの値");
        });
        let can_add = enabled && !new_key.trim().is_empty() && !new_val.trim().is_empty();
        let add_btn = button(ui, "追加", Tone::Neutral, can_add);
        if !can_add {
            let reason = if !enabled {
                "処理中は編集できません"
            } else {
                "キーと値を入力すると追加できます"
            };
            describe(&add_btn, reason);
            theme::hover_text(add_btn, reason);
        } else if add_btn.clicked() {
            let norm_key = TrackMetadata::normalize_custom_key(new_key);
            let parts: Vec<String> = new_val
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if !norm_key.is_empty() && !parts.is_empty() {
                let mut patch = TagPatch::default();
                patch
                    .custom
                    .insert(norm_key.clone(), FieldPatch::Set(parts));
                actions.push(Action::Metadata(MetadataCommand::ApplyPatchToSelection {
                    patch: Box::new(patch),
                    description: format!("拡張タグ {norm_key} を追加"),
                    coalesce_key: None,
                }));
                new_key.clear();
                new_val.clear();
            }
        }
    });
}

/// What the files are made of, one item per line (C8): the audio stream, the tag
/// containers, C2PA and WAV tag mismatches with the action that fixes each.
fn metadata_diagnostics_section(
    ui: &mut Ui,
    selected: &[&MetadataEntry],
    strip_c2pa: bool,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    if let [entry] = selected {
        audio_stream_rows(ui, &entry.snapshot.audio_info);
        let containers = if entry.snapshot.diagnostics.tag_containers.is_empty() {
            "なし".to_owned()
        } else {
            entry.snapshot.diagnostics.tag_containers.join("、")
        };
        kv_row(ui, "タグの入れ物", &containers, p.text_secondary);
        if !entry.snapshot.diagnostics.riff_chunks.is_empty() {
            kv_row(
                ui,
                "RIFF チャンク",
                &entry.snapshot.diagnostics.riff_chunks.join("、"),
                p.text_tertiary,
            );
        }
    } else {
        kv_row(
            ui,
            "対象",
            &format!("選択した {} 曲", selected.len()),
            p.text_secondary,
        );
    }

    let c2pa: Vec<&&MetadataEntry> = selected.iter().filter(|e| e.has_c2pa()).collect();
    if c2pa.is_empty() {
        small(ui, "C2PA は見つかりませんでした。", p.text_secondary);
    } else {
        if strip_c2pa {
            auto_notice_block(
                ui,
                &format!("AI 来歴情報（C2PA）を除去（{} 曲）", c2pa.len()),
                Some(
                    "生成 AI ツールが付与した来歴データです。上書き保存するときに自動で取り除きます。",
                ),
            );
        } else {
            attention_line(
                ui,
                &format!(
                    "注意: {} 曲の AI 来歴情報（C2PA）を上書き保存後も保持します",
                    c2pa.len()
                ),
            );
            small(
                ui,
                "現在の上書き保存設定では C2PA を除去しません。下のボタンまたは確認画面で除去に切り替えられます。",
                p.text_secondary,
            );
        }
        for entry in &c2pa {
            let locs_ja: Vec<String> = entry
                .snapshot
                .diagnostics
                .c2pa_locations
                .iter()
                .map(|loc| plain_c2pa_location_ja(loc))
                .collect();
            kv_row(ui, &entry.file_name, &locs_ja.join("、"), p.text_secondary);
        }
        if button(ui, "C2PA を取り除く", Tone::Neutral, enabled).clicked() {
            let snaps: Vec<_> = selected.iter().map(|e| e.draft_snapshot()).collect();
            if let Ok(output) = evaluate_actions(&snaps, &[TagAction::StripC2pa]) {
                actions.push(Action::Metadata(MetadataCommand::StageActionResults {
                    output: Box::new(output),
                    description: "C2PA 除去".to_owned(),
                }));
            }
        }
    }

    let mismatched: Vec<&&MetadataEntry> = selected
        .iter()
        .filter(|e| e.has_wav_sync_mismatch())
        .collect();
    if !mismatched.is_empty() {
        attention_line(
            ui,
            &format!(
                "WAV の id3 と LIST/INFO が一致しないファイル: {} 曲",
                mismatched.len()
            ),
        );
        for entry in &mismatched {
            let fields: Vec<String> = entry
                .snapshot
                .diagnostics
                .wav_sync_mismatches
                .iter()
                .map(|field| super::metadata_tools::field_name_jp(field))
                .collect();
            kv_row(ui, &entry.file_name, &fields.join("、"), p.text_secondary);
        }
        if button(ui, "WAV のタグをそろえる", Tone::Neutral, enabled).clicked() {
            let snaps: Vec<_> = selected.iter().map(|e| e.draft_snapshot()).collect();
            if let Ok(output) = evaluate_actions(&snaps, &[TagAction::SyncWavTags]) {
                actions.push(Action::Metadata(MetadataCommand::StageActionResults {
                    output: Box::new(output),
                    description: "WAV id3 / LIST 同期".to_owned(),
                }));
            }
        }
    }

    for entry in selected {
        for warning in &entry.snapshot.diagnostics.warnings {
            attention_line(
                ui,
                &format!(
                    "{}: {}",
                    entry.file_name,
                    super::confirm::localize_warning_jp(warning)
                ),
            );
        }
    }
}

/// A warning triangle and its sentence (U10).
pub(super) fn attention_line(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.ctx());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_1;
        let (icon_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
        paint_warning(ui, icon_r.center(), 6.0, p.warning);
        ui.add(egui::Label::new(theme::text_small(text, p.warning_text)).wrap());
    });
}

/// The audio stream one item per line, with the same labels and units in both
/// inspectors (C8). A value the file does not give is left out.
pub(super) fn audio_stream_rows(ui: &mut Ui, info: &crate::metadata::AudioStreamInfo) {
    let p = theme::palette(ui.ctx());
    if let Some(sr) = info.sample_rate {
        kv_row(ui, "標本化周波数", &format_khz(sr), p.text_primary);
    }
    if let Some(bits) = info.bits_per_sample {
        kv_row(ui, "ビット深度", &format!("{bits}-bit"), p.text_primary);
    }
    if let Some(ch) = info.channels {
        kv_row(ui, "チャンネル", &format!("{ch} ch"), p.text_primary);
    }
    if let Some(br) = info.bitrate_kbps {
        kv_row(ui, "ビットレート", &format!("{br} kbps"), p.text_primary);
    }
    if let Some(ms) = info.duration_ms {
        kv_row(ui, "長さ", &format_duration_short_ms(ms), p.text_primary);
    }
}

fn format_khz(sample_rate: u32) -> String {
    if sample_rate.is_multiple_of(1000) {
        format!("{} kHz", sample_rate / 1000)
    } else {
        format!("{:.1} kHz", f64::from(sample_rate) / 1000.0)
    }
}

pub(super) const COMMON_PICTURE_KINDS: [PictureKind; 6] = [
    PictureKind::CoverFront,
    PictureKind::CoverBack,
    PictureKind::Media,
    PictureKind::Artist,
    PictureKind::Icon,
    PictureKind::Other,
];

pub(super) fn picture_kind_label(kind: PictureKind) -> &'static str {
    match kind {
        PictureKind::CoverFront => "表紙 (Front)",
        PictureKind::CoverBack => "裏表紙 (Back)",
        PictureKind::Media => "メディア",
        PictureKind::Artist => "アーティスト",
        PictureKind::Icon => "アイコン",
        _ => "その他",
    }
}

pub(super) fn wav_tag_policy_label(policy: WavTagPolicy) -> &'static str {
    match policy {
        WavTagPolicy::Id3AndListInfoSync => "id3 + LIST/INFO 同期（推奨）",
        WavTagPolicy::Id3Only => "id3 チャンクのみ",
        WavTagPolicy::ListInfoOnly => "LIST/INFO のみ（画像不可）",
    }
}

pub(super) fn id3v2_policy_label(policy: Id3v2VersionPolicy) -> &'static str {
    match policy {
        Id3v2VersionPolicy::Preserve => "元バージョン維持 (新規 v2.4)",
        Id3v2VersionPolicy::V24Utf8 => "ID3v2.4 (UTF-8)",
        Id3v2VersionPolicy::V23Utf16 => "ID3v2.3 (UTF-16 互換)",
    }
}

pub(super) fn short_mime(mime: &str) -> &'static str {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("png") {
        "PNG"
    } else if lower.contains("jpeg") || lower.contains("jpg") {
        "JPEG"
    } else if lower.contains("webp") {
        "WebP"
    } else {
        "IMG"
    }
}

/// Helper to build a [`PicturePatch::ReplaceFront`] for conversion overlays from a file path or bytes.
pub(super) fn picture_patch_from_path(path: PathBuf) -> PicturePatch {
    PicturePatch::ReplaceFront {
        image: ImageInput::Path { path },
        optimize: None,
    }
}

/// Helper to build a [`PicturePatch::ReplaceFront`] from clipboard PNG bytes.
pub(super) fn picture_patch_from_png_bytes(bytes: Vec<u8>) -> PicturePatch {
    PicturePatch::ReplaceFront {
        image: ImageInput::Bytes {
            bytes,
            mime_type: Some("image/png".to_owned()),
        },
        optimize: None,
    }
}
